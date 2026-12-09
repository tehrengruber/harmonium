use anyhow::{Context as _, Result};

use crate::shell_syntax::rename_var_refs;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub type AgentId = String;

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct AgentRecord {
    pub id: AgentId,
    /// Short display name, derived from the task by the planner.
    pub name: String,
    /// Full task description; editable in the UI.
    pub description: String,
    /// Directory the agent runs in (worktree or the project base path).
    pub workdir: PathBuf,
    /// Branch checked out in `workdir`, if any. `None` means the agent works
    /// on whatever the base path has checked out.
    pub branch: Option<String>,
    /// The preset this agent runs, by name. Its command and environment are
    /// resolved from the preset — through its whole chain — at every start,
    /// so editing the preset reaches this agent on its next one; `command`
    /// and `env` below are then unused. `None` is an agent with its own
    /// command and environment: one customized away from its preset, and
    /// every agent spawned before agents referred to presets at all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset: Option<String>,
    /// Command line this agent runs when it has no `preset`.
    #[serde(default)]
    pub command: Option<String>,
    /// Legacy: the command line to resume with. Read from old state files
    /// and never written back — it is the spawn command plus [`RESUME_FLAG`],
    /// so a stored copy is only something that can disagree with the command
    /// beside it. See [`AgentRecord::resume_command`].
    #[serde(default, skip_serializing)]
    pub resume_command: Option<String>,
    /// Variables given to every process started for this agent, when it has
    /// no `preset`; one that has takes the preset's instead.
    #[serde(default, skip_serializing_if = "Env::is_empty")]
    pub env: Env,
    /// How this agent's CLI takes its task and resume flag, when it has no
    /// `preset`: carried over from the one it was customized away from.
    #[serde(flatten)]
    pub cli: AgentCli,
    /// The setup it runs at start, when it has no `preset`: the one it was
    /// customized away from, flattened (see [`Resolved::setup`]). Not
    /// edited on its own; empty runs its environments' setups.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub setup: String,
    /// Extra terminal tabs opened next to the agent tab. Persisted so the
    /// same tabs reappear after a restart; each restarts as a fresh shell
    /// in the agent's workdir.
    #[serde(default)]
    pub terminals: Vec<TerminalTabRecord>,
    /// The order the user dragged the tabs after the agent's own into, by
    /// tab id: shell tabs and extension tabs together. Extension tabs come
    /// and go, so ids of ones missing now are kept for when they are back;
    /// tabs never dragged are placed by [`arrange_tabs`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tab_order: Vec<String>,
    /// Environment presets this agent is given, by name. Applied ahead of
    /// its environment — `env` above, or its preset's — in the order they
    /// appear in settings, so precedence is something you can see and not
    /// something that depends on the order they were ticked, and resolved at
    /// every start, as the preset is. The list itself is the agent's own,
    /// even for one following a preset: ticked from the preset's when it was
    /// spawned or linked, and the agent's to change from then on, which a
    /// list merged with the preset's at every start would not let it do.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env_presets: Vec<String>,
    /// The [`AgentGroup`] this agent sits under in the sidebar, by id.
    /// `None` — or an id the project has no group for — is the ungrouped
    /// run rendered above the first header.
    #[serde(default)]
    pub group: Option<GroupId>,
}

/// The tabs `present`, in their default order, arranged by `saved`, the
/// order the user left them in. A tab `saved` does not name — a new shell, an
/// extension tab never dragged — goes right after the tab it follows by
/// default, so a list nobody has dragged keeps its default order.
pub fn arrange_tabs(saved: &[String], present: &[String]) -> Vec<String> {
    let mut order: Vec<String> = saved
        .iter()
        .filter(|id| present.contains(id))
        .cloned()
        .collect();
    place_missing_tabs(&mut order, present);
    order
}

/// Put each tab of `reference` that `order` lacks right after the tab it
/// follows in `reference`, or first if that one is missing too.
pub fn place_missing_tabs(order: &mut Vec<String>, reference: &[String]) {
    for (index, id) in reference.iter().enumerate() {
        if order.contains(id) {
            continue;
        }
        let at = index
            .checked_sub(1)
            .and_then(|before| order.iter().position(|tab| *tab == reference[before]))
            .map_or(0, |at| at + 1);
        order.insert(at, id.clone());
    }
}

/// A plain shell terminal tab attached to an agent.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct TerminalTabRecord {
    pub id: String,
    pub name: String,
    /// Where this tab's shell was the last time state was written, so a
    /// restored tab comes back in the directory it was left in rather than at
    /// the agent's workdir. Optional: tabs saved before this existed have
    /// none, and so does one whose shell died before it could be read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
}

/// What identifies an [`AgentGroup`]: it stays when the group is renamed.
pub type GroupId = String;

/// A named run of agents inside a project — "review", "on hold", whatever
/// the split is. All a group holds is its id, a name and whether it is
/// folded; membership lives on the agent, by id, so an agent has exactly one
/// home and removing it is still a single write.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct AgentGroup {
    /// Files from before groups had ids have none: each group is given one
    /// as it is read, and its agents moved over to it by
    /// [`ProjectRecord::normalize`].
    #[serde(default = "new_group_id")]
    pub id: GroupId,
    pub name: String,
    #[serde(default = "default_true")]
    pub expanded: bool,
}

/// A fresh id for an agent about to be spawned.
pub fn new_agent_id() -> AgentId {
    uuid::Uuid::new_v4().to_string()
}

fn new_group_id() -> GroupId {
    uuid::Uuid::new_v4().to_string()
}

impl AgentGroup {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            id: new_group_id(),
            name: name.into(),
            expanded: true,
        }
    }
}

/// A drag in flight over a project's agent rows, as the sidebar previews it.
pub struct PendingAgentMove<'a> {
    /// The agent being dragged.
    pub from: &'a AgentId,
    /// The row it takes the place of. `None` means the pointer is on a group
    /// header, which drops at the top of that group — the only way to fill a
    /// group that has no rows to aim at.
    pub to: Option<&'a AgentId>,
    /// The group the dragged row lands in, by id: the one owning `to`, or
    /// the hovered header's.
    pub group: Option<&'a str>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ProjectRecord {
    /// Path to a directory containing a git repository.
    pub path: PathBuf,
    pub name: String,
    pub agents: Vec<AgentRecord>,
    #[serde(default = "default_true")]
    pub expanded: bool,
    /// Groups, in the order their headers appear. Absent from old state
    /// files, and empty for a project nobody has grouped — which renders
    /// exactly as it did before groups existed.
    #[serde(default)]
    pub groups: Vec<AgentGroup>,
    /// Name of the preset this project's last task was spawned with, which
    /// the spawn form opens on for its next — unless it is one never to be
    /// preselected, which is not remembered. By name, like every other
    /// reference to a preset, so reordering or removing presets cannot
    /// repoint it at another one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_spawned_preset: Option<String>,
}

fn default_true() -> bool {
    true
}

/// One variable of an [`Env`].
#[derive(Clone, Debug, PartialEq)]
pub struct EnvVar {
    pub name: String,
    pub value: String,
    /// Whether bash evaluates the value — `$NAME`, `${…}`, `$(…)` replaced
    /// by what they stand for — or a process is given it exactly as written.
    /// Exactly as written is the default: a value nobody asked to have
    /// evaluated holds no surprises, whatever characters are in it.
    pub expand: bool,
}

impl EnvVar {
    /// A value given to a process exactly as written.
    pub fn literal(name: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            value: value.into(),
            expand: false,
        }
    }

    /// A value bash evaluates; see [`EnvVar::expand`].
    pub fn expanded(name: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            value: value.into(),
            expand: true,
        }
    }

    /// Literal, yet written the way bash assigns an array: almost certainly
    /// meant to be evaluated, and given to a command as one argument of text
    /// with its parentheses and quotes in it.
    pub fn literal_array(&self) -> bool {
        let value = self.value.trim();
        !self.expand && value.starts_with('(') && value.ends_with(')')
    }

    /// A value saved while every value was read as the inside of a
    /// double-quoted string: rewritten as the assignment that means the same
    /// (see [`crate::shell_syntax::legacy_value_as_assignment`]).
    fn from_before_assignments(name: String, value: String) -> Self {
        let value = crate::shell_syntax::legacy_value_as_assignment(&value);
        Self::expanded(name, value)
    }
}

/// Variables given to an agent's processes, in order: a value may refer to
/// any variable before it, its own name included.
///
/// Stored as a JSON list of `{"name": …, "value": …, "expand": …}`. An entry
/// without `expand` was written before values could be literal, when every
/// value was evaluated, so it reads as evaluated. The object form harmonium
/// wrote before that reads too, evaluated for the same reason; a `bash` or
/// `split` flag beside a value there is ignored.
///
/// There is no text form. An environment is edited as a row of two fields
/// per variable, so a value is exactly what was typed into it — no word
/// splitting, and no quoting to undo.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Env {
    vars: Vec<EnvVar>,
}

impl Env {
    /// From variables as edited, in order: nameless ones are dropped — a
    /// value with nothing to call it is not an assignment.
    ///
    /// A name given twice is kept twice, and means what two assignments
    /// mean in a shell: the second is resolved with the first in scope, so
    /// `PATH=/a` then `PATH=$PATH:/b` reads the first, and a process is
    /// given the last. Resolution walks the entries either way — in one
    /// environment or across several of them — so there is nothing here to
    /// rule out and nothing to decide.
    pub fn from_vars(vars: impl IntoIterator<Item = EnvVar>) -> Self {
        let mut env = Env::default();
        for mut var in vars {
            var.name = var.name.trim().to_string();
            if !var.name.is_empty() {
                env.vars.push(var);
            }
        }
        env
    }

    pub fn vars(&self) -> &[EnvVar] {
        &self.vars
    }

    pub fn is_empty(&self) -> bool {
        self.vars.is_empty()
    }

    /// This one without the variables named in `names`.
    pub fn without(&self, names: &[String]) -> Env {
        Env {
            vars: self
                .vars
                .iter()
                .filter(|var| !names.contains(&var.name))
                .cloned()
                .collect(),
        }
    }

    /// The variable `old` called `new`, and every value naming it naming
    /// `new` instead — every value that is evaluated, that is: in a literal
    /// one `$old` is text, not a reference. Whether anything changed.
    pub fn rename_var(&mut self, old: &str, new: &str) -> bool {
        let mut changed = false;
        for var in &mut self.vars {
            if var.name == old {
                var.name = new.to_string();
                changed = true;
            }
            if !var.expand {
                continue;
            }
            let value = rename_var_refs(&var.value, old, new);
            if value != var.value {
                var.value = value;
                changed = true;
            }
        }
        changed
    }
}

#[derive(Serialize, Deserialize)]
struct StoredVar {
    value: String,
}

#[derive(Serialize)]
struct StoredEntry<'a> {
    name: &'a str,
    value: &'a str,
    expand: bool,
}

#[derive(Deserialize)]
struct ReadEntry {
    name: String,
    #[serde(default)]
    value: String,
    /// Absent from entries written while every value was evaluated, and
    /// read differently: see [`EnvVar::from_before_assignments`].
    expand: Option<bool>,
}

impl Serialize for Env {
    /// A list, in order, because that is what an environment is: one
    /// assignment after another, a name allowed to appear twice. An object
    /// keyed by name could not hold the second one — a repeated key is
    /// something every other reader of the file would quietly drop one of.
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq as _;
        let mut seq = serializer.serialize_seq(Some(self.vars.len()))?;
        for var in &self.vars {
            seq.serialize_element(&StoredEntry {
                name: &var.name,
                value: &var.value,
                expand: var.expand,
            })?;
        }
        seq.end()
    }
}

/// Variables as `NAME=value` words on one line, for a test to compare
/// against.
#[cfg(test)]
pub(crate) fn env_text(vars: &[EnvVar]) -> String {
    vars.iter()
        .map(|var| format!("{}={}", var.name, var.value))
        .collect::<Vec<_>>()
        .join(" ")
}

/// A chain as one line, the environments in the order they apply.
#[cfg(test)]
pub(crate) fn chain_text(chain: &[Env]) -> String {
    chain
        .iter()
        .map(|env| env_text(env.vars()))
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// An environment for a test, from name and value as they are: the way to
/// write a value with a space or a quote in it, which [`test_env`] cannot
/// split out of one line. Its values are evaluated, as are [`test_env`]'s.
#[cfg(test)]
pub(crate) fn env_of<const N: usize>(vars: [(&str, &str); N]) -> Env {
    Env::from_vars(vars.map(|(name, value)| EnvVar::expanded(name, value)))
}

/// An environment for a test, written as `NAME=value` words split on
/// whitespace, each value the text after its first `=`.
///
/// Only as much parsing as a test needs to stay readable — no quoting, so a
/// value with a space in it is built with [`Env::from_vars`] instead. Note
/// that nothing outside tests reads an environment as text.
#[cfg(test)]
pub(crate) fn test_env(text: &str) -> Env {
    Env::from_vars(text.split_whitespace().map(|word| {
        let (name, value) = word
            .split_once('=')
            .expect("a test environment is NAME=value words");
        EnvVar::expanded(name, value)
    }))
}

impl<'de> Deserialize<'de> for Env {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = Env;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a list of variables, or an object of them by name")
            }

            fn visit_unit<E: serde::de::Error>(self) -> Result<Env, E> {
                Ok(Env::default())
            }

            fn visit_none<E: serde::de::Error>(self) -> Result<Env, E> {
                Ok(Env::default())
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Env, A::Error> {
                let mut vars = Vec::new();
                while let Some(entry) = seq.next_element::<ReadEntry>()? {
                    vars.push(match entry.expand {
                        Some(expand) => EnvVar {
                            name: entry.name,
                            value: entry.value,
                            expand,
                        },
                        None => EnvVar::from_before_assignments(entry.name, entry.value),
                    });
                }
                Ok(Env::from_vars(vars))
            }

            /// An environment written by a harmonium that stored them as an
            /// object from name to value. In document order, which is the
            /// order the values refer back in.
            fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Env, A::Error> {
                let mut vars = Vec::new();
                while let Some((name, stored)) = map.next_entry::<String, StoredVar>()? {
                    vars.push(EnvVar::from_before_assignments(name, stored.value));
                }
                Ok(Env::from_vars(vars))
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

/// What a project at `path` is called before anyone renames it: the
/// directory it lives in. Also the fallback wherever a project's name is
/// wanted but only its path is in hand.
pub fn project_name_from_path(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string_lossy().into_owned())
}

impl ProjectRecord {
    pub fn new(path: PathBuf) -> Self {
        let name = project_name_from_path(&path);
        Self {
            path,
            name,
            agents: Vec::new(),
            expanded: true,
            groups: Vec::new(),
            last_spawned_preset: None,
        }
    }

    pub fn group_index(&self, id: &str) -> Option<usize> {
        self.groups.iter().position(|group| group.id == id)
    }

    /// The group an agent actually renders under, by id. An id no group has
    /// counts as ungrouped: a hand-edited state file should cost the
    /// grouping, not the row.
    pub fn group_of<'a>(&self, agent: &'a AgentRecord) -> Option<&'a str> {
        agent
            .group
            .as_deref()
            .filter(|id| self.group_index(id).is_some())
    }

    /// A name no other group is using, so the sidebar never shows two
    /// groups that look the same.
    pub fn unique_group_name(&self, wanted: &str, except: Option<usize>) -> String {
        let taken = |name: &str| {
            self.groups
                .iter()
                .enumerate()
                .any(|(index, group)| Some(index) != except && group.name == name)
        };
        if !taken(wanted) {
            return wanted.to_string();
        }
        (2..)
            .map(|n| format!("{wanted} {n}"))
            .find(|candidate| !taken(candidate))
            .unwrap_or_else(|| wanted.to_string())
    }

    /// Rename a group; its agents stay in it, by id.
    pub fn rename_group(&mut self, index: usize, name: &str) {
        if self.groups.get(index).is_none() {
            return;
        }
        self.groups[index].name = self.unique_group_name(name, Some(index));
    }

    /// Delete a group, leaving its agents in the project as ungrouped rows.
    /// Dissolving a group must never remove work. The group removed, if
    /// there was one at `index`.
    pub fn remove_group(&mut self, index: usize) -> Option<AgentGroup> {
        if index >= self.groups.len() {
            return None;
        }
        let group = self.groups.remove(index);
        for agent in &mut self.agents {
            if agent.group.as_ref() == Some(&group.id) {
                agent.group = None;
            }
        }
        self.normalize_agent_order();
        Some(group)
    }

    /// Where an agent sorts in the sidebar: the ungrouped run first, then
    /// each group in `groups` order.
    fn agent_rank(&self, agent: &AgentRecord) -> usize {
        self.group_of(agent)
            .and_then(|name| self.group_index(name))
            .map_or(0, |index| index + 1)
    }

    /// Keep the stored order equal to the displayed order: ungrouped rows,
    /// then each group's members contiguously. Holding this invariant is what
    /// lets the drag code keep working in plain list indices.
    pub fn normalize_agent_order(&mut self) {
        let ranks: Vec<usize> = self.agents.iter().map(|a| self.agent_rank(a)).collect();
        let mut ranked: Vec<(usize, AgentRecord)> =
            ranks.into_iter().zip(self.agents.drain(..)).collect();
        // Stable, so the order *within* each run survives the partition.
        ranked.sort_by_key(|(rank, _)| *rank);
        self.agents = ranked.into_iter().map(|(_, agent)| agent).collect();
    }

    /// Repair what a state file should never contain: unnamed groups (an
    /// inline rename the app died in the middle of), two groups with one
    /// name or one id, and membership pointing at none. Membership by name,
    /// from files before groups had ids, is moved over to the group's id.
    pub fn normalize(&mut self) {
        let mut kept: Vec<&AgentGroup> = Vec::new();
        let groups = std::mem::take(&mut self.groups);
        for group in &groups {
            let taken = kept
                .iter()
                .any(|other| other.name == group.name || other.id == group.id);
            if !group.name.trim().is_empty() && !taken {
                kept.push(group);
            }
        }
        for agent in &mut self.agents {
            let Some(old) = agent.group.as_deref() else {
                continue;
            };
            let by_id = kept.iter().find(|group| group.id == old);
            let by_name = || kept.iter().find(|group| group.name == old);
            agent.group = by_id.or_else(by_name).map(|group| group.id.clone());
        }
        self.groups = kept.into_iter().cloned().collect();
        self.normalize_agent_order();
    }

    /// The agents in display order with a pending drag applied. The sidebar
    /// draws from this so a drag shows its result — new position *and* new
    /// group — before the drop lands.
    pub fn previewed_agents(&self, pending: Option<PendingAgentMove<'_>>) -> Vec<AgentRow> {
        let mut rows: Vec<AgentRow> = self
            .agents
            .iter()
            .enumerate()
            .map(|(index, agent)| AgentRow {
                index,
                group: self.group_of(agent).map(str::to_string),
            })
            .collect();
        let Some(pending) = pending else {
            return rows;
        };
        let id_at = |rows: &[AgentRow], id: &AgentId| {
            rows.iter().position(|row| &self.agents[row.index].id == id)
        };
        let Some(at) = id_at(&rows, pending.from) else {
            return rows;
        };
        let mut moved = rows.remove(at);
        moved.group = pending.group.map(str::to_string);
        let insert = match pending.to {
            Some(to) => id_at(&rows, to),
            // Dropped on a header: the top of that group's run. An empty
            // group has no run to find, and the index then doesn't matter —
            // rows are drawn per group, so it lands under that header either
            // way.
            None => rows
                .iter()
                .position(|row| row.group.as_deref() == pending.group),
        }
        .unwrap_or(rows.len());
        rows.insert(insert, moved);
        rows
    }
}

/// One agent's row in the sidebar, as [`ProjectRecord::previewed_agents`]
/// lays them out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentRow {
    /// Index into the project's `agents`.
    pub index: usize,
    /// The group it renders under, by id.
    pub group: Option<GroupId>,
}

impl PresetRecord {
    /// Give a sandboxed preset the git-root mount if it was saved before that
    /// became a default. Without it the agent's worktree has no working git —
    /// `.git` there is a file pointing into `<git root>/.git/worktrees/…`,
    /// which the sandbox can't see — so this is repairing a broken sandbox,
    /// not overriding a preference.
    fn migrate_git_root_mount(&mut self) {
        let Some(command) = with_git_root_mount(&self.command) else {
            return;
        };
        crate::log::info(format!(
            "preset `{}`: added the git root mount ({MOUNT_GIT_ROOT})",
            self.name
        ));
        self.command = command;
    }

    /// This preset with everything it inherits folded into it: the ancestors'
    /// environment in front of its own, and [`PARENT_COMMAND_VAR`] in its
    /// command replaced by the command of the preset it extends.
    ///
    /// Flattened each time an agent that refers to the preset starts (see
    /// [`AgentRecord::launch`]), so editing any preset in the chain reaches
    /// it on its next start; and once, into an agent's own command and
    /// environment, when it is customized away from its preset.
    ///
    /// Environments are not folded together: [`Self::env_chain`] keeps one
    /// per preset, ancestors first, and a child's variable of a name its
    /// parent set simply comes later — so it wins, and may build on the
    /// parent's value by naming it.
    pub fn resolved(&self, presets: &[PresetRecord]) -> Resolved {
        let mut chain = self.ancestry(presets).into_iter();
        let Some(root) = chain.next() else {
            return Resolved {
                name: self.name.clone(),
                command: self.command.clone(),
                env: vec![self.env.clone()],
                env_presets: self.env_presets.clone(),
                cli: self.cli.clone(),
                setup: fold_setups([self]),
            };
        };
        let mut command = root.command.clone();
        let mut env_presets = root.env_presets.clone();
        let mut cli = root.cli.clone();
        for preset in chain {
            command = splice_parent_command(&preset.command, &command);
            cli = preset.cli.over(&cli);
            for name in &preset.env_presets {
                if !env_presets.contains(name) {
                    env_presets.push(name.clone());
                }
            }
        }
        Resolved {
            name: self.name.clone(),
            command,
            setup: fold_setups(self.ancestry(presets)),
            // The chain as composed, not one entry per name: two
            // environments may well set one name, and what a process ends
            // up with is decided where values are resolved, which is the
            // one place that runs bash over them.
            env: self.env_chain(presets),
            env_presets,
            cli,
        }
    }

    /// What this preset and everything it extends contribute to one start,
    /// ancestors first.
    ///
    /// The same walk [`Self::resolved`] uses, so what is shown and what runs
    /// cannot disagree about order or about what is in it — they differ only
    /// in that one is collapsed to be stored.
    pub fn env_chain(&self, presets: &[PresetRecord]) -> EnvChain {
        self.ancestry(presets)
            .into_iter()
            .map(|preset| preset.env.clone())
            .collect()
    }

    /// The presets this one is built out of, the oldest ancestor first and
    /// this preset last.
    ///
    /// A chain that names a preset twice, or one that has since been deleted,
    /// stops where it breaks and says so: the alternative is a preset that
    /// either loops forever or silently runs the wrong command.
    fn ancestry<'a>(&'a self, presets: &'a [PresetRecord]) -> Vec<&'a PresetRecord> {
        let mut chain = vec![self];
        let mut seen = vec![self.name.as_str()];
        let mut current = self;
        while let Some(parent) = current.parent.as_deref() {
            if seen.contains(&parent) {
                crate::log::error(format!(
                    "preset `{}`: `{parent}` extends itself through this chain — \
                     everything above it is ignored",
                    self.name
                ));
                break;
            }
            let Some(found) = presets.iter().find(|preset| preset.name == parent) else {
                crate::log::error(format!(
                    "preset `{}`: extends `{parent}`, which no preset is named — \
                     running it as though it extended nothing",
                    self.name
                ));
                break;
            };
            seen.push(parent);
            chain.push(found);
            current = found;
        }
        chain.reverse();
        chain
    }

    /// Fold a pre-`RESUME_FLAG` state file's second command line into this
    /// one. The old `resume_command` was the command repeated with a resume
    /// flag on the end; anything *between* the two was a separator the wrapper
    /// needs (`--` for claude-isol), which now belongs to the command itself.
    fn migrate_resume_command(&mut self) {
        let Some(legacy) = self.resume_command.take() else {
            return;
        };
        let (legacy, command) = (legacy.trim(), self.command.trim().to_string());
        if let Some(separator) = legacy
            .strip_prefix(&command)
            .and_then(|rest| rest.trim().strip_suffix(RESUME_FLAG))
        {
            let separator = separator.trim();
            if !separator.is_empty() {
                self.command = format!("{command} {separator}");
            }
            return;
        }
        // Hand-written and not expressible as "command + flag" any more. Say
        // so rather than silently changing what the preset does.
        crate::log::error(format!(
            "preset `{}`: resume command `{legacy}` cannot be expressed as `{command} \
             {RESUME_FLAG}` — resuming will use the latter; adjust the preset if that is wrong",
            self.name
        ));
    }
}

/// Mounts the project's git root into a sandboxed agent at its own path. An
/// agent's workdir is usually a worktree whose `.git` is a *file* pointing
/// into `<git root>/.git/worktrees/…`, so a sandbox that sees only the workdir
/// has no working git — and neither do the build caches that live next to it.
/// `-v` is repeatable, understood by both of `claude-isol`'s modes, and must
/// come before the `--` separator: everything after that goes to the agent.
pub const MOUNT_GIT_ROOT: &str = "-v $HARMONIUM_TASK_GIT_ROOT:$HARMONIUM_TASK_GIT_ROOT";

/// The sandbox wrapper the mount is meaningful for. Other commands are left
/// alone: harmonium has no way to know how they spell a bind mount.
const ISOLATION_WRAPPER: &str = "claude-isol";

/// `command` with [`MOUNT_GIT_ROOT`] inserted, or `None` if it doesn't need it
/// — not a sandboxed command, or already mounting the git root.
///
/// The fragment goes in front of the `--` separator when there is one, so it
/// reaches the wrapper rather than the agent behind it. That also makes this
/// correct for a stored resume command (`… -- --continue`), where appending
/// would put the mount on the wrong side of the separator.
fn with_git_root_mount(command: &str) -> Option<String> {
    let program = command.split_whitespace().next()?;
    let program = program.rsplit('/').next().unwrap_or(program);
    if program != ISOLATION_WRAPPER || command.contains("HARMONIUM_TASK_GIT_ROOT") {
        return None;
    }
    let mut words: Vec<&str> = command.split_whitespace().collect();
    let at = words
        .iter()
        .position(|word| *word == "--")
        .unwrap_or(words.len());
    words.splice(at..at, MOUNT_GIT_ROOT.split(' '));
    Some(words.join(" "))
}

/// `command` with every [`PARENT_COMMAND_VAR`] reference replaced by `parent`.
///
/// Only that one name is touched. The task variables are left exactly as
/// written, because they are expanded per spawn against the values that run
/// has — expanding them here would bake one agent's worktree into the preset.
/// `$$` is passed through untouched too: to bash that is its own process
/// id, so it is not a reference to anything this step should replace.
fn splice_parent_command(command: &str, parent: &str) -> String {
    crate::shell_syntax::splice_var(command, PARENT_COMMAND_VAR, parent)
}

/// Appended to a preset's command to resume its session instead of starting a
/// new one: claude's spelling, and what [`AgentCli::resume_flag`] defaults to.
pub const RESUME_FLAG: &str = "--continue";

/// Flags that make claude run once on a prompt and exit; what
/// [`AgentCli::oneshot_flags`] defaults to.
pub const ONESHOT_FLAGS: &str = "-p";

/// The flag claude takes a model with; what [`AgentCli::model_flag`]
/// defaults to.
pub const MODEL_FLAG: &str = "--model";

/// How an agent CLI is told what harmonium appends to its command: the task,
/// that it should resume, that it should run one-shot, and with which model.
///
/// Each is `None` to take it from the preset extended, and at the root of the
/// chain claude's spelling — so a preset saved before these existed, which
/// has none of them, runs exactly as it did. Unset ones are not written, for
/// the same reason. The resume, one-shot and model flags are appended to the
/// command as text and word-split with it, so they may name variables; the
/// prompt flag goes in front of the task, which is one argument of its own.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct AgentCli {
    /// Put in front of the task on a first start. Empty: the task is a
    /// positional argument, as claude takes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_flag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_flag: Option<String>,
    /// Make the CLI run one-shot: no TUI, the prompt as an argument, the
    /// answer on stdout, and exit — what the planner runs it as. Come right
    /// after the command, so a subcommand (`run`) works here too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oneshot_flags: Option<String>,
    /// Followed by the model for a one-shot run; the interactive session is
    /// not given one. Empty: no model is passed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_flag: Option<String>,
    /// The model the planner runs this CLI with, in its own spelling — what
    /// one CLI calls `haiku` another calls `anthropic/claude-haiku-4-5`.
    /// Unset: the planner's model from the settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub planner_model: Option<String>,
}

impl AgentCli {
    /// These over `base`: whatever this one leaves unset, `base` says.
    pub fn over(&self, base: &AgentCli) -> AgentCli {
        let pick =
            |own: &Option<String>, base: &Option<String>| own.clone().or_else(|| base.clone());
        AgentCli {
            prompt_flag: pick(&self.prompt_flag, &base.prompt_flag),
            resume_flag: pick(&self.resume_flag, &base.resume_flag),
            oneshot_flags: pick(&self.oneshot_flags, &base.oneshot_flags),
            model_flag: pick(&self.model_flag, &base.model_flag),
            planner_model: pick(&self.planner_model, &base.planner_model),
        }
    }

    pub fn prompt_flag(&self) -> &str {
        self.prompt_flag.as_deref().unwrap_or("").trim()
    }

    pub fn resume_flag(&self) -> &str {
        self.resume_flag.as_deref().unwrap_or(RESUME_FLAG).trim()
    }

    pub fn oneshot_flags(&self) -> &str {
        self.oneshot_flags
            .as_deref()
            .unwrap_or(ONESHOT_FLAGS)
            .trim()
    }

    pub fn model_flag(&self) -> &str {
        self.model_flag.as_deref().unwrap_or(MODEL_FLAG).trim()
    }

    /// The model the planner runs this CLI with: its own, else `fallback`,
    /// the planner's model from the settings.
    pub fn planner_model<'a>(&'a self, fallback: &'a str) -> &'a str {
        match self.planner_model.as_deref().map(str::trim) {
            Some(model) if !model.is_empty() => model,
            _ => fallback,
        }
    }

    /// `command` resuming its session rather than starting a new one.
    pub fn resuming(&self, command: &str) -> String {
        words(command.trim(), self.resume_flag())
    }

    /// `command` as a first start runs it: with the prompt flag, which the
    /// task then follows.
    pub fn prompting(&self, command: &str) -> String {
        words(command.trim(), self.prompt_flag())
    }

    /// `command` run one-shot, as the planner runs it: with `model` when
    /// there is one and a flag to give it with. The prompt goes after.
    pub fn oneshot(&self, command: &str, model: &str) -> String {
        let command = words(command.trim(), self.oneshot_flags());
        match (self.model_flag(), model.trim()) {
            ("", _) | (_, "") => command,
            (flag, model) => format!("{command} {flag} {model}"),
        }
    }
}

/// Which workspace a new agent gets. The task description always decides the
/// agent's *name*; this only decides where it works.
///
/// Deliberately not persisted: the spawn dialog opens on `Auto` every time.
/// Forcing a workspace is a decision about one task, so carrying it over to
/// the next one would quietly put work in the wrong place.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceMode {
    /// Derived from the task description, along with everything else: a new
    /// branch, an existing one the task refers to, or the base checkout.
    #[default]
    Auto,
    /// Always a worktree on its own branch, whatever the task sounds like.
    NewWorktree,
    /// Always the project's own checkout — no worktree, no branch of its own.
    RepoRoot,
}

impl WorkspaceMode {
    pub const ALL: [WorkspaceMode; 3] = [
        WorkspaceMode::Auto,
        WorkspaceMode::NewWorktree,
        WorkspaceMode::RepoRoot,
    ];

    pub fn label(self) -> &'static str {
        match self {
            WorkspaceMode::Auto => "Auto",
            WorkspaceMode::NewWorktree => "New worktree",
            WorkspaceMode::RepoRoot => "Repository root",
        }
    }
}

/// A preset with everything it inherits folded in: what a start is made of.
///
/// Not a [`PresetRecord`]: that is the stored shape, where `parent` and
/// `template` describe how a preset is built out of others, while this is
/// the result of having done it. Its environment is an [`EnvChain`] rather
/// than an [`Env`] because several environments go into it, and a name may
/// appear in more than one of them.
#[derive(Clone, Debug, PartialEq)]
pub struct Resolved {
    pub name: String,
    pub command: String,
    pub env: EnvChain,
    pub env_presets: Vec<String>,
    /// The nearest setting of each along the chain; unset ones are claude's.
    pub cli: AgentCli,
    /// The setup script a start runs, the chain folded into it; see
    /// [`PresetRecord::setup`]. Empty when no preset in the chain has one,
    /// which is [`DEFAULT_PRESET_SETUP`].
    pub setup: String,
}

impl Resolved {
    /// The command line that runs this preset's agent as the planner: print
    /// mode, a model — the preset's own, else `model` from the settings — and
    /// (appended by the planner itself) the prompt.
    pub fn planner_command(&self, model: &str) -> String {
        self.cli
            .oneshot(&self.command, self.cli.planner_model(model))
    }
}

/// What an agent's session is started with: its command, with and without
/// the resume flag, and its own environment — the one laid over the
/// environments it extends.
#[derive(Clone, Debug, PartialEq)]
pub struct Launch {
    pub start: String,
    pub resume: String,
    pub env: EnvChain,
    /// How the CLI is told the rest; see [`Self::with_task`].
    pub cli: AgentCli,
    /// The preset's setup, as [`Resolved::setup`]: empty runs the
    /// environments' setups one by one.
    pub setup: String,
}

impl Launch {
    /// The first start of a new agent's session: the command, with the
    /// prompt flag the task (appended as its own argument) has to follow.
    pub fn with_task(&self) -> String {
        self.cli.prompting(&self.start)
    }
}

impl AgentRecord {
    /// How to start this agent: from its preset, resolved now, when it refers
    /// to one, or from its own command and environment when it does not.
    ///
    /// A preset that no longer exists is an error, not a fallback. An agent
    /// that quietly started on the built-in `claude` — outside the sandbox
    /// its preset put it in, say — would be running something other than it
    /// did yesterday with nothing on screen to say so.
    pub fn launch(&self, presets: &[PresetRecord]) -> Result<Launch, String> {
        let Some(name) = self.preset.as_deref() else {
            return Ok(Launch {
                start: self.start_command(),
                resume: self.resume_command(),
                env: vec![self.env.clone()],
                cli: self.cli.clone(),
                setup: self.setup.clone(),
            });
        };
        let Some(preset) = presets.iter().find(|preset| preset.name == name) else {
            return Err(format!(
                "agent `{}` runs the preset `{name}`, which no longer exists — \
                 pick a preset for it in Edit agent",
                self.name
            ));
        };
        let resolved = preset.resolved(presets);
        let start = or_default_command(&resolved.command);
        Ok(Launch {
            resume: resolved.cli.resuming(&start),
            start,
            cli: resolved.cli,
            setup: resolved.setup,
            // The chain, uncollapsed: a value of the preset's that overrides
            // one of its parent's reads it from the entry above, the way it
            // would in a shell.
            env: preset.env_chain(presets),
        })
    }

    /// The command line that resumes this agent's session: what it was
    /// spawned with, plus the resume flag.
    ///
    /// Derived, not stored. The two were written side by side and could only
    /// ever say the same thing, so keeping both meant keeping them in step —
    /// and the migration that adds a missing mount had to remember to patch
    /// each one. An old state file still carries the stored copy; it is used
    /// only when the spawn command is missing, and dropped on the next save.
    pub fn resume_command(&self) -> String {
        match self.command.as_deref().map(str::trim) {
            Some(command) if !command.is_empty() => self.cli.resuming(command),
            _ => self
                .resume_command
                .clone()
                .unwrap_or_else(|| self.cli.resuming(DEFAULT_AGENT_COMMAND)),
        }
    }

    /// The command line that starts this agent's session over: what it was
    /// spawned with, and nothing appended. The session it had is left on
    /// disk — nothing here deletes it — but the new one does not open it.
    pub fn start_command(&self) -> String {
        // The legacy stored resume line is a command *plus* the flag, so it
        // is no use here; a record with no command of its own falls back to
        // the same built-in the resume path does.
        or_default_command(self.command.as_deref().unwrap_or_default())
    }

    /// What this agent runs, as the dialogs edit it.
    pub fn runs(&self) -> Runs {
        match &self.preset {
            Some(preset) => Runs::Preset(preset.clone()),
            None => Runs::Own {
                command: self.command.clone().unwrap_or_default(),
                env: self.env.clone(),
                cli: self.cli.clone(),
                setup: self.setup.clone(),
            },
        }
    }

    /// Make this agent run `runs`. Following a preset holds nothing of its
    /// own: a stale command left beside the name would only be something to
    /// mistake for what runs. An emptied command is a removed one, not a
    /// blank — the agent falls back to [`DEFAULT_AGENT_COMMAND`] rather than
    /// running nothing.
    pub fn set_runs(&mut self, runs: Runs) {
        match runs {
            Runs::Preset(preset) => {
                self.preset = Some(preset);
                self.command = None;
                self.env = Env::default();
                self.cli = AgentCli::default();
                self.setup = String::new();
            }
            Runs::Own {
                command,
                env,
                cli,
                setup,
            } => {
                self.preset = None;
                self.command = (!command.trim().is_empty()).then_some(command);
                self.env = env;
                self.cli = cli;
                self.setup = setup;
            }
        }
    }
}

/// What an agent runs: the stored shape of [`AgentRecord`]'s `preset`,
/// `command` and `env`, as one choice.
#[derive(Clone, Debug, PartialEq)]
pub enum Runs {
    /// A preset, by name, resolved afresh at every start — so editing the
    /// preset reaches the agent.
    Preset(String),
    /// A command and environment of the agent's own, which no preset edit
    /// reaches. An empty command is [`DEFAULT_AGENT_COMMAND`]. `cli` and
    /// `setup` are the preset's it was customized away from, as that
    /// command still needs them.
    Own {
        command: String,
        env: Env,
        cli: AgentCli,
        setup: String,
    },
}

/// What an agent runs when nothing says otherwise: no preset, or a preset
/// or command that is empty.
pub const DEFAULT_AGENT_COMMAND: &str = "claude";

/// `command`, or [`DEFAULT_AGENT_COMMAND`] when it is blank.
pub fn or_default_command(command: &str) -> String {
    match command.trim() {
        "" => DEFAULT_AGENT_COMMAND.to_string(),
        command => command.to_string(),
    }
}

/// A named bundle of environment variables, extendable and attachable.
///
/// Separate from [`PresetRecord`] because the two are shaped differently: a
/// agent preset is one command with one lineage, while an environment is a
/// set, and sets combine. Several of these can be put on one agent — a
/// cluster's account and partition, a wrapper's paths, a debugging switch —
/// where asking for several *commands* would be meaningless.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct EnvPresetRecord {
    pub name: String,
    #[serde(default)]
    pub env: Env,
    /// Environment presets this one is built out of. Several, unlike a
    /// an agent preset's single parent: combining sets is well defined, and
    /// the whole reason to name one is to put it in more than one place.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extends: Vec<String>,
    /// Offered to agents, one at a time, but not to the presets and the
    /// planner, which everyone's agents share. Only what is offered changes:
    /// a preset that already names it keeps it, and it still applies.
    #[serde(default, skip_serializing_if = "is_false")]
    pub agents_only: bool,
    /// What it is offered to; see [`ValidFor`]. Like `agents_only`, this
    /// narrows only what is offered: whatever already holds it keeps it.
    #[serde(default, skip_serializing_if = "ValidFor::is_everywhere")]
    pub valid_for: ValidFor,
    /// Bash run on the host before an agent that holds this environment
    /// starts: in the agent's workdir, with the environment already
    /// resolved and expanded, so it can prepare what the variables point
    /// at — a directory to mount, a file to write. What it `export`s is added
    /// to the agent's environment (see [`crate::launch::run_setup`]).
    ///
    /// It runs on *every* start, resume and restore included, so it has to
    /// be idempotent; `mkdir -p` is, `mkdir` is not. A non-zero exit stops
    /// the start and says so, rather than launching into a half-made setup
    /// and failing later somewhere less obvious.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub setup: String,
}

/// The agent presets and environments an environment is offered to. Empty
/// is everywhere; otherwise only what is named here.
///
/// A preset named here covers the presets extending it too, and the agents
/// following any of them: picking the sandbox base should not mean picking
/// every sandbox built on it one by one. An environment named here may
/// extend it; one that is not, may not. Two lists rather than one, because
/// a preset and an environment may well share a name.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct ValidFor {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub presets: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub environments: Vec<String>,
}

impl ValidFor {
    pub fn is_everywhere(&self) -> bool {
        self.presets.is_empty() && self.environments.is_empty()
    }

    /// Whether an agent or preset running `lineage` — a preset and those it
    /// extends, in any order — is offered it. `None` is no preset at all: an
    /// agent with a command of its own, or the planner without a preset.
    pub fn allows_lineage<'a>(&self, lineage: impl IntoIterator<Item = &'a str>) -> bool {
        self.is_everywhere()
            || lineage
                .into_iter()
                .any(|name| self.presets.iter().any(|preset| preset == name))
    }

    /// Whether the preset `preset` — and an agent following it — is offered
    /// it, looking through what the preset extends.
    pub fn allows_preset(&self, preset: Option<&str>, presets: &[PresetRecord]) -> bool {
        self.allows_lineage(
            preset
                .map(|name| preset_lineage(name, presets))
                .unwrap_or_default(),
        )
    }
}

/// `name` and the presets it extends, nearest first. Quiet about a loop or a
/// missing parent, which [`PresetRecord::resolved`] already reports: this is
/// asked on every frame a dialog draws.
fn preset_lineage<'a>(name: &'a str, presets: &'a [PresetRecord]) -> Vec<&'a str> {
    let mut lineage = vec![name];
    let mut current = name;
    while let Some(parent) = presets
        .iter()
        .find(|preset| preset.name == current)
        .and_then(|preset| preset.parent.as_deref())
    {
        if lineage.contains(&parent) {
            break;
        }
        lineage.push(parent);
        current = parent;
    }
    lineage
}

/// The environments `names` stands for, ancestors ahead of the presets that
/// extend them, each kept as it is.
///
/// Each preset contributes once however many times it is reached: extending
/// two presets that both extend a third is the obvious way to use these, and
/// a variable applied twice would be a variable whose value depends on how
/// many paths led to it. It lands at the earliest point something needed it,
/// so what is built on it still comes after.
///
/// Like the preset an agent follows, this is resolved at every start rather
/// than copied onto the agent: fixing a mount in one place and having
/// it reach the agents that extend it is the point. A name nothing matches,
/// or a cycle, is logged and skipped — the alternative is an agent that
/// either does not start or starts with half an environment and no word
/// about it.
/// Sort `items` into `order`, by the names `name` gives them. One `order`
/// does not name keeps its place among the others, after all that it does.
pub fn sort_by_environment_order<T>(items: &mut [T], order: &[String], name: impl Fn(&T) -> &str) {
    items.sort_by_key(|item| {
        let name = name(item);
        order
            .iter()
            .position(|held| held == name)
            .unwrap_or(usize::MAX)
    });
}

pub fn resolve_env_presets(names: &[String], presets: &[EnvPresetRecord]) -> EnvChain {
    env_presets_in_order(names, presets)
        .into_iter()
        .map(|preset| preset.env.clone())
        .collect()
}

/// The environments one launch is composed of, in the order they apply.
///
/// Composition joins nothing: each [`Env`] keeps its own entries, where a
/// name appears once, and the order of the chain says which one applies
/// later. Resolution walks it — environment by environment, variable by
/// variable, each value evaluated by bash with everything resolved before
/// it (see `launch::resolve_env`) — so a value overriding another can
/// read it, `PATH=$PATH:/x`, because the earlier value is in the scope
/// bash is given. Nothing is substituted textually anywhere, and no type
/// here has to allow one name twice.
pub type EnvChain = Vec<Env>;

/// A chain's entries in the order they apply, for filling the one editor
/// that customizes them.
///
/// A name two environments in the chain set appears twice here, which is
/// what the editor then shows: it is the chain being taken over by hand,
/// and which of the two was meant is the only thing it cannot decide for
/// itself.
pub fn chain_vars(chain: &[Env]) -> Vec<EnvVar> {
    chain
        .iter()
        .flat_map(|env| env.vars().iter().cloned())
        .collect()
}

/// A chain without the variables named in `names`.
///
/// The counterpart of [`Env::without`] for what composition produces: used
/// where the planner is given an environment an extension set up for one
/// agent's session.
pub fn chain_without(chain: EnvChain, names: &[String]) -> EnvChain {
    chain.into_iter().map(|env| env.without(names)).collect()
}

/// The setup scripts of `names` and everything they extend, each with the
/// environment it came from, in the order they must run.
///
/// Same walk as [`resolve_env_presets`], and deliberately so: an environment
/// reached twice contributes once, ancestors go before what extends them,
/// and a script runs in the order its variables are resolved. Environments
/// with nothing to run are left out rather than returned empty.
pub fn resolve_env_setups(names: &[String], presets: &[EnvPresetRecord]) -> Vec<Setup> {
    env_presets_in_order(names, presets)
        .into_iter()
        .filter(|preset| !preset.setup.trim().is_empty())
        .map(|preset| Setup {
            environment: preset.name.clone(),
            script: preset.setup.clone(),
        })
        .collect()
}

/// One environment's setup script, as a start runs it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Setup {
    /// The environment it comes from, to say whose script failed.
    pub environment: String,
    pub script: String,
}

/// `names` and everything they extend, ancestors first, each exactly once.
///
/// The one walk both resolvers use, so what an environment contributes and
/// what it runs can never disagree about order or about being reached at
/// all. A cycle and a name nothing answers to are logged and skipped, which
/// is what lets the rest of a settings file still work.
fn env_presets_in_order<'a>(
    names: &'a [String],
    presets: &'a [EnvPresetRecord],
) -> Vec<&'a EnvPresetRecord> {
    let mut found: Vec<&'a EnvPresetRecord> = Vec::new();
    let mut done: Vec<&'a str> = Vec::new();
    let mut path: Vec<&'a str> = Vec::new();

    fn visit<'a>(
        name: &'a str,
        presets: &'a [EnvPresetRecord],
        found: &mut Vec<&'a EnvPresetRecord>,
        done: &mut Vec<&'a str>,
        path: &mut Vec<&'a str>,
    ) {
        if done.contains(&name) {
            return;
        }
        if path.contains(&name) {
            crate::log::error(format!(
                "environment `{name}`: extends itself through this chain — \
                 the loop is ignored"
            ));
            return;
        }
        let Some(preset) = presets.iter().find(|preset| preset.name == name) else {
            crate::log::error(format!(
                "environment `{name}`: nothing is named this — skipped"
            ));
            return;
        };
        path.push(name);
        for parent in &preset.extends {
            visit(parent, presets, found, done, path);
        }
        path.pop();
        done.push(name);
        found.push(preset);
    }

    for name in names {
        visit(name, presets, &mut found, &mut done, &mut path);
    }
    found
}

/// A named agent command configuration selectable when spawning a task.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct PresetRecord {
    pub name: String,
    /// How to launch the agent. Everything else is appended to it as further
    /// arguments: the task text when spawning, [`RESUME_FLAG`] when resuming,
    /// the planner's flags and prompt when this preset plans. A wrapper that
    /// needs a separator before the agent's own flags carries it here — the
    /// shipped `claude-isol` presets end in `--` for exactly that reason.
    pub command: String,
    /// Legacy: a second, near-identical command line for resuming. Read from
    /// old state files and folded into nothing — the flag is appended now —
    /// but never written back.
    #[serde(default, skip_serializing)]
    pub resume_command: Option<String>,
    /// Environment for the agent's processes. Applies to the agent session,
    /// its resumes and its shell tabs, unlike a `KEY=value` prefix on
    /// `command`, which only reaches the process that command starts.
    #[serde(default)]
    pub env: Env,
    /// Name of the preset this one extends, if any. The parent's environment
    /// comes before this preset's own, and the parent's command is available
    /// to this one's as [`PARENT_COMMAND_VAR`]. Skipped when absent so a
    /// state file written without inheritance looks exactly as it did before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    /// Only here to be extended, never to be run. A template is kept out of
    /// the pickers that choose what to spawn or plan with, which is what lets
    /// a base preset hold a fragment — the wrapper without its separator —
    /// that would do the wrong thing on its own.
    #[serde(default, skip_serializing_if = "is_false")]
    pub template: bool,
    /// Never what a new task's form opens on, neither as the default nor as
    /// the last one used: a preset that may be unsafe — one that skips
    /// permission prompts, say — only runs when picked on purpose.
    #[serde(default, skip_serializing_if = "is_false")]
    pub never_default: bool,
    /// Environments this preset extends, by name. Picking the preset ticks
    /// them in the spawn dialog — where this one agent may still change
    /// them — so they reach the agent the way any it is given do. A child
    /// preset adds its own to its parent's.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env_presets: Vec<String>,
    /// How the CLI this runs takes what harmonium appends; see [`AgentCli`].
    #[serde(flatten)]
    pub cli: AgentCli,
    /// Bash run on the host before the agent starts, in place of its
    /// environments' setups: it is handed them, and runs them — or not, or
    /// in between its own steps — itself. Empty is the parent's setup, and
    /// at the root of the chain [`DEFAULT_PRESET_SETUP`], which runs them
    /// all in order; so a preset saved before this existed starts exactly
    /// as it did, and is written back without it.
    ///
    /// It runs as an environment's setup does (see
    /// [`EnvPresetRecord::setup`]): on every start, with `-e`, the start
    /// stopping if it fails. In it, [`ENV_SETUPS_VAR`] maps each of the
    /// agent's environments that has a setup to its script, and
    /// [`ENV_SETUP_NAMES_VAR`] lists those names in the order they apply —
    /// bash's associative arrays keep none. [`PARENT_SETUP_VAR`] is the
    /// setup of the preset this one extends, or the default at the root, so
    /// a child can add to its parent's with `eval "$HARMONIUM_PARENT_SETUP"`.
    ///
    /// What it exports reaches the agent, as an environment's setup's does —
    /// including what the setups it runs export, since they run in the same
    /// bash. An `exit` in one of those ends this script there, and an `EXIT`
    /// trap set in any of them stops the exports from being read at all.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub setup: String,
}

fn is_false(value: &bool) -> bool {
    !value
}

/// What a preset's command calls the command of the preset it extends. It is
/// spliced in as text before the command is word-split, so the parent
/// contributes words rather than one argument with spaces in it, and the task
/// variables inside it are expanded later against the child's environment —
/// which is the point: the parent describes *how* to run something, the child
/// says what it runs it on.
pub const PARENT_COMMAND_VAR: &str = "HARMONIUM_PARENT_PRESET_CMD";

/// In a preset's setup: an associative array from each of the agent's
/// environments that has a setup to that setup's script.
pub const ENV_SETUPS_VAR: &str = "HARMONIUM_ENV_SETUPS";

/// In a preset's setup: the keys of [`ENV_SETUPS_VAR`], in the order the
/// environments apply.
pub const ENV_SETUP_NAMES_VAR: &str = "HARMONIUM_ENV_SETUP_NAMES";

/// In a preset's setup: the setup of the preset it extends, as text to
/// `eval`, or [`DEFAULT_PRESET_SETUP`] at the root. Evaluating it sets the
/// variable to the grandparent's in turn, which is what lets each level
/// reach the one above.
pub const PARENT_SETUP_VAR: &str = "HARMONIUM_PARENT_SETUP";

/// What a preset with no setup anywhere in its chain runs: every
/// environment's setup, in order, each seeing what those before it set.
pub const DEFAULT_PRESET_SETUP: &str = r#"for env in "${HARMONIUM_ENV_SETUP_NAMES[@]}"; do
  eval "${HARMONIUM_ENV_SETUPS[$env]}"
done"#;

/// A preset's setup as a start runs it: in place of the environments'
/// setups, which [`Self::script`] hands it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PresetSetup {
    /// Whose it is, for saying whose failed: `preset \`name\``, or the
    /// agent's for one customized away from its preset.
    pub from: String,
    /// The folded setup; see [`Resolved::setup`].
    pub script: String,
}

impl PresetSetup {
    /// `setup` from `from`, or `None` when it is empty: then the
    /// environments' setups run one by one, as they did before presets had
    /// setups — which [`DEFAULT_PRESET_SETUP`] only imitates.
    pub fn new(from: String, setup: &str) -> Option<Self> {
        (!setup.trim().is_empty()).then(|| Self {
            from,
            script: setup.to_string(),
        })
    }

    /// What bash runs: [`ENV_SETUPS_VAR`] and [`ENV_SETUP_NAMES_VAR`]
    /// declared from `environments`, then the setup. Declared, not
    /// exported: bash cannot export an array, and the setup is what reads
    /// them.
    pub fn script(&self, environments: &[Setup]) -> String {
        use crate::shell::quote;
        let names: Vec<String> = environments
            .iter()
            .map(|setup| quote(&setup.environment))
            .collect();
        let scripts: Vec<String> = environments
            .iter()
            .map(|setup| format!("[{}]={}", quote(&setup.environment), quote(&setup.script)))
            .collect();
        format!(
            "declare -a {ENV_SETUP_NAMES_VAR}=({})\n\
             declare -A {ENV_SETUPS_VAR}=({})\n{}",
            names.join(" "),
            scripts.join(" "),
            self.script,
        )
    }
}

/// The chain's setups folded into one script, ancestors first: empty while
/// no preset has one; after that, each one that does is preceded by an
/// assignment of [`PARENT_SETUP_VAR`] to the script folded so far, quoted —
/// [`DEFAULT_PRESET_SETUP`] for the first. Every level sets it, the root
/// too, so evaluating a parent's never finds the variable still naming
/// the script being run.
/// Customizing an agent away from its preset stores this, and a start only
/// needs this one string.
fn fold_setups<'a>(chain: impl IntoIterator<Item = &'a PresetRecord>) -> String {
    chain.into_iter().fold(String::new(), |parent, preset| {
        if preset.setup.trim().is_empty() {
            return parent;
        }
        let parent = if parent.is_empty() {
            DEFAULT_PRESET_SETUP
        } else {
            &parent
        };
        format!(
            "{PARENT_SETUP_VAR}={}\n{}",
            crate::shell::quote(parent),
            preset.setup
        )
    })
}

/// Whether `program` could actually be exec'd. Agent commands are exec'd
/// directly, without a shell, so this mirrors what the spawn will do: a name
/// is looked up in `PATH`, anything containing a `/` is taken as a path (`~`
/// included — nothing would expand it, so such a command genuinely can't run).
/// Only consulted when seeding defaults; saved presets are the user's list and
/// are never second-guessed.
fn program_available(program: &str) -> bool {
    fn executable(path: &Path) -> bool {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::metadata(path)
            .map(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }

    if program.is_empty() {
        return false;
    }
    if program.contains('/') {
        return executable(Path::new(program));
    }
    let Ok(path) = std::env::var("PATH") else {
        return false;
    };
    path.split(':')
        .filter(|dir| !dir.is_empty())
        .any(|dir| executable(&Path::new(dir).join(program)))
}

/// The presets a fresh install starts with. The sandboxed ones are only
/// created when `claude-isol` is actually installed: a preset that can't be
/// exec'd is a spawn failure waiting to happen, and most machines don't have
/// it. This is a one-time seeding decision — installing `claude-isol` later
/// doesn't retro-add them, since persisted presets are the user's own list.
pub fn default_presets() -> Vec<PresetRecord> {
    seeded_presets(
        program_available(ISOLATION_WRAPPER),
        opencode_setup_available(),
        seeded_environments(),
    )
}

/// Whether opencode is installed, and if so whether jq, which its setup
/// runs, is too.
fn opencode_setup_available() -> Option<bool> {
    program_available(OPENCODE_COMMAND).then(|| program_available(JQ))
}

/// What the opencode preset's setup builds its config with.
const JQ: &str = "jq";

/// The program opencode (opencode.ai) runs as, and the name of its preset.
const OPENCODE_COMMAND: &str = "opencode";

/// The planner's model as opencode names it: the settings' `haiku` is
/// claude's name for it, which opencode refuses ("Invalid model reference").
pub const OPENCODE_PLANNER_MODEL: &str = "anthropic/claude-haiku-4-5";

/// opencode, which spells two of the four things differently from claude:
/// its TUI takes the task as `--prompt` (a positional argument is a
/// directory to open), and it runs one-shot with the `run` subcommand,
/// whose `--model` wants `provider/model` — so it has a planner model of
/// its own, see [`OPENCODE_PLANNER_MODEL`]. All of them are set rather than
/// inherited from claude's spelling, so the settings dialog shows what
/// opencode takes.
///
/// With `jq`, it extends the environments, and its setup — see
/// [`opencode_setup`] — gives opencode what they provide. opencode reads
/// its config once per server, and by default every opencode shares one
/// server in the background, started with whichever agent came first:
/// `--standalone` gives each agent its own.
fn opencode_preset(environments: &[SeededEnvironment], jq: bool) -> PresetRecord {
    let (command, env_presets, setup) = match opencode_setup(environments).filter(|_| jq) {
        Some(setup) => (
            format!("{OPENCODE_COMMAND} --standalone"),
            environment_names(environments),
            setup,
        ),
        None => (OPENCODE_COMMAND.to_string(), Vec::new(), String::new()),
    };
    PresetRecord {
        name: OPENCODE_COMMAND.into(),
        command,
        env_presets,
        setup,
        cli: AgentCli {
            prompt_flag: Some("--prompt".into()),
            resume_flag: Some("--continue".into()),
            oneshot_flags: Some("run".into()),
            model_flag: Some("--model".into()),
            planner_model: Some(OPENCODE_PLANNER_MODEL.into()),
        },
        ..PresetRecord::default()
    }
}

/// Give an opencode preset seeded before presets had a planner model of
/// their own the one it is seeded with now: without it the planner hands
/// opencode claude's `haiku`, and every spawn planned through it fails.
/// Only a preset still exactly as it was seeded is touched.
fn migrate_seeded_opencode(presets: &mut [PresetRecord]) {
    let seeded = opencode_preset(&[], false);
    let before = AgentCli {
        planner_model: None,
        ..seeded.cli.clone()
    };
    for preset in presets {
        if preset.command.trim() == seeded.command
            && preset.parent.is_none()
            && preset.cli == before
        {
            crate::log::info(format!(
                "preset `{}`: now plans with {OPENCODE_PLANNER_MODEL}",
                preset.name
            ));
            preset.cli.planner_model = seeded.cli.planner_model.clone();
        }
    }
}

/// The opencode preset's setup, handing opencode what the environments
/// provide: opencode takes no flags for them, but reads a config from
/// `OPENCODE_CONFIG_CONTENT` on top of its config files. After the
/// environments' own setups, it adds each one's part to what the user
/// exported there and exports the result. `None` when no environment has
/// anything for opencode.
fn opencode_setup(environments: &[SeededEnvironment]) -> Option<String> {
    let parts: Vec<&str> = environments
        .iter()
        .map(|environment| environment.opencode_setup)
        .filter(|part| !part.is_empty())
        .collect();
    if parts.is_empty() {
        return None;
    }
    Some(format!(
        "# The environments' own setups.\n\
         eval \"${PARENT_SETUP_VAR}\"\n\
         \n\
         # opencode reads OPENCODE_CONFIG_CONTENT on top of its config files: what\n\
         # the environments provide goes in with what you exported there.\n\
         config=${{OPENCODE_CONFIG_CONTENT:-}}\n\
         [ -n \"$config\" ] || config='{{}}'\n\
         {}\n\
         export OPENCODE_CONFIG_CONTENT=\"$config\"\n",
        parts.join("\n")
    ))
}

/// An opencode preset still as it was first seeded, naming nothing, brought
/// up to the one seeded now: the environments ticked and the setup that
/// hands them to opencode. Only where jq is installed, as when seeding.
fn migrate_opencode(presets: &mut [PresetRecord], environments: &[SeededEnvironment]) {
    let Some(preset) = presets.iter_mut().find(|preset| {
        preset.name == OPENCODE_COMMAND
            && preset.parent.is_none()
            && preset.command.trim() == OPENCODE_COMMAND
            && preset.env_presets.is_empty()
            && preset.env.vars().is_empty()
            && preset.setup.trim().is_empty()
    }) else {
        return;
    };
    let seeded = opencode_preset(environments, program_available(JQ));
    if seeded.setup.is_empty() {
        return;
    }
    crate::log::info(format!(
        "preset `{}`: now hands opencode its environments: `{}`",
        preset.name, seeded.command
    ));
    preset.command = seeded.command;
    preset.env_presets = seeded.env_presets;
    preset.setup = seeded.setup;
}

/// An environment the seeded presets extend, and what a command names to
/// use it. Extensions are compiled in by feature and core never names them,
/// so `main.rs` hands these over (see [`set_seeded_environments`]) before the
/// state is loaded.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SeededEnvironment {
    pub name: &'static str,
    /// Among claude's arguments.
    pub claude_flags: &'static str,
    /// claude-isol's, in front of its `--`; empty for none.
    pub sandbox_flags: &'static str,
    /// Bash for the opencode environment's setup, adding what this
    /// environment provides to the JSON in `$config` — with jq, and only
    /// where its variables are set.
    pub opencode_setup: &'static str,
}

static SEEDED_ENVIRONMENTS: std::sync::OnceLock<Vec<SeededEnvironment>> =
    std::sync::OnceLock::new();

/// The environments of the extensions compiled in, for seeding presets and
/// bringing up the ones seeded before. Set once, before the state is loaded.
pub fn set_seeded_environments(environments: Vec<SeededEnvironment>) {
    let _ = SEEDED_ENVIRONMENTS.set(environments);
}

fn seeded_environments() -> &'static [SeededEnvironment] {
    SEEDED_ENVIRONMENTS.get().map_or(&[], Vec::as_slice)
}

/// The seeded list, with whether the sandbox wrapper is installed, whether
/// opencode is and if so whether jq is, and the environments to extend passed in rather than looked up.
///
/// Split out so the sandbox presets can be tested on a machine that doesn't
/// have `claude-isol`: asking `program_available` inside meant every
/// assertion about them quietly became `0 == 0` on a machine without it, and
/// a test that cannot fail is not covering anything.
fn seeded_presets(
    isolation_available: bool,
    opencode: Option<bool>,
    environments: &[SeededEnvironment],
) -> Vec<PresetRecord> {
    // The isolated presets mount the main repository at its own path (see
    // `MOUNT_GIT_ROOT`) and end in `--`: everything harmonium appends (the
    // task, --continue, the planner's flags) is meant for claude, not for
    // claude-isol, which rejects options it doesn't know.
    //
    // Each names what the environments it extends provide, in its own
    // command where it can be seen and edited: nothing is added to a command
    // behind the user's back. Unticking an environment leaves its arrays
    // unset, which bash expands to no arguments at all.
    let mut presets = vec![PresetRecord {
        name: "claude-code".into(),
        command: words(DEFAULT_AGENT_COMMAND, &claude_flags(environments)),
        resume_command: None,
        env: Env::default(),
        parent: None,
        template: false,
        never_default: false,
        env_presets: environment_names(environments),
        cli: AgentCli::default(),
        setup: Default::default(),
    }];
    if isolation_available {
        // The wrapper, the mounts and the environments, which both sandboxes
        // want and neither should have to repeat. It stops short of the `--`
        // so that each child can put its own flags in front of the separator,
        // where claude-isol still reads them — which also means the base is
        // not meant to be spawned by itself.
        presets.push(PresetRecord {
            name: ISOLATION_BASE_PRESET.into(),
            command: words(&isolation_base_command(), &sandbox_flags(environments)),
            resume_command: None,
            env: Env::default(),
            parent: None,
            template: true,
            never_default: false,
            env_presets: environment_names(environments),
            cli: AgentCli::default(),
            setup: Default::default(),
        });
        // What is left of each sandbox once the shared part is inherited:
        // its flag, the separator and claude's flags.
        for (name, flag) in SEEDED_SANDBOXES {
            presets.push(PresetRecord {
                name: (*name).into(),
                command: words(&sandbox_child_command(flag), &claude_flags(environments)),
                resume_command: None,
                env: Env::default(),
                parent: Some(ISOLATION_BASE_PRESET.into()),
                template: false,
                never_default: false,
                env_presets: Vec::new(),
                cli: AgentCli::default(),
                setup: Default::default(),
            });
        }
    }
    if let Some(jq) = opencode {
        presets.push(opencode_preset(environments, jq));
    }
    presets
}

/// The two sandboxes built on [`ISOLATION_BASE_PRESET`], and the flag that
/// tells them apart.
const SEEDED_SANDBOXES: &[(&str, &str)] = &[
    ("claude-code isolated bubblewrap", "--local"),
    ("claude-code isolated container", ""),
];

/// The base sandbox's command as it was seeded before it named any
/// environment.
fn isolation_base_command() -> String {
    format!("{ISOLATION_WRAPPER} {MOUNT_GIT_ROOT}")
}

/// A sandbox child's command as it was seeded before it named any
/// environment: the base's, `flag` and the separator.
fn sandbox_child_command(flag: &str) -> String {
    words(&format!("${PARENT_COMMAND_VAR}"), flag) + " --"
}

/// `head` and `tail` as one command line, `tail` left out when empty.
fn words(head: &str, tail: &str) -> String {
    if tail.is_empty() {
        head.to_string()
    } else {
        format!("{head} {tail}")
    }
}

fn environment_names(environments: &[SeededEnvironment]) -> Vec<String> {
    environments
        .iter()
        .map(|environment| environment.name.to_string())
        .collect()
}

fn claude_flags(environments: &[SeededEnvironment]) -> String {
    let flags = environments
        .iter()
        .map(|environment| environment.claude_flags);
    flags
        .filter(|flags| !flags.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn sandbox_flags(environments: &[SeededEnvironment]) -> String {
    let flags = environments
        .iter()
        .map(|environment| environment.sandbox_flags);
    flags
        .filter(|flags| !flags.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Bring the presets seeded before they named the environments up to the
/// ones seeded now: the flags in their commands and the environments ticked.
/// Only a preset whose name and command are still exactly as they were
/// seeded is touched — a command the user has edited is theirs, and is left
/// as it is.
///
/// A sandbox built on the base is brought up only along with it: claude's
/// flags behind the `--` without the base's mounts in front of it would name
/// files the sandbox cannot see.
fn migrate_seeded_environments(presets: &mut [PresetRecord], environments: &[SeededEnvironment]) {
    if environments.is_empty() {
        return;
    }
    let (claude, sandbox) = (claude_flags(environments), sandbox_flags(environments));
    let same = |a: &str, b: &str| a.split_whitespace().eq(b.split_whitespace());
    let upgrade = |preset: &mut PresetRecord, command: String, extend: bool| {
        crate::log::info(format!(
            "preset `{}`: now names its environments: `{command}`",
            preset.name
        ));
        preset.command = command;
        if extend {
            for name in environment_names(environments) {
                if !preset.env_presets.contains(&name) {
                    preset.env_presets.push(name);
                }
            }
        }
    };
    for preset in presets.iter_mut() {
        let alone = preset.parent.is_none();
        if alone && preset.name == "claude-code" && same(&preset.command, DEFAULT_AGENT_COMMAND) {
            upgrade(preset, words(DEFAULT_AGENT_COMMAND, &claude), true);
        } else if alone
            && preset.name == ISOLATION_BASE_PRESET
            && same(&preset.command, &isolation_base_command())
        {
            upgrade(preset, words(&isolation_base_command(), &sandbox), true);
        } else if let Some((_, flag)) = SEEDED_SANDBOXES
            .iter()
            .find(|(name, _)| *name == preset.name)
        {
            // Saved before the base existed: the whole sandbox in one line.
            let wrapper = words(&words(ISOLATION_WRAPPER, flag), MOUNT_GIT_ROOT);
            if alone && same(&preset.command, &format!("{wrapper} --")) {
                let command = words(&format!("{} --", words(&wrapper, &sandbox)), &claude);
                upgrade(preset, command, true);
            }
        }
    }
    let base_mounts = presets.iter().any(|preset| {
        preset.name == ISOLATION_BASE_PRESET
            && environments
                .iter()
                .all(|environment| preset.command.contains(environment.sandbox_flags))
    });
    if !base_mounts {
        return;
    }
    for preset in presets.iter_mut() {
        let Some((_, flag)) = SEEDED_SANDBOXES
            .iter()
            .find(|(name, _)| *name == preset.name)
        else {
            continue;
        };
        let seeded = sandbox_child_command(flag);
        if preset.parent.as_deref() == Some(ISOLATION_BASE_PRESET) && same(&preset.command, &seeded)
        {
            upgrade(preset, words(&seeded, &claude), false);
        }
    }
}

/// The shipped preset the two sandboxes are built on.
const ISOLATION_BASE_PRESET: &str = "claude-code isolated base";

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct SettingsRecord {
    pub font_size: f32,
    pub sidebar_width: f32,
    pub sidebar_collapsed: bool,
    pub presets: Vec<PresetRecord>,
    /// Legacy: the preset last used to spawn an agent in any project, from
    /// before each project remembered its own
    /// ([`ProjectRecord::last_spawned_preset`]). Read, handed on load to
    /// every project without one, and never written back.
    #[serde(rename = "last_spawned_preset", skip_serializing)]
    pub legacy_last_spawned_preset: Option<String>,
    /// Legacy: the same as an index into `presets`, as files before
    /// `last_spawned_preset` hold it. Read like it, and never written back.
    #[serde(rename = "last_preset", skip_serializing)]
    pub legacy_last_preset: Option<usize>,
    /// Name of the preset the spawn dialog always opens on, ahead of the
    /// project's last one used. `None` — or a name no spawnable preset has —
    /// opens on the last one used.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_preset: Option<String>,
    pub theme: crate::theme::ThemeMode,
    /// Name of the agent preset the planner runs through, so planning happens
    /// with the same binary, wrapper and environment as the work itself.
    /// `None` — or a name no preset has — means plain `claude`.
    pub planner_preset: Option<String>,
    /// Full planner command line; when set it replaces both the preset and
    /// the default, and the model is unused.
    pub planner_command: String,
    /// Model for the planner, given with the preset's model flag to whichever
    /// command the preset (or the default) provides — unless the preset has
    /// a planner model of its own, see [`AgentCli::planner_model`].
    pub planner_model: String,
    pub terminal_font: String,
    pub ui_font: String,
    /// Whether the log panel is showing under the terminal.
    pub log_panel_open: bool,
    /// Named environment bundles an agent can be given several of. Absent
    /// from state files written before they existed.
    pub env_presets: Vec<EnvPresetRecord>,
    /// What the user added to environments extensions provide, by name. One
    /// not in here has the extension's default additions.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub env_additions: std::collections::BTreeMap<String, Env>,
    /// Every environment, the user's and those extensions provide, by name
    /// in the order the user put them: how they are listed everywhere and
    /// the order they are applied in. One not in here comes after those
    /// that are, the user's before the provided.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub environment_order: Vec<String>,
    /// Environments the planner runs with, beside the user's own that its
    /// preset extends. Unlike those, these may be ones extensions provide.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub planner_env_presets: Vec<String>,
    /// Move a project to the top of the sidebar whenever one of its agents
    /// finishes a turn, so the projects with something new to read gather
    /// at the top.
    pub raise_project_on_turn_finish: bool,
}

pub const DEFAULT_SIDEBAR_WIDTH: f32 = 280.;

impl Default for SettingsRecord {
    fn default() -> Self {
        Self {
            font_size: crate::theme::DEFAULT_FONT_SIZE,
            sidebar_width: DEFAULT_SIDEBAR_WIDTH,
            sidebar_collapsed: false,
            presets: default_presets(),
            legacy_last_spawned_preset: None,
            legacy_last_preset: None,
            default_preset: None,
            theme: crate::theme::ThemeMode::default(),
            planner_preset: None,
            planner_command: String::new(),
            planner_model: crate::planner::DEFAULT_MODEL.to_string(),
            terminal_font: crate::theme::DEFAULT_TERMINAL_FONT.to_string(),
            ui_font: crate::theme::DEFAULT_UI_FONT.to_string(),
            log_panel_open: false,
            env_presets: Vec::new(),
            env_additions: Default::default(),
            environment_order: Vec::new(),
            planner_env_presets: Vec::new(),
            raise_project_on_turn_finish: false,
        }
    }
}

#[derive(Serialize, Deserialize, Default, Clone, Debug)]
pub struct AppState {
    pub projects: Vec<ProjectRecord>,
    #[serde(default)]
    pub settings: SettingsRecord,
}

impl AppState {
    /// Every reference to the environment `old` made to `new`: what agents,
    /// presets and the planner tick, what environments extend, and what the
    /// user added to it. Whether anything changed.
    pub fn rename_environment(&mut self, old: &str, new: &str) -> bool {
        let mut changed = false;
        let mut rename = |names: &mut Vec<String>| {
            for name in names.iter_mut().filter(|name| *name == old) {
                *name = new.to_string();
                changed = true;
            }
        };
        for agent in self.agents_mut() {
            rename(&mut agent.env_presets);
        }
        let settings = &mut self.settings;
        for preset in &mut settings.presets {
            rename(&mut preset.env_presets);
        }
        for preset in &mut settings.env_presets {
            rename(&mut preset.extends);
            rename(&mut preset.valid_for.environments);
        }
        rename(&mut settings.planner_env_presets);
        rename(&mut settings.environment_order);
        if let Some(additions) = settings.env_additions.remove(old) {
            settings
                .env_additions
                .entry(new.to_string())
                .or_insert(additions);
            changed = true;
        }
        changed
    }

    /// Every agent following a preset renamed in settings, `(old, new)`,
    /// made to follow it under its new name. All at once rather than one
    /// rename after another, so two presets that swapped names in one visit
    /// do not end up with both sets of agents on one of them.
    pub fn rename_presets(&mut self, renames: &[(String, String)]) {
        for agent in self.agents_mut() {
            if let Some(preset) = &mut agent.preset {
                *preset = renamed(preset, renames);
            }
        }
        // One that is gone is kept: the spawn form passes over a name no
        // preset has.
        for project in &mut self.projects {
            if let Some(last) = &mut project.last_spawned_preset {
                *last = renamed(last, renames);
            }
        }
    }

    /// Every agent given an environment renamed in settings, `(old, new)`,
    /// given it under its new name — all at once, like
    /// [`Self::rename_presets`]. The settings themselves come out of the
    /// dialog already renamed; agents are the one place outside it that
    /// names environments.
    pub fn rename_agent_environments(&mut self, renames: &[(String, String)]) {
        for agent in self.agents_mut() {
            for name in &mut agent.env_presets {
                *name = renamed(name, renames);
            }
        }
    }

    /// Every agent, project by project.
    pub fn agents(&self) -> impl Iterator<Item = &AgentRecord> {
        self.projects
            .iter()
            .flat_map(|project| project.agents.iter())
    }

    pub fn agents_mut(&mut self) -> impl Iterator<Item = &mut AgentRecord> {
        self.projects
            .iter_mut()
            .flat_map(|project| project.agents.iter_mut())
    }

    /// Every use of the variable `old` made to `new`: in commands, and in
    /// environments, by name and in values. Whether anything changed.
    pub fn rename_variable(&mut self, old: &str, new: &str) -> bool {
        let mut changed = false;
        let mut command = |text: &mut String| {
            let renamed = rename_var_refs(text, old, new);
            if renamed != *text {
                *text = renamed;
                changed = true;
            }
        };
        for agent in self.agents_mut() {
            if let Some(text) = &mut agent.command {
                command(text);
            }
        }
        let settings = &mut self.settings;
        for preset in &mut settings.presets {
            command(&mut preset.command);
        }
        command(&mut settings.planner_command);
        let envs = self
            .projects
            .iter_mut()
            .flat_map(|p| p.agents.iter_mut())
            .map(|agent| &mut agent.env)
            .chain(settings.presets.iter_mut().map(|preset| &mut preset.env))
            .chain(
                settings
                    .env_presets
                    .iter_mut()
                    .map(|preset| &mut preset.env),
            )
            .chain(settings.env_additions.values_mut());
        for env in envs {
            changed |= env.rename_var(old, new);
        }
        changed
    }

    pub fn agent_mut(&mut self, id: &str) -> Option<&mut AgentRecord> {
        self.agents_mut().find(|agent| agent.id == id)
    }

    pub fn agent(&self, id: &str) -> Option<&AgentRecord> {
        self.agents().find(|agent| agent.id == id)
    }

    /// The project an agent belongs to. Agents don't store their project, but
    /// spawning needs its path (the main repository root), so resolve it from
    /// state on every spawn/resume/restore.
    pub fn project_for_agent(&self, id: &str) -> Option<&ProjectRecord> {
        self.projects
            .iter()
            .find(|p| p.agents.iter().any(|a| a.id == id))
    }
}

/// `name` under its new name if `renames` renames it, `(old, new)`.
fn renamed(name: &str, renames: &[(String, String)]) -> String {
    renames
        .iter()
        .find(|(old, _)| old == name)
        .map_or(name, |(_, new)| new.as_str())
        .to_string()
}

/// Root directory for harmonium's own data (state file, managed worktrees).
pub fn data_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("HARMONIUM_DATA_DIR") {
        return PathBuf::from(dir);
    }
    // A test must never end up on the directory a real harmonium is running
    // out of. There it would take the session lock, save its own idea of the
    // session over the file on the way out, or remove worktrees that live
    // agents are sitting in. Tests that want somewhere to put files still set
    // the variable; this is the floor under the ones that don't think about it
    // at all. It does nothing for the *binary* under test — a harmonium
    // launched by a GUI test is an ordinary release of it and needs
    // `HARMONIUM_DATA_DIR` set for it.
    if cfg!(test) {
        return std::env::temp_dir().join(format!("harmonium-test-data-{}", std::process::id()));
    }
    crate::platform::default_data_dir()
}

/// Directory where per-terminal scrollback history files are stored.
pub fn history_dir() -> PathBuf {
    data_dir().join("history")
}

/// File path for a terminal tab's saved scrollback history.
pub fn terminal_history_path(terminal_id: &str) -> PathBuf {
    history_dir().join(format!("{terminal_id}.txt"))
}

pub fn state_file() -> PathBuf {
    data_dir().join("state.json")
}

/// Name of the copy a save is parked in when the state file turns out to have
/// been written by something else. It sits next to the state file so both
/// halves of the conflict are in one place.
const REJECTED_FILE_NAME: &str = "state.rejected.json";

/// The file a running harmonium holds a lock on, claiming the session.
///
/// A file of its own, rather than the lock being taken on `state.json`: a save
/// replaces that file by rename, so a lock held on it would sit on an inode
/// that is no longer at that path, and the next harmonium would lock the
/// replacement and see nothing amiss.
const LOCK_FILE_NAME: &str = "state.lock";

/// The session file, together with the state harmonium last agreed with the
/// disk on. Every save checks the file against that stamp first, so an edit
/// made behind harmonium's back is refused instead of overwritten: the
/// in-memory session is authoritative only for as long as nothing else writes
/// the file.
pub struct StateFile {
    path: PathBuf,
    /// `None` if the file wasn't there when last looked at.
    stamp: Option<Stamp>,
    /// Held open, and locked, for as long as this handle lives: it is what
    /// keeps a second harmonium from opening the same session. Released by the
    /// kernel when the process ends, however it ends.
    _lock: std::fs::File,
}

/// What the state file looked like when harmonium last read or wrote it.
/// Modification time and length: a foreign write moves at least one of the
/// two, unless it lands within the same filesystem timestamp tick *and* keeps
/// the byte count exactly — which an edit from a person or another harmonium
/// won't. Never persisted; only compared with another stamp from the same run.
#[derive(PartialEq, Eq, Clone, Copy, Debug)]
struct Stamp {
    modified: Option<std::time::SystemTime>,
    len: u64,
}

impl Stamp {
    /// The file's current stamp, or `None` if it isn't there.
    fn of(path: &Path) -> Result<Option<Self>> {
        match std::fs::metadata(path) {
            Ok(meta) => Ok(Some(Self {
                // Absent on filesystems that don't keep one, in which case the
                // length carries the comparison on its own.
                modified: meta.modified().ok(),
                len: meta.len(),
            })),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error).with_context(|| format!("checking {}", path.display())),
        }
    }
}

/// Why the session couldn't be opened.
#[derive(Debug)]
pub enum LoadError {
    /// Another harmonium has it. Two of them would each save their own idea of
    /// the session over the other's, so the second one doesn't start.
    Locked { path: PathBuf },
    /// Missing is fine and yields a default session; this is the file being
    /// there but unreadable, or in a format this version can't parse.
    Unreadable(anyhow::Error),
}

impl std::fmt::Display for LoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Locked { path } => write!(
                f,
                "another harmonium is already running (it holds {})",
                path.display()
            ),
            Self::Unreadable(error) => write!(f, "{error:#}"),
        }
    }
}

/// Why a save didn't happen.
#[derive(Debug)]
pub enum SaveError {
    /// The file changed since harmonium last read or wrote it. Nothing was
    /// written to it; the session went to `rejected` instead, unless writing
    /// that failed too.
    Conflict {
        path: PathBuf,
        rejected: Option<PathBuf>,
    },
    Io(anyhow::Error),
}

impl std::fmt::Display for SaveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Conflict {
                path,
                rejected: Some(rejected),
            } => write!(
                f,
                "{} changed on disk — not saving over it. This session was written to {} instead; \
                 merge the two and restart harmonium.",
                path.display(),
                rejected.display()
            ),
            Self::Conflict {
                path,
                rejected: None,
            } => write!(
                f,
                "{} changed on disk — not saving over it, and the copy of this session could not \
                 be written either (see the log). Nothing is being saved.",
                path.display()
            ),
            Self::Io(error) => write!(f, "{error:#}"),
        }
    }
}

/// Read the saved session without claiming it, for callers that only look and
/// never save. They mustn't be kept out by a running harmonium — and, taking no
/// lock, they may see a session that changes under them.
pub fn read_state() -> Result<AppState> {
    Ok(read_at(&state_file())?.unwrap_or_default())
}

/// The parsed contents of `path`, or `None` if there is no file there. A
/// missing file is a fresh install; anything else — unreadable, or written by a
/// version whose format this one doesn't understand — is an error rather than a
/// silent default, because the caller would go on to save over the file and
/// take every project and preset in it with them.
fn read_at(path: &Path) -> Result<Option<AppState>> {
    let contents = match std::fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    };
    parse_state(&contents)
        .with_context(|| format!("parsing {}", path.display()))
        .map(Some)
}

impl StateFile {
    /// Claim the saved session and read it. Fails if another harmonium holds
    /// it, or if the file is there but can't be read (see `read_at`).
    pub fn load() -> Result<(Self, AppState), LoadError> {
        Self::load_from(state_file())
    }

    /// [`load`](Self::load) against an explicit path. Tests address their
    /// state files this way so each gets one of its own — the lock is per
    /// file, and tests in a module run at the same time.
    pub(crate) fn load_from(path: PathBuf) -> Result<(Self, AppState), LoadError> {
        let lock = claim(&path)?;
        // Under the lock, so the only writer that can slip between the read and
        // the stamp is one that isn't harmonium.
        let state = read_at(&path).map_err(LoadError::Unreadable)?;
        let stamp = Stamp::of(&path).map_err(LoadError::Unreadable)?;
        Ok((
            Self {
                path,
                stamp,
                _lock: lock,
            },
            state.unwrap_or_default(),
        ))
    }

    /// Replace the file's contents with `state` — unless somebody else has
    /// written it since this handle last looked, in which case neither side is
    /// lost: the file is left alone and the session is parked next to it.
    pub fn save(&mut self, state: &AppState) -> Result<(), SaveError> {
        let json = serde_json::to_string_pretty(state)
            .context("serialising the session")
            .map_err(SaveError::Io)?;
        if self.changed_on_disk().map_err(SaveError::Io)? {
            return Err(SaveError::Conflict {
                path: self.path.clone(),
                rejected: self.write_rejected(&json),
            });
        }
        crate::fsutil::write_atomic(&self.path, json.as_bytes(), None).map_err(SaveError::Io)?;
        // Stamping what was just written can only fail if the file went away
        // again underneath us. Keeping the old stamp then makes the next save
        // refuse, which is the safe way round.
        self.stamp = Stamp::of(&self.path).unwrap_or(self.stamp);
        Ok(())
    }

    /// Whether the file is something other than what this handle put there (or
    /// read from it).
    fn changed_on_disk(&self) -> Result<bool> {
        match Stamp::of(&self.path)? {
            // Gone. Whoever removed it — or moved it aside, which is exactly
            // what harmonium asks for when a state file won't parse — left
            // nothing behind to destroy, so recreating it costs nobody data.
            None => Ok(false),
            found => Ok(found != self.stamp),
        }
    }

    /// Park a save that would have clobbered somebody else's write. The
    /// previous rejected copy is overwritten rather than kept: saves keep
    /// arriving for as long as the session runs, and it is the newest one that
    /// is worth reconciling.
    fn write_rejected(&self, json: &str) -> Option<PathBuf> {
        let path = self.path.with_file_name(REJECTED_FILE_NAME);
        match crate::fsutil::write_atomic(&path, json.as_bytes(), None) {
            Ok(()) => Some(path),
            Err(error) => {
                crate::log::error(format!("could not write {}: {error:#}", path.display()));
                None
            }
        }
    }
}

/// Take the session lock that goes with the state file at `path`. The returned
/// handle holds it; dropping it, or the process ending, releases it.
fn claim(path: &Path) -> Result<std::fs::File, LoadError> {
    let lock_path = path.with_file_name(LOCK_FILE_NAME);
    let open = || -> Result<std::fs::File> {
        if let Some(parent) = lock_path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        std::fs::File::options()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .with_context(|| format!("opening {}", lock_path.display()))
    };
    let file = open().map_err(LoadError::Unreadable)?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => Err(LoadError::Locked { path: lock_path }),
        // Advisory locks aren't supported here (some network filesystems).
        // Refusing to start over that would be worse than the race it
        // prevents, so this only gets a note in the log.
        Err(std::fs::TryLockError::Error(error)) => {
            crate::log::error(format!(
                "could not lock {}: {error} — another harmonium could overwrite this session",
                lock_path.display()
            ));
            Ok(file)
        }
    }
}

fn parse_state(contents: &str) -> Result<AppState> {
    parse_state_with(contents, seeded_environments())
}

/// [`parse_state`], bringing seeded presets up to `environments`.
fn parse_state_with(contents: &str, environments: &[SeededEnvironment]) -> Result<AppState> {
    let mut state: AppState = serde_json::from_str(contents)?;
    let settings = &mut state.settings;
    let legacy_index = settings.legacy_last_preset.take();
    let legacy_last = settings.legacy_last_spawned_preset.take().or_else(|| {
        legacy_index.and_then(|index| settings.presets.get(index).map(|p| p.name.clone()))
    });
    if let Some(last) = legacy_last {
        for project in &mut state.projects {
            project
                .last_spawned_preset
                .get_or_insert_with(|| last.clone());
        }
    }
    for preset in &mut state.settings.presets {
        preset.migrate_resume_command();
        preset.migrate_git_root_mount();
    }
    migrate_seeded_environments(&mut state.settings.presets, environments);
    migrate_seeded_opencode(&mut state.settings.presets);
    migrate_opencode(&mut state.settings.presets, environments);
    // An agent with a command line of its own (no preset) holds a copy of it, so
    // presets alone would leave every agent that already exists resuming into
    // a sandbox with no git. The snapshot is there to keep *preference*
    // changes away from running agents; a missing mount isn't one.
    for agent in state.agents_mut() {
        // Only the spawn command: the resume line is derived from it.
        let Some(command) = agent.command.as_mut() else {
            continue;
        };
        if let Some(mounted) = with_git_root_mount(command) {
            crate::log::info(format!(
                "agent `{}`: added the git root mount to `{command}`",
                agent.name
            ));
            *command = mounted;
        }
    }
    // A hand-edited state file can name a group twice, leave one unnamed, or
    // point an agent at a group that isn't there. None of that should cost a
    // row, so it is straightened out on the way in rather than guarded against
    // at every use.
    for project in &mut state.projects {
        project.normalize();
    }
    Ok(state)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A project holding `agents`, each written as `name` or `name@group`,
    /// the group by name: in the agent by the id of the first group of that
    /// name, or as written if there is none.
    fn project(groups: &[&str], agents: &[&str]) -> ProjectRecord {
        let mut project = ProjectRecord::new(PathBuf::from("/repo"));
        project.groups = groups.iter().map(|name| AgentGroup::new(*name)).collect();
        let id = |group: &str| {
            let named = project.groups.iter().find(|g| g.name == group);
            named.map_or(group.to_string(), |g| g.id.clone())
        };
        project.agents = agents
            .iter()
            .map(|spec| {
                let (name, group) = match spec.split_once('@') {
                    Some((name, group)) => (name, Some(id(group))),
                    None => (*spec, None),
                };
                AgentRecord {
                    id: name.to_string(),
                    name: name.to_string(),
                    description: String::new(),
                    workdir: PathBuf::from("/repo"),
                    branch: None,
                    preset: None,
                    command: None,
                    resume_command: None,
                    env: Env::default(),
                    env_presets: Vec::new(),
                    terminals: Vec::new(),
                    tab_order: Vec::new(),
                    group,
                    cli: Default::default(),
                    setup: Default::default(),
                }
            })
            .collect();
        project
    }

    /// The agents as the sidebar would draw them: `name@group`, the group
    /// by name, ungrouped first, then each group's run.
    fn shown(project: &ProjectRecord, pending: Option<PendingAgentMove<'_>>) -> Vec<String> {
        project
            .previewed_agents(pending)
            .into_iter()
            .map(|AgentRow { index, group }| {
                let name = &project.agents[index].name;
                match group.and_then(|id| project.group_index(&id)) {
                    Some(group) => format!("{name}@{}", project.groups[group].name),
                    None => name.clone(),
                }
            })
            .collect()
    }

    /// The id of the group named `name`.
    fn group_id<'a>(project: &'a ProjectRecord, name: &str) -> &'a str {
        let group = project.groups.iter().find(|group| group.name == name);
        &group.expect("a group of that name").id
    }

    #[test]
    fn agents_are_stored_in_the_order_they_are_shown() {
        // Interleaved on the way in; the ungrouped run and each group's
        // members come out contiguous and in `groups` order.
        let mut project = project(
            &["review", "later"],
            &["a@review", "b", "c@later", "d@review"],
        );
        project.normalize_agent_order();
        let order: Vec<&str> = project.agents.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(order, ["b", "a", "d", "c"]);
        // Stable: `a` was before `d` in the input and stays before it.
        assert_eq!(
            shown(&project, None),
            ["b", "a@review", "d@review", "c@later"]
        );
    }

    #[test]
    fn tabs_never_dragged_keep_their_default_place() {
        let ids = |list: &[&str]| list.iter().map(|id| id.to_string()).collect::<Vec<_>>();
        let present = ids(&["t1", "t2", "ext:review"]);
        assert_eq!(arrange_tabs(&[], &present), present);
        assert_eq!(
            arrange_tabs(&ids(&["ext:review", "gone", "t1"]), &present),
            ids(&["ext:review", "t1", "t2"]),
        );
        assert_eq!(
            arrange_tabs(&ids(&["t2", "t1"]), &ids(&["t1", "t2", "ext:review"])),
            ids(&["t2", "ext:review", "t1"]),
            "after t2, the tab it follows by default",
        );
    }

    #[test]
    fn a_pending_drag_shows_its_new_position_and_group() {
        let project = project(&["review"], &["a", "b", "c@review"]);
        // Dropping `a` onto `c` puts it where `c` is, in `c`'s group.
        let moved = shown(
            &project,
            Some(PendingAgentMove {
                from: &"a".to_string(),
                to: Some(&"c".to_string()),
                group: Some(group_id(&project, "review")),
            }),
        );
        assert_eq!(moved, ["b", "a@review", "c@review"]);

        // Dropping on the header lands at the top of the group instead.
        let onto_header = shown(
            &project,
            Some(PendingAgentMove {
                from: &"b".to_string(),
                to: None,
                group: Some(group_id(&project, "review")),
            }),
        );
        assert_eq!(onto_header, ["a", "b@review", "c@review"]);
    }

    #[test]
    fn dropping_on_an_empty_groups_header_still_lands_in_it() {
        let project = project(&["review"], &["a", "b"]);
        let moved = shown(
            &project,
            Some(PendingAgentMove {
                from: &"a".to_string(),
                to: None,
                group: Some(group_id(&project, "review")),
            }),
        );
        assert_eq!(moved, ["b", "a@review"]);
    }

    #[test]
    fn dissolving_a_group_keeps_its_agents() {
        let mut project = project(&["review", "later"], &["a", "b@review", "c@later"]);
        project.remove_group(0);
        assert_eq!(project.groups.len(), 1);
        // `b` is still here, back in the ungrouped run at the top.
        assert_eq!(shown(&project, None), ["a", "b", "c@later"]);
    }

    #[test]
    fn renaming_a_group_carries_its_agents() {
        let mut project = project(&["review"], &["a@review"]);
        project.rename_group(0, "to review");
        assert_eq!(shown(&project, None), ["a@to review"]);

        // A name another group already has would make membership ambiguous,
        // so it is made unique rather than allowed to collide.
        project.groups.push(AgentGroup::new("later"));
        project.rename_group(1, "to review");
        assert_eq!(project.groups[1].name, "to review 2");
    }

    /// A file from before groups had ids names an agent's group: the agent
    /// is moved over to the group's id as the file is read.
    #[test]
    fn membership_by_name_moves_over_to_the_id() {
        let mut project = project(&["review"], &["a"]);
        project.agents[0].group = Some("review".into());
        project.normalize();
        assert_eq!(
            project.agents[0].group.as_deref(),
            Some(group_id(&project, "review"))
        );
    }

    #[test]
    fn a_state_file_never_costs_a_row() {
        let mut project = project(&["review", "review", ""], &["a@nonexistent", "b@review"]);
        project.normalize();
        // The duplicate and the unnamed group are dropped…
        assert_eq!(project.groups.len(), 1);
        // …and an agent pointing at a group that isn't there is ungrouped
        // rather than lost.
        assert_eq!(shown(&project, None), ["a", "b@review"]);
    }

    #[test]
    fn program_availability_matches_what_exec_would_find() {
        assert!(program_available("sh"));
        assert!(program_available("/bin/sh"));
        assert!(!program_available("harmonium-no-such-program"));
        assert!(!program_available("/bin/harmonium-no-such-program"));
        assert!(!program_available(""));
        // A directory is not something exec can run.
        assert!(!program_available("/bin"));
        // `~` is never expanded for a directly exec'd command.
        assert!(!program_available("~/bin/sh"));
    }

    fn preset(command: &str, resume: Option<&str>) -> PresetRecord {
        PresetRecord {
            name: "p".into(),
            command: command.into(),
            resume_command: resume.map(str::to_string),
            env: Env::default(),
            parent: None,
            template: false,
            never_default: false,
            env_presets: Vec::new(),
            cli: Default::default(),
            setup: Default::default(),
        }
    }

    #[test]
    fn the_planner_command_is_appended_to_the_one_command() {
        let plain = preset("claude", None).resolved(&[]);
        assert_eq!(plain.planner_command("haiku"), "claude -p --model haiku");

        // A wrapper carries its separator in the command, so everything
        // appended lands on the agent rather than on the wrapper.
        let wrapped = preset("claude-isol -v /r:/r --", None).resolved(&[]);
        assert_eq!(
            wrapped.planner_command("haiku"),
            "claude-isol -v /r:/r -- -p --model haiku"
        );
    }

    fn opencode_cli() -> AgentCli {
        opencode_preset(&[], true).cli
    }

    /// What claude's spelling has always been, for a preset that sets none
    /// of the four: the task positional, `--continue`, `-p --model`.
    #[test]
    fn an_unset_cli_is_spelled_as_claude_spells_it() {
        let plain = preset("claude", None);
        let launch = record(Some("p"), None, "")
            .launch(std::slice::from_ref(&plain))
            .unwrap();
        assert_eq!(
            launch.with_task(),
            "claude",
            "the task follows as its own argument"
        );
        assert_eq!(launch.resume, format!("claude {RESUME_FLAG}"));
        assert_eq!(
            plain.resolved(&[]).planner_command("haiku"),
            "claude -p --model haiku"
        );
    }

    #[test]
    fn opencode_takes_its_task_resume_and_plan_its_own_way() {
        let opencode = opencode_preset(&[], true);
        let presets = std::slice::from_ref(&opencode);
        let launch = record(Some("opencode"), None, "").launch(presets).unwrap();
        // A positional argument would be a directory to open.
        assert_eq!(launch.with_task(), "opencode --prompt");
        assert_eq!(launch.start, "opencode", "a fresh restart is given no task");
        assert_eq!(launch.resume, "opencode --continue");
        assert_eq!(
            opencode
                .resolved(presets)
                .planner_command("anthropic/claude-haiku-4-5"),
            "opencode run --model anthropic/claude-haiku-4-5"
        );
    }

    /// The planner's model, or the flag for it, left empty passes none — the
    /// CLI's own default — rather than a bare flag that would take the prompt
    /// as its model.
    #[test]
    fn an_empty_model_or_model_flag_passes_no_model() {
        let modelless = PresetRecord {
            cli: AgentCli {
                planner_model: None,
                ..opencode_cli()
            },
            ..opencode_preset(&[], true)
        };
        assert_eq!(modelless.resolved(&[]).planner_command(""), "opencode run");
        let flagless = PresetRecord {
            cli: AgentCli {
                model_flag: Some(String::new()),
                ..opencode_cli()
            },
            ..opencode_preset(&[], true)
        };
        assert_eq!(
            flagless.resolved(&[]).planner_command("x/y"),
            "opencode run"
        );
    }

    /// Each flag comes from the nearest preset in the chain that sets it,
    /// and claude's spelling only where none does — so wrapping opencode in
    /// a preset of one's own does not quietly turn it back into claude.
    #[test]
    fn a_preset_inherits_each_flag_it_leaves_unset() {
        let child = |name: &str, cli: AgentCli| PresetRecord {
            name: name.into(),
            command: format!("${PARENT_COMMAND_VAR} --auto"),
            parent: Some("opencode".into()),
            cli,
            ..PresetRecord::default()
        };
        let presets = [
            opencode_preset(&[], true),
            child("plain child", AgentCli::default()),
            child(
                "own resume",
                AgentCli {
                    resume_flag: Some("--session $HARMONIUM_TASK_AGENT_ID".into()),
                    ..AgentCli::default()
                },
            ),
        ];
        let inherited = presets[1].resolved(&presets);
        assert_eq!(inherited.cli, opencode_cli());
        assert_eq!(
            inherited.planner_command("m/x"),
            format!("opencode --auto run --model {OPENCODE_PLANNER_MODEL}")
        );

        let overridden = presets[2].resolved(&presets).cli;
        assert_eq!(
            overridden.resume_flag(),
            "--session $HARMONIUM_TASK_AGENT_ID"
        );
        assert_eq!(
            overridden.prompt_flag(),
            "--prompt",
            "the rest is still opencode's"
        );

        // A root that sets nothing is claude, whatever its command says.
        assert_eq!(preset("opencode", None).resolved(&[]).cli.prompt_flag(), "");
    }

    /// A state file from before the flags existed has none of them: it loads,
    /// runs exactly as it did, and is written back without them.
    #[test]
    fn a_state_saved_before_the_cli_flags_loads_unchanged() {
        let json = r#"{
            "projects": [{"path": "/repo", "name": "repo", "agents": [
                {"id": "a", "name": "one", "description": "", "workdir": "/w",
                 "preset": "plain"},
                {"id": "b", "name": "two", "description": "", "workdir": "/w2",
                 "command": "claude --x"}
            ]}],
            "settings": {"presets": [
                {"name": "plain", "command": "claude"},
                {"name": "child", "command": "$HARMONIUM_PARENT_PRESET_CMD --y", "parent": "plain"}
            ]}
        }"#;
        let state = parse_state_with(json, &[]).unwrap();
        let presets = &state.settings.presets;
        assert!(presets
            .iter()
            .all(|preset| preset.cli == AgentCli::default()));
        let agents = &state.projects[0].agents;
        assert!(agents.iter().all(|agent| agent.cli == AgentCli::default()));

        let launch = agents[0].launch(presets).unwrap();
        assert_eq!(
            (launch.with_task().as_str(), launch.resume.as_str()),
            ("claude", "claude --continue")
        );
        assert_eq!(agents[1].resume_command(), "claude --x --continue");
        assert_eq!(
            presets[1].resolved(presets).planner_command("haiku"),
            "claude --y -p --model haiku"
        );

        let written = serde_json::to_string(&state).unwrap();
        for key in ["prompt_flag", "resume_flag", "oneshot_flags", "model_flag"] {
            assert!(
                !written.contains(key),
                "`{key}` written for a preset that sets none: {written}"
            );
        }
    }

    /// What is set is written and read back, on a preset and on an agent
    /// customized away from one — whose own command still needs it.
    #[test]
    fn set_flags_survive_a_save() {
        let opencode = opencode_preset(&[], true);
        let stored = serde_json::to_string(&opencode).unwrap();
        assert!(stored.contains(r#""prompt_flag":"--prompt""#), "{stored}");
        assert_eq!(
            serde_json::from_str::<PresetRecord>(&stored).unwrap(),
            opencode
        );

        let mut agent = record(None, None, "");
        agent.set_runs(Runs::Own {
            command: "opencode".into(),
            env: Env::default(),
            cli: opencode_cli(),
            setup: Default::default(),
        });
        let agent: AgentRecord =
            serde_json::from_str(&serde_json::to_string(&agent).unwrap()).unwrap();
        assert_eq!(agent.cli, opencode_cli());
        let launch = agent.launch(&[]).unwrap();
        assert_eq!(launch.with_task(), "opencode --prompt");
        assert_eq!(launch.resume, "opencode --continue");

        // Following a preset again, it holds none of its own.
        let mut linked = agent;
        linked.set_runs(Runs::Preset("p".into()));
        assert_eq!(linked.cli, AgentCli::default());
    }

    /// The settings' model is claude's name for it, which opencode refuses:
    /// a preset's own planner model is what the planner runs it with, and
    /// one that has none still gets the settings'.
    #[test]
    fn a_preset_plans_with_its_own_model_over_the_settings() {
        assert_eq!(
            opencode_preset(&[], true)
                .resolved(&[])
                .planner_command("haiku"),
            format!("opencode run --model {OPENCODE_PLANNER_MODEL}")
        );
        let child = PresetRecord {
            name: "child".into(),
            command: format!("${PARENT_COMMAND_VAR}"),
            parent: Some("opencode".into()),
            ..PresetRecord::default()
        };
        let presets = [opencode_preset(&[], true), child];
        assert!(
            presets[1]
                .resolved(&presets)
                .planner_command("haiku")
                .ends_with(OPENCODE_PLANNER_MODEL),
            "inherited along with the flags"
        );
        assert_eq!(
            preset("claude", None)
                .resolved(&[])
                .planner_command("sonnet"),
            "claude -p --model sonnet"
        );
    }

    /// An opencode preset saved before presets had a planner model is given
    /// opencode's, so planning through it stops failing; one the user has
    /// changed is theirs and keeps what it has.
    #[test]
    fn a_saved_opencode_preset_gets_its_planner_model() {
        let json = r#"{
            "projects": [],
            "settings": {"presets": [
                {"name": "opencode", "command": "opencode", "prompt_flag": "--prompt",
                 "resume_flag": "--continue", "oneshot_flags": "run", "model_flag": "--model"},
                {"name": "mine", "command": "opencode", "prompt_flag": "--prompt",
                 "resume_flag": "--continue", "oneshot_flags": "run --print-logs",
                 "model_flag": "--model"}
            ]}
        }"#;
        let presets = parse_state_with(json, &[]).unwrap().settings.presets;
        assert_eq!(presets[0].cli, opencode_cli());
        assert_eq!(presets[1].cli.planner_model, None);
    }

    #[test]
    fn opencode_is_seeded_only_where_it_is_installed() {
        let named =
            |presets: Vec<PresetRecord>| presets.iter().any(|preset| preset.name == "opencode");
        assert!(named(seeded_presets(false, Some(true), ENVIRONMENTS)));
        assert!(!named(seeded_presets(true, None, ENVIRONMENTS)));
        let opencode = seeded_presets(false, Some(true), &[]).pop().unwrap();
        assert!(opencode.env_presets.is_empty());
        assert_eq!(opencode.command, "opencode");
    }

    /// opencode is given the environments through its preset's setup, which
    /// exports them as config: added to what the user exported, and only
    /// what is ticked — after the environments' own setups have run.
    #[test]
    fn opencode_is_given_the_environments_as_its_config() {
        let opencode = seeded_presets(false, Some(true), ENVIRONMENTS)
            .pop()
            .unwrap();
        assert_eq!(opencode.env_presets, ["harmonium", "agent state"]);
        assert_eq!(opencode.command, "opencode --standalone");
        assert!(!opencode.setup.is_empty());

        // The setup, run as a start runs it: folded, handed an environment's
        // setup, with `vars` as the agent's.
        let folded = opencode.resolved(std::slice::from_ref(&opencode)).setup;
        let preset = PresetSetup::new("preset `opencode`".into(), &folded).unwrap();
        let environment = Setup {
            environment: "mine".into(),
            script: "export FROM_ENVIRONMENT=ran".into(),
        };
        let script = preset.script(std::slice::from_ref(&environment));
        let exported = |vars: &[(&str, &str)]| {
            let vars: Vec<(String, String)> = vars
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect();
            let exports: std::collections::HashMap<String, String> =
                crate::launch::run_setup(&preset.from, &script, &vars, &std::env::temp_dir())
                    .unwrap()
                    .into_iter()
                    .collect();
            assert_eq!(exports.len(), 2, "{exports:?}");
            assert_eq!(
                exports["FROM_ENVIRONMENT"], "ran",
                "the environments' setups ran"
            );
            serde_json::from_str::<serde_json::Value>(&exports["OPENCODE_CONFIG_CONTENT"]).unwrap()
        };
        let ticked = [
            ("HARMONIUM_MCP_SERVER", "/control/harmonium-mcp"),
            ("HARMONIUM_AGENT_STATE_OPENCODE_PLUGIN", "/state/opencode"),
        ];
        let user = r#"{"plugin":["mine"],"mcp":{"theirs":{"type":"remote"}},"model":"a/b"}"#;
        let mut with_user = ticked.to_vec();
        with_user.push(("OPENCODE_CONFIG_CONTENT", user));
        assert_eq!(
            exported(&with_user),
            serde_json::json!({
                "plugin": ["mine", "/state/opencode"],
                "mcp": {
                    "theirs": {"type": "remote"},
                    "harmonium": {"type": "local", "command": ["/control/harmonium-mcp"]},
                },
                "model": "a/b",
            }),
            "the user's config is kept, ours added"
        );
        let mut alone = ticked.to_vec();
        alone.push(("OPENCODE_CONFIG_CONTENT", ""));
        assert_eq!(
            exported(&alone),
            serde_json::json!({
                "mcp": {"harmonium": {"type": "local", "command": ["/control/harmonium-mcp"]}},
                "plugin": ["/state/opencode"],
            })
        );
        assert_eq!(
            exported(&[("OPENCODE_CONFIG_CONTENT", "")]),
            serde_json::json!({}),
            "unticked, nothing is added"
        );

        // Without jq, opencode as it is, extending nothing.
        let plain = seeded_presets(false, Some(false), ENVIRONMENTS)
            .pop()
            .unwrap();
        assert_eq!(plain.command, "opencode");
        assert!(plain.env_presets.is_empty());
        assert!(plain.setup.is_empty());

        let launch = record(Some("opencode"), None, "")
            .launch(std::slice::from_ref(&opencode))
            .unwrap();
        assert_eq!(launch.with_task(), "opencode --standalone --prompt");
        assert_eq!(launch.resume, "opencode --standalone --continue");
    }

    #[test]
    fn a_tab_saved_before_cwds_existed_still_loads() {
        let tab: TerminalTabRecord =
            serde_json::from_str(r#"{"id":"t1","name":"shell"}"#).expect("an older tab record");
        assert_eq!(tab.cwd, None, "a missing cwd is not an error, just unknown");

        // And an unknown cwd leaves the file as it was: no null to explain to
        // the next reader, and a state.json that is byte-identical until a
        // shell actually moves.
        assert_eq!(
            serde_json::to_string(&tab).expect("serialises"),
            r#"{"id":"t1","name":"shell"}"#
        );
    }

    #[test]
    fn legacy_resume_commands_migrate_into_the_command() {
        // Plain duplication: nothing to keep.
        let mut p = preset("claude", Some("claude --continue"));
        p.migrate_resume_command();
        assert_eq!(p.command, "claude");
        assert_eq!(p.resume_command, None);

        // The separator between the two is what the wrapper needs, and moves
        // into the command so spawning passes the task through it too.
        let mut p = preset(
            "claude-isol -v /r:/r",
            Some("claude-isol -v /r:/r -- --continue"),
        );
        p.migrate_resume_command();
        assert_eq!(p.command, "claude-isol -v /r:/r --");
        assert_eq!(p.resume_command, None);

        // Not expressible: the command is left alone (and a note is logged).
        let mut p = preset("claude", Some("claude --resume deadbeef"));
        p.migrate_resume_command();
        assert_eq!(p.command, "claude");
    }

    #[test]
    fn sandboxed_commands_gain_the_git_root_mount() {
        // Before the separator, so the wrapper gets it and not the agent.
        assert_eq!(
            with_git_root_mount("claude-isol --local --").unwrap(),
            format!("claude-isol --local {MOUNT_GIT_ROOT} --")
        );
        // A stored resume command has words on both sides of the separator.
        assert_eq!(
            with_git_root_mount("claude-isol --local -- --continue").unwrap(),
            format!("claude-isol --local {MOUNT_GIT_ROOT} -- --continue")
        );
        // Pre-separator command lines: nothing to insert in front of.
        assert_eq!(
            with_git_root_mount("claude-isol").unwrap(),
            format!("claude-isol {MOUNT_GIT_ROOT}")
        );
        // Invoked by path.
        assert!(with_git_root_mount("/opt/bin/claude-isol --")
            .unwrap()
            .contains(MOUNT_GIT_ROOT));

        // Already mounting it — including under a hand-written mount that
        // spells the same variable differently.
        assert_eq!(
            with_git_root_mount("claude-isol -v $HARMONIUM_TASK_GIT_ROOT:/repo --"),
            None
        );
        assert_eq!(
            with_git_root_mount(&format!("claude-isol {MOUNT_GIT_ROOT} --")),
            None
        );
        // Not a sandboxed command: harmonium doesn't know how these spell a
        // bind mount, so it leaves them alone.
        assert_eq!(with_git_root_mount("claude"), None);
        assert_eq!(with_git_root_mount("docker run claude-isol"), None);
        assert_eq!(with_git_root_mount(""), None);
    }

    fn extending(name: &str, command: &str, env: &str, parent: Option<&str>) -> PresetRecord {
        PresetRecord {
            name: name.to_string(),
            command: command.to_string(),
            resume_command: None,
            env: test_env(env),
            parent: parent.map(str::to_string),
            template: false,
            never_default: false,
            env_presets: Vec::new(),
            cli: Default::default(),
            setup: Default::default(),
        }
    }

    /// The shape the shipped sandbox presets use: one base holding the
    /// wrapper and the mount, each child adding only what is its own. The
    /// parent's words have to arrive as words — spliced as text, before the
    /// command is split — or the whole parent command would reach the program
    /// as a single argument with spaces in it.
    #[test]
    fn a_child_preset_is_its_parents_command_plus_its_own_flags() {
        let presets = vec![
            extending(
                "base",
                "claude-isol -v $HARMONIUM_TASK_GIT_ROOT:/repo",
                "",
                None,
            ),
            extending(
                "bubblewrap",
                &format!("${PARENT_COMMAND_VAR} --local --"),
                "",
                Some("base"),
            ),
        ];
        let resolved = presets[1].resolved(&presets);
        assert_eq!(
            resolved.command,
            "claude-isol -v $HARMONIUM_TASK_GIT_ROOT:/repo --local --"
        );
        // The task variable is still unexpanded: that happens per spawn, so
        // state.json keeps a command that means the same thing next time.
        assert!(resolved.command.contains("$HARMONIUM_TASK_GIT_ROOT"));
        // Flattened, so nothing downstream has to resolve it a second time.
    }

    /// The environments a preset extends are inherited too: a child's are
    /// added to its parent's, each once.
    #[test]
    fn a_child_preset_adds_its_environments_to_its_parents() {
        let presets = vec![
            PresetRecord {
                env_presets: vec!["cluster".into(), "gpu".into()],
                ..extending("base", "run", "", None)
            },
            PresetRecord {
                env_presets: vec!["gpu".into(), "debug".into()],
                ..extending("child", &format!("${PARENT_COMMAND_VAR}"), "", Some("base"))
            },
        ];
        assert_eq!(
            presets[1].resolved(&presets).env_presets,
            ["cluster", "gpu", "debug"]
        );
    }

    /// Environment is inherited, and the child has the last word — including
    /// over a name its parent set, and while being able to build on one.
    #[test]
    fn a_child_preset_inherits_and_overrides_its_parents_environment() {
        let presets = vec![
            extending("base", "run", "HOST=localhost MODE=sandbox", None),
            extending(
                "remote",
                &format!("${PARENT_COMMAND_VAR} --"),
                "HOST=builder MODE=$MODE-remote",
                Some("base"),
            ),
        ];
        let resolved = presets[1].resolved(&presets);
        assert_eq!(
            chain_text(&resolved.env),
            "HOST=localhost MODE=sandbox HOST=builder MODE=$MODE-remote",
            "both environments, in the order they apply — the child's `$MODE` is \
             resolved against the parent's value when a start resolves the chain, \
             not folded in here"
        );
    }

    /// A grandchild reaches the whole chain, and each `$HARMONIUM_PARENT_PRESET_CMD`
    /// means the preset directly above it rather than the root.
    #[test]
    fn inheritance_runs_the_whole_chain() {
        let presets = vec![
            extending("root", "wrapper", "A=1", None),
            extending(
                "middle",
                &format!("${PARENT_COMMAND_VAR} --middle"),
                "B=2",
                Some("root"),
            ),
            extending(
                "leaf",
                &format!("${PARENT_COMMAND_VAR} --leaf"),
                "C=3",
                Some("middle"),
            ),
        ];
        let resolved = presets[2].resolved(&presets);
        assert_eq!(resolved.command, "wrapper --middle --leaf");
        assert_eq!(chain_text(&resolved.env), "A=1 B=2 C=3");
    }

    /// Inheritance is a chain, not a single link: presets keep resolving
    /// through as many levels as they are built out of. Five here because
    /// three is the depth a "parent and grandparent" mistake would still
    /// pass at.
    #[test]
    fn inheritance_goes_as_deep_as_it_is_built() {
        let mut presets = vec![extending("l0", "wrapper", "V0=0", None)];
        for level in 1..5 {
            presets.push(extending(
                &format!("l{level}"),
                &format!("${PARENT_COMMAND_VAR} --l{level}"),
                &format!("V{level}={level}"),
                Some(&format!("l{}", level - 1)),
            ));
        }
        let resolved = presets[4].resolved(&presets);
        assert_eq!(resolved.command, "wrapper --l1 --l2 --l3 --l4");
        assert_eq!(chain_text(&resolved.env), "V0=0 V1=1 V2=2 V3=3 V4=4");
        // Flattened: what comes out is something to run, not another link.
    }

    /// Referring to the parent's command is what splices it in, so a preset
    /// that doesn't refer to it replaces it — including for everything built
    /// on top, which never sees the command it dropped. The environment is
    /// not conditional that way: the whole chain's is inherited regardless.
    ///
    /// Worth pinning because the two halves of inheritance behave
    /// differently, and a grandchild is where that first becomes visible.
    #[test]
    fn a_link_that_ignores_its_parent_drops_the_command_and_keeps_the_env() {
        let presets = vec![
            extending("root", "wrapper", "A=1", None),
            extending("middle", "own-command --middle", "B=2", Some("root")),
            extending(
                "leaf",
                &format!("${PARENT_COMMAND_VAR} --leaf"),
                "C=3",
                Some("middle"),
            ),
        ];
        let resolved = presets[2].resolved(&presets);
        assert_eq!(resolved.command, "own-command --middle --leaf");
        assert_eq!(chain_text(&resolved.env), "A=1 B=2 C=3");
    }

    /// What a splice inserts is not scanned again. A root with no parent has
    /// nothing to splice, so a `$HARMONIUM_PARENT_PRESET_CMD` left in its
    /// command stays a literal — it must not be filled in later with some
    /// descendant's idea of what the parent is, which would be a command
    /// nobody wrote.
    #[test]
    fn a_splice_does_not_rescan_what_it_inserted() {
        let presets = vec![
            extending("root", &format!("wrapper ${PARENT_COMMAND_VAR}"), "", None),
            extending(
                "middle",
                &format!("${PARENT_COMMAND_VAR} --middle"),
                "",
                Some("root"),
            ),
            extending(
                "leaf",
                &format!("${PARENT_COMMAND_VAR} --leaf"),
                "",
                Some("middle"),
            ),
        ];
        assert_eq!(
            presets[2].resolved(&presets).command,
            format!("wrapper ${PARENT_COMMAND_VAR} --middle --leaf")
        );
    }

    /// A chain that loops, or names a preset that was deleted, must not hang
    /// or vanish — it stops where it breaks and keeps what it had.
    #[test]
    fn a_broken_inheritance_chain_stops_instead_of_looping() {
        let loop_presets = vec![
            extending("a", &format!("${PARENT_COMMAND_VAR} a"), "", Some("b")),
            extending("b", &format!("${PARENT_COMMAND_VAR} b"), "", Some("a")),
        ];
        // Whatever it resolves to, it resolves — the point is that it returns.
        let resolved = loop_presets[0].resolved(&loop_presets);
        assert!(
            resolved.command.ends_with(" a"),
            "got {:?}",
            resolved.command
        );

        let orphan = vec![extending("only", "run --flag", "X=1", Some("gone"))];
        let resolved = orphan[0].resolved(&orphan);
        assert_eq!(resolved.command, "run --flag");
        assert_eq!(chain_text(&resolved.env), "X=1");
    }

    /// The variable is only itself: a longer name that merely starts the
    /// same way is not it, and neither is `$$`, which is bash's own process
    /// id and reaches bash as written.
    #[test]
    fn splicing_only_replaces_the_parent_command_variable() {
        assert_eq!(
            splice_parent_command("a ${HARMONIUM_PARENT_PRESET_CMD} b", "P"),
            "a P b"
        );
        assert_eq!(
            splice_parent_command("$HARMONIUM_PARENT_PRESET_CMD_2", "P"),
            "$HARMONIUM_PARENT_PRESET_CMD_2"
        );
        assert_eq!(
            splice_parent_command("$$HARMONIUM_PARENT_PRESET_CMD", "P"),
            "$$HARMONIUM_PARENT_PRESET_CMD"
        );
        assert_eq!(
            splice_parent_command("$HARMONIUM_TASK_WORKDIR", "P"),
            "$HARMONIUM_TASK_WORKDIR"
        );
        // Used twice, and with nothing around it.
        assert_eq!(
            splice_parent_command(
                "$HARMONIUM_PARENT_PRESET_CMD $HARMONIUM_PARENT_PRESET_CMD",
                "P"
            ),
            "P P"
        );
    }

    /// A base preset is a fragment: `claude-isol` and a mount, with no `--`,
    /// so spawning it would hand the task text to the wrapper instead of to
    /// claude. It is marked a template for exactly that reason, while the
    /// presets built on it are not.
    #[test]
    fn the_shipped_isolation_base_is_a_template_and_its_children_are_not() {
        let presets = seeded_presets(true, None, ENVIRONMENTS);
        let base = presets
            .iter()
            .find(|p| p.name == ISOLATION_BASE_PRESET)
            .expect("the base is seeded when the wrapper is installed");
        assert!(base.template, "the base is only there to be extended");
        assert!(
            !base.command.contains(" --"),
            "a template holding the separator would not need to be one"
        );
        for child in presets
            .iter()
            .filter(|p| p.parent.as_deref() == Some(ISOLATION_BASE_PRESET))
        {
            assert!(!child.template, "`{}` is meant to be spawned", child.name);
        }
        assert!(!presets[0].template, "the plain preset is always spawnable");
    }

    /// Resolving is what turns a chain into something runnable, so whatever
    /// it was built from, the result is never itself a template.
    #[test]
    fn resolving_a_chain_off_a_template_produces_something_runnable() {
        let mut base = extending("base", "wrapper -v /repo", "", None);
        base.template = true;
        let child = extending(
            "child",
            &format!("${PARENT_COMMAND_VAR} --"),
            "",
            Some("base"),
        );
        let presets = vec![base, child];
        let resolved = presets[1].resolved(&presets);
        assert_eq!(resolved.command, "wrapper -v /repo --");
    }

    /// An environment is stored as the list of assignments it is, in
    /// order, because a value may refer to any before it — its own name
    /// included. An object keyed by name, which is what harmonium wrote
    /// before, still reads.
    #[test]
    fn an_environment_is_stored_as_a_list_in_order() {
        let var = |name: &str, value: &str| EnvVar::expanded(name, value);
        let env = Env::from_vars([
            var("ZED", "1"),
            var("GREETING", "hello there"),
            var("FLAGS", "--a --b=c"),
            // Nameless: not an assignment, so not kept.
            var(" ", "orphan"),
        ]);
        let stored = serde_json::to_string(&env).unwrap();
        assert_eq!(
            stored,
            r#"[{"name":"ZED","value":"1","expand":true},{"name":"GREETING","value":"hello there","expand":true},{"name":"FLAGS","value":"--a --b=c","expand":true}]"#
        );
        assert_eq!(serde_json::from_str::<Env>(&stored).unwrap(), env);

        // Written as an array but not evaluated: one argument of text.
        assert!(EnvVar::literal("F", " (\"${F[@]}\" --x) ").literal_array());
        assert!(!EnvVar::expanded("F", "(\"${F[@]}\" --x)").literal_array());
        assert!(!EnvVar::literal("F", "/a/(b").literal_array());
        // A literal value keeps saying so; an entry from before there were
        // literal values was evaluated, and still is.
        let literal = Env::from_vars([EnvVar::literal("PRICE", "$1")]);
        let stored = serde_json::to_string(&literal).unwrap();
        assert_eq!(stored, r#"[{"name":"PRICE","value":"$1","expand":false}]"#);
        assert_eq!(serde_json::from_str::<Env>(&stored).unwrap(), literal);
        let unmarked: Env = serde_json::from_str(r#"[{"name":"A","value":"$B"}]"#).unwrap();
        assert_eq!(unmarked.vars(), [var("A", "$B")]);
        // Saved when a value read as the inside of double quotes: rewritten
        // as the assignment that means the same.
        let before: Env = serde_json::from_str(
            r#"[{"name":"M","value":"-v $R:$R"},
                {"name":"Q","value":"$(echo \"x y\")"},
                {"name":"S","value":"-e 'A_*'"}]"#,
        )
        .unwrap();
        assert_eq!(
            before.vars(),
            [
                var("M", "\"-v $R:$R\""),
                var("Q", "\"$(echo \"x y\")\""),
                var("S", "\"-e 'A_*'\"")
            ]
        );
        // What harmonium wrote before: an object from name to value, and
        // before that with a `bash` or `split` flag beside it. Both read,
        // the flag ignored — whether a value splits is decided by the
        // quoting where the command names it.
        let object: Env =
            serde_json::from_str(r#"{"ZED":{"value":"1"},"GREETING":{"value":"hello there"}}"#)
                .unwrap();
        assert_eq!(
            object.vars(),
            [var("ZED", "1"), var("GREETING", "\"hello there\"")]
        );
        let older: Env = serde_json::from_str(r#"{"FLAGS":{"value":"--a","split":true}}"#).unwrap();
        assert_eq!(older.vars(), [var("FLAGS", "--a")]);

        // A name given twice is two assignments, kept in order: the second
        // is resolved with the first in scope when a start resolves them.
        let repeated: Env = serde_json::from_str(
            r#"[{"name":"PATH","value":"/a"},{"name":"PATH","value":"$PATH:/b"}]"#,
        )
        .unwrap();
        assert_eq!(
            repeated.vars(),
            [var("PATH", "/a"), var("PATH", "$PATH:/b")]
        );
        assert_eq!(serde_json::from_str::<Env>("null").unwrap(), Env::default());
    }

    /// A preset that extends nothing comes out exactly as written — the
    /// common case, and the one every saved state file is made of.
    #[test]
    fn a_preset_without_a_parent_is_left_alone() {
        let presets = vec![extending("plain", "claude", "K=v", None)];
        let resolved = presets[0].resolved(&presets);
        assert_eq!(resolved.command, "claude");
        assert_eq!(chain_text(&resolved.env), "K=v");
    }

    #[test]
    fn environments_sort_into_the_saved_order_and_unknown_ones_after() {
        let mut names = vec!["a", "b", "c", "d"];
        let order = ["c".to_string(), "gone".to_string(), "a".to_string()];
        sort_by_environment_order(&mut names, &order, |name| name);
        assert_eq!(names, ["c", "a", "b", "d"]);
    }

    fn env_preset(name: &str, env: &str, extends: &[&str]) -> EnvPresetRecord {
        EnvPresetRecord {
            name: name.to_string(),
            env: test_env(env),
            extends: extends.iter().map(|name| name.to_string()).collect(),
            agents_only: false,
            valid_for: Default::default(),
            setup: String::new(),
        }
    }

    /// Setup scripts run in the order their variables are resolved, and an
    /// environment reached twice runs once — the same rule as the values,
    /// because they come off the same walk. Anything else and a script
    /// would run before the ancestor whose directory it writes into, or
    /// twice for a diamond.
    #[test]
    fn setups_run_in_merge_order_and_once_each() {
        let with_setup = |name: &str, extends: &[&str], setup: &str| EnvPresetRecord {
            setup: setup.to_string(),
            ..env_preset(name, "", extends)
        };
        let presets = vec![
            with_setup("base", &[], "mkdir -p base"),
            with_setup("left", &["base"], "mkdir -p left"),
            // Nothing to run: it should not appear at all.
            with_setup("right", &["base"], "   "),
            with_setup("both", &["left", "right"], "mkdir -p both"),
        ];
        let names = vec!["both".to_string()];
        assert_eq!(
            resolve_env_setups(&names, &presets),
            ["base", "left", "both"].map(|name| Setup {
                environment: name.into(),
                script: format!("mkdir -p {name}"),
            }),
            "ancestors first, the diamond's base once, and no empty scripts"
        );
        // The same walk the values take, so the two cannot disagree.
        assert!(presets_text(&names, &presets).is_empty());
    }

    /// A script is written only once there is one, so a settings file that
    /// never used one is byte for byte what it was.
    #[test]
    fn a_setup_is_stored_only_when_written() {
        let plain = env_preset("plain", "K=v", &[]);
        let json = serde_json::to_string(&plain).unwrap();
        assert!(!json.contains("setup"), "{json}");
        assert!(serde_json::from_str::<EnvPresetRecord>(&json)
            .unwrap()
            .setup
            .is_empty());

        let scripted = EnvPresetRecord {
            setup: "mkdir -p x".into(),
            ..plain
        };
        let json = serde_json::to_string(&scripted).unwrap();
        assert!(json.contains("\"setup\":\"mkdir -p x\""), "{json}");
        assert_eq!(
            serde_json::from_str::<EnvPresetRecord>(&json).unwrap(),
            scripted
        );
    }

    /// A preset saved before presets had setups loads with none and is
    /// written back without the key.
    #[test]
    fn a_preset_setup_is_stored_only_when_written() {
        let json = r#"{"name":"p","command":"claude","env":[]}"#;
        let loaded: PresetRecord = serde_json::from_str(json).unwrap();
        assert!(loaded.setup.is_empty());
        let saved = serde_json::to_string(&loaded).unwrap();
        assert!(!saved.contains("setup"), "{saved}");

        let scripted = PresetRecord {
            setup: "mkdir -p x".into(),
            ..loaded
        };
        let saved = serde_json::to_string(&scripted).unwrap();
        assert_eq!(
            serde_json::from_str::<PresetRecord>(&saved).unwrap(),
            scripted
        );
    }

    /// Empty inherits; a child's own setup gets its parent's to eval, and a
    /// chain without any setup folds to nothing, which runs the
    /// environments' setups as before.
    #[test]
    fn preset_setups_fold_along_the_chain() {
        let preset = |name: &str, parent: Option<&str>, setup: &str| PresetRecord {
            name: name.into(),
            command: "claude".into(),
            parent: parent.map(str::to_string),
            setup: setup.into(),
            ..PresetRecord::default()
        };
        let presets = vec![
            preset("plain", None, ""),
            preset("plain child", Some("plain"), ""),
            preset("base", None, "echo base"),
            preset("inherits", Some("base"), ""),
            preset("adds", Some("base"), "echo child"),
        ];
        let setup = |name: &str| {
            presets
                .iter()
                .find(|p| p.name == name)
                .unwrap()
                .resolved(&presets)
                .setup
        };
        assert_eq!(setup("plain"), "");
        assert_eq!(setup("plain child"), "");
        let base = format!(
            "{PARENT_SETUP_VAR}={}\necho base",
            crate::shell::quote(DEFAULT_PRESET_SETUP)
        );
        assert_eq!(setup("base"), base);
        assert_eq!(setup("inherits"), base);
        assert_eq!(
            setup("adds"),
            format!(
                "{PARENT_SETUP_VAR}={}\necho child",
                crate::shell::quote(&base)
            )
        );
        assert!(PresetSetup::new("preset `plain`".into(), &setup("plain")).is_none());
    }

    /// Run for real: the default loop runs the environments in order, each
    /// seeing what the one before set, and every level of a chain reaches
    /// the one above through `eval "$HARMONIUM_PARENT_SETUP"`, down to the
    /// default at the root.
    #[test]
    fn a_preset_setup_runs_what_it_is_handed() {
        let env = |name: &str, script: &str| Setup {
            environment: name.into(),
            script: script.into(),
        };
        let environments = [
            env("first", "A=1; echo \"first $A\""),
            env("it's second", "echo \"second $A\""),
        ];
        let preset = |name: &str, parent: Option<&str>, setup: &str| PresetRecord {
            name: name.into(),
            parent: parent.map(str::to_string),
            setup: setup.into(),
            ..PresetRecord::default()
        };
        let presets = vec![
            preset("root", None, "echo root; eval \"$HARMONIUM_PARENT_SETUP\""),
            preset(
                "middle",
                Some("root"),
                "eval \"$HARMONIUM_PARENT_SETUP\"; echo middle",
            ),
            preset(
                "leaf",
                Some("middle"),
                "echo leaf; eval \"$HARMONIUM_PARENT_SETUP\"",
            ),
            preset(
                "picky",
                None,
                "env=\"it's second\"; eval \"${HARMONIUM_ENV_SETUPS[$env]}\"",
            ),
        ];
        let run = |name: &str| {
            let setup = presets
                .iter()
                .find(|p| p.name == name)
                .unwrap()
                .resolved(&presets)
                .setup;
            let setup = PresetSetup::new(name.into(), &setup).unwrap();
            let script = setup.script(&environments);
            crate::shell::run_bash("-e", &script, &[], None)
                .unwrap_or_else(|e| panic!("{e}\n{script}"))
        };
        assert_eq!(run("leaf"), "leaf\nroot\nfirst 1\nsecond 1\nmiddle\n");
        assert_eq!(run("picky"), "second \n");

        let default = PresetSetup::new("d".into(), DEFAULT_PRESET_SETUP).unwrap();
        let out = crate::shell::run_bash("-e", &default.script(&environments), &[], None);
        assert_eq!(out.unwrap(), "first 1\nsecond 1\n");

        let failing = PresetSetup::new("f".into(), DEFAULT_PRESET_SETUP).unwrap();
        let broken = [env("broken", "false; echo unreachable")];
        assert!(crate::shell::run_bash("-e", &failing.script(&broken), &[], None).is_err());
    }

    /// The flag is written only once set, so a state file that never used it
    /// saves exactly as it did before the flag existed, and loads as off.
    #[test]
    fn agents_only_is_stored_only_when_set() {
        let plain = env_preset("plain", "K=v", &[]);
        let json = serde_json::to_string(&plain).unwrap();
        assert!(!json.contains("agents_only"), "{json}");
        let loaded: EnvPresetRecord = serde_json::from_str(&json).unwrap();
        assert!(!loaded.agents_only);

        let marked = EnvPresetRecord {
            agents_only: true,
            ..plain
        };
        let json = serde_json::to_string(&marked).unwrap();
        assert!(json.contains("\"agents_only\":true"), "{json}");
        assert_eq!(
            serde_json::from_str::<EnvPresetRecord>(&json).unwrap(),
            marked
        );
    }

    /// Valid everywhere saves as nothing; a restriction round-trips.
    #[test]
    fn valid_for_is_stored_only_when_set() {
        let plain = env_preset("plain", "K=v", &[]);
        let json = serde_json::to_string(&plain).unwrap();
        assert!(!json.contains("valid_for"), "{json}");
        let narrowed = EnvPresetRecord {
            valid_for: ValidFor {
                presets: vec!["p".into()],
                environments: Vec::new(),
            },
            ..plain
        };
        let json = serde_json::to_string(&narrowed).unwrap();
        assert!(json.contains(r#""valid_for":{"presets":["p"]}"#), "{json}");
        assert_eq!(
            serde_json::from_str::<EnvPresetRecord>(&json).unwrap(),
            narrowed
        );
    }

    /// A preset named covers the presets extending it, not its parents or
    /// its siblings; an agent with no preset gets only what is valid
    /// everywhere, and naming an environment restricts presets too.
    #[test]
    fn valid_for_a_preset_covers_what_extends_it() {
        let preset = |name: &str, parent: Option<&str>| PresetRecord {
            name: name.into(),
            parent: parent.map(Into::into),
            ..PresetRecord::default()
        };
        let presets = [
            preset("base", None),
            preset("container", Some("base")),
            preset("plain", None),
        ];
        let valid = ValidFor {
            presets: vec!["base".into()],
            environments: vec!["gpu".into()],
        };
        assert!(valid.allows_preset(Some("base"), &presets));
        assert!(valid.allows_preset(Some("container"), &presets));
        assert!(!valid.allows_preset(Some("plain"), &presets));
        assert!(!valid.allows_preset(None, &presets));

        let narrower = ValidFor {
            presets: vec!["container".into()],
            ..ValidFor::default()
        };
        assert!(!narrower.allows_preset(Some("base"), &presets));
        let helper = ValidFor {
            environments: vec!["gpu".into()],
            ..ValidFor::default()
        };
        assert!(!helper.allows_preset(Some("base"), &presets));

        let everywhere = ValidFor::default();
        assert!(everywhere.allows_preset(None, &presets));
    }

    /// Renaming an environment renames it where others name it valid for.
    #[test]
    fn renaming_an_environment_renames_it_in_valid_for() {
        let mut state = AppState::default();
        state.settings.env_presets = vec![EnvPresetRecord {
            name: "helper".into(),
            valid_for: ValidFor {
                presets: Vec::new(),
                environments: vec!["gpu".into()],
            },
            ..EnvPresetRecord::default()
        }];
        assert!(state.rename_environment("gpu", "cuda"));
        assert_eq!(
            state.settings.env_presets[0].valid_for.environments,
            ["cuda"]
        );
    }

    /// Several presets at once, each one's ancestors ahead of it, and the
    /// later ones able to override what the earlier ones set — which is what
    /// makes a list of these a composition rather than a pick.
    #[test]
    fn environment_presets_resolve_ancestors_first_and_in_order() {
        let presets = vec![
            env_preset("cluster", "ACCOUNT=proj01 MODE=batch", &[]),
            env_preset("gpu", "GPUS=4", &["cluster"]),
            env_preset("debug", "MODE=debug", &[]),
        ];

        // One preset drags its parent in ahead of itself.
        assert_eq!(
            presets_text(&["gpu".to_string()], &presets),
            "ACCOUNT=proj01 MODE=batch GPUS=4"
        );
        // Two, in the order asked for: `debug` last, so its MODE wins.
        assert_eq!(
            presets_text(&["gpu".to_string(), "debug".to_string()], &presets),
            "ACCOUNT=proj01 MODE=batch GPUS=4 MODE=debug"
        );
        // The other way round, and it does not.
        assert_eq!(
            presets_text(&["debug".to_string(), "gpu".to_string()], &presets),
            "MODE=debug ACCOUNT=proj01 MODE=batch GPUS=4"
        );
        assert_eq!(presets_text(&[], &presets), "");
    }

    /// The shape multiple inheritance is actually for: two presets built on
    /// one. The shared ancestor is applied once, at the earliest point
    /// something needed it, so what is built on it still comes after — and a
    /// variable does not take a value that depends on how many paths led to
    /// it.
    #[test]
    fn a_shared_ancestor_is_applied_once() {
        let presets = vec![
            env_preset("base", "ROOT=/opt COUNT=1", &[]),
            env_preset("left", "LEFT=yes", &["base"]),
            env_preset("right", "RIGHT=yes", &["base"]),
            env_preset("both", "", &["left", "right"]),
        ];
        assert_eq!(
            presets_text(&["both".to_string()], &presets),
            "ROOT=/opt COUNT=1 LEFT=yes RIGHT=yes"
        );
        // Named twice at the top level, it is still applied once.
        assert_eq!(
            presets_text(&["left".to_string(), "left".to_string()], &presets),
            "ROOT=/opt COUNT=1 LEFT=yes"
        );
    }

    /// A loop and a name nothing matches both have to come back with the rest
    /// of the environment rather than hanging or vanishing.
    #[test]
    fn a_broken_environment_preset_is_skipped_not_fatal() {
        let looped = vec![
            env_preset("a", "A=1", &["b"]),
            env_preset("b", "B=2", &["a"]),
        ];
        // Whatever it resolves to, it resolves — and keeps both halves.
        let resolved = presets_text(&["a".to_string()], &looped);
        assert!(resolved.contains("A=1"), "got {resolved}");
        assert!(resolved.contains("B=2"), "got {resolved}");

        let orphan = vec![env_preset("only", "X=1", &["gone"])];
        assert_eq!(presets_text(&["only".to_string()], &orphan), "X=1");
        assert_eq!(presets_text(&["missing".to_string()], &orphan), "");
    }

    /// What [`resolve_env_presets`] composes, as the line it would be
    /// edited as — so an entry a later environment overrides is visible
    /// rather than collapsed away by the comparison.
    fn presets_text(names: &[String], presets: &[EnvPresetRecord]) -> String {
        chain_text(&resolve_env_presets(names, presets))
    }

    fn record(preset: Option<&str>, command: Option<&str>, env: &str) -> AgentRecord {
        AgentRecord {
            id: "a".into(),
            name: "a".into(),
            description: String::new(),
            workdir: PathBuf::from("/w"),
            branch: None,
            preset: preset.map(str::to_string),
            command: command.map(str::to_string),
            resume_command: None,
            env: test_env(env),
            terminals: Vec::new(),
            tab_order: Vec::new(),
            env_presets: Vec::new(),
            group: None,
            cli: Default::default(),
            setup: Default::default(),
        }
    }

    /// The two shapes an agent can have, side by side against the same
    /// presets, before and after one is edited: an agent following a preset
    /// starts on what its whole chain says *now*, and one with a command of
    /// its own — every agent saved before agents followed presets — starts
    /// on exactly what it stored, whatever happens to the preset it once
    /// came from. Including when its stored command and the preset it
    /// followed are both left behind in the record.
    #[test]
    fn an_agent_follows_its_preset_and_one_with_its_own_command_does_not() {
        let mut presets = vec![
            PresetRecord {
                name: "base".into(),
                command: "wrapper".into(),
                env: test_env("HOST=one"),
                template: true,
                ..PresetRecord::default()
            },
            PresetRecord {
                name: "sandbox".into(),
                command: format!("${PARENT_COMMAND_VAR} --"),
                env: test_env("MODE=sandbox"),
                parent: Some("base".into()),
                ..PresetRecord::default()
            },
        ];
        // As written by the spawn of yesterday: the preset flattened in.
        let own = record(None, Some("wrapper --"), "HOST=one MODE=sandbox");
        let following = record(Some("sandbox"), None, "");
        // A following agent's own fields are not what it runs, even if
        // something left them filled in.
        let following_with_leftovers = record(Some("sandbox"), Some("stale"), "STALE=1");

        // An agent that follows the preset is given the chain, one
        // environment per preset in it; one that was flattened long ago has
        // the one environment it stored. The same variables either way.
        let expected = Launch {
            start: "wrapper --".into(),
            resume: format!("wrapper -- {RESUME_FLAG}"),
            env: vec![test_env("HOST=one"), test_env("MODE=sandbox")],
            cli: Default::default(),
            setup: Default::default(),
        };
        let own_expected = Launch {
            start: "wrapper --".into(),
            resume: format!("wrapper -- {RESUME_FLAG}"),
            env: vec![test_env("HOST=one MODE=sandbox")],
            cli: Default::default(),
            setup: Default::default(),
        };
        assert_eq!(following.launch(&presets).unwrap(), expected);
        assert_eq!(following_with_leftovers.launch(&presets).unwrap(), expected);
        assert_eq!(own.launch(&presets).unwrap(), own_expected);

        // Edited at the root of the chain.
        presets[0].command = "wrapper --mount /x".into();
        presets[0].env = test_env("HOST=two");
        assert_eq!(
            own.launch(&presets).unwrap(),
            own_expected,
            "own command, untouched"
        );
        assert_eq!(
            following.launch(&presets).unwrap(),
            Launch {
                start: "wrapper --mount /x --".into(),
                resume: format!("wrapper --mount /x -- {RESUME_FLAG}"),
                env: vec![test_env("HOST=two"), test_env("MODE=sandbox")],
                cli: Default::default(),
                setup: Default::default(),
            },
            "the edit reaches the agent that follows the preset"
        );

        // Removed: the one following it refuses, naming what is missing;
        // the one with its own command does not even notice.
        presets.remove(1);
        let refused = following.launch(&presets).unwrap_err();
        assert!(
            refused.contains("`sandbox`") && refused.contains("no longer exists"),
            "{refused}"
        );
        assert_eq!(own.launch(&presets).unwrap(), own_expected);
    }

    /// A preset with an empty command starts the built-in, the way an agent
    /// with no command of its own does, rather than running the task alone.
    #[test]
    fn a_followed_preset_with_no_command_starts_claude() {
        let presets = vec![PresetRecord {
            name: "bare".into(),
            ..PresetRecord::default()
        }];
        let launch = record(Some("bare"), None, "").launch(&presets).unwrap();
        assert_eq!(launch.start, "claude");
        assert_eq!(launch.resume, format!("claude {RESUME_FLAG}"));
    }

    /// Absent from every state file written before agents followed presets,
    /// and absent from what is written for an agent that follows none, so
    /// those files read and write exactly as they did.
    #[test]
    fn the_preset_an_agent_follows_is_only_written_when_there_is_one() {
        let own = serde_json::to_value(record(None, Some("claude"), "")).unwrap();
        assert!(own.get("preset").is_none(), "{own}");
        let following = serde_json::to_value(record(Some("p"), None, "")).unwrap();
        assert_eq!(following["preset"], "p");
        let read: AgentRecord = serde_json::from_value(following).unwrap();
        assert_eq!(read.preset.as_deref(), Some("p"));
    }

    /// A preset renamed in settings takes the agents following it along —
    /// all renames at once, so two presets that swapped names keep their
    /// own agents rather than one of them collecting both.
    #[test]
    fn renaming_presets_moves_the_agents_that_follow_them() {
        let mut state = AppState::default();
        let mut project = ProjectRecord::new(PathBuf::from("/r"));
        for (id, preset) in [
            ("1", Some("a")),
            ("2", Some("b")),
            ("3", Some("c")),
            ("4", None),
        ] {
            project.agents.push(AgentRecord {
                id: id.into(),
                ..record(preset, None, "")
            });
        }
        state.projects.push(project);
        state.rename_presets(&[("a".into(), "b".into()), ("b".into(), "a".into())]);
        let presets: Vec<Option<&str>> = state.projects[0]
            .agents
            .iter()
            .map(|agent| agent.preset.as_deref())
            .collect();
        assert_eq!(presets, [Some("b"), Some("a"), Some("c"), None]);
    }

    /// Restarting without the flag is the same command line with nothing
    /// appended — not a different command, and not the stored legacy resume
    /// line, which already has the flag baked into it and would defeat the
    /// whole point of asking for a new session.
    #[test]
    fn starting_over_is_the_command_without_the_resume_flag() {
        let agent = |command: Option<&str>, legacy: Option<&str>| AgentRecord {
            id: "a".into(),
            name: "a".into(),
            description: String::new(),
            workdir: PathBuf::from("/w"),
            branch: None,
            preset: None,
            command: command.map(str::to_string),
            resume_command: legacy.map(str::to_string),
            env: Env::default(),
            terminals: Vec::new(),
            tab_order: Vec::new(),
            env_presets: Vec::new(),
            group: None,
            cli: Default::default(),
            setup: Default::default(),
        };

        let spawned = agent(Some("  claude-isol -v /r:/r --  "), None);
        assert_eq!(spawned.start_command(), "claude-isol -v /r:/r --");
        assert_eq!(
            spawned.resume_command(),
            format!("claude-isol -v /r:/r -- {RESUME_FLAG}")
        );

        // An old record with only the legacy line: the flag is inside it, so
        // starting over falls back to the built-in rather than reusing it.
        let legacy = agent(None, Some("claude --continue"));
        assert_eq!(legacy.start_command(), "claude");
        assert_eq!(legacy.resume_command(), "claude --continue");

        let bare = agent(None, None);
        assert_eq!(bare.start_command(), "claude");
        assert_eq!(bare.resume_command(), format!("claude {RESUME_FLAG}"));
    }

    /// The resume line is the spawn command plus the flag, so storing it only
    /// created a second thing to keep in step. An old file still carries one;
    /// it is read, used if the command is missing, and never written back.
    #[test]
    fn an_agents_resume_command_is_derived_and_not_persisted() {
        let state = parse_state(
            r#"{"projects": [{"path": "/repo", "name": "repo", "agents": [
                {"id": "a", "name": "one", "description": "", "workdir": "/w",
                 "command": "  claude --model haiku  ",
                 "resume_command": "something stale and wrong"},
                {"id": "b", "name": "two", "description": "", "workdir": "/w2",
                 "resume_command": "legacy --continue"}
            ]}]}"#,
        )
        .unwrap();
        let agents = &state.projects[0].agents;

        // The command wins over whatever the file happened to hold.
        assert_eq!(
            agents[0].resume_command(),
            format!("claude --model haiku {RESUME_FLAG}")
        );
        // With no command at all, the stored line is still the best guess.
        assert_eq!(agents[1].resume_command(), "legacy --continue");

        // And it is gone from what gets written back.
        let json = serde_json::to_string(&state).unwrap();
        assert!(
            !json.contains("resume_command"),
            "resume_command should not be serialised: {json}"
        );
    }

    #[test]
    fn saved_presets_and_agents_are_migrated_on_load() {
        let state = parse_state(
            r#"{
                "projects": [{
                    "path": "/repo", "name": "repo", "agents": [{
                        "id": "a", "name": "fix-login", "description": "…",
                        "workdir": "/worktrees/fix-login", "branch": "fix-login",
                        "command": "claude-isol --local --",
                        "resume_command": "claude-isol --local -- --continue"
                    }]
                }],
                "settings": {"presets": [{"name": "isolated", "command": "claude-isol --local --"}]}
            }"#,
        )
        .unwrap();

        let preset = &state.settings.presets[0];
        assert_eq!(
            preset.command,
            format!("claude-isol --local {MOUNT_GIT_ROOT} --")
        );

        // The agent's own snapshot too, or it would resume without git — and
        // the resume line follows the command rather than being patched
        // alongside it.
        let agent = &state.projects[0].agents[0];
        assert!(agent.command.as_deref().unwrap().contains(MOUNT_GIT_ROOT));
        assert_eq!(
            agent.resume_command(),
            format!("claude-isol --local {MOUNT_GIT_ROOT} -- {RESUME_FLAG}")
        );
    }

    #[test]
    fn state_that_does_not_parse_is_reported_not_defaulted() {
        // A file from a version whose format this one doesn't know: reading it
        // as an empty session would wipe every project and preset on the next
        // save, so it has to come back as an error.
        assert!(parse_state(r#"{"projects": "not a list"}"#).is_err());
        assert!(parse_state("").is_err());
        // Truncated by a crash mid-write.
        assert!(parse_state(r#"{"projects": [{"path": "/repo""#).is_err());

        // Unknown fields from a newer version are still readable, though —
        // only what serde genuinely can't map is fatal.
        let state = parse_state(r#"{"projects": [], "future_field": 7}"#).unwrap();
        assert!(state.projects.is_empty());
    }

    /// A private directory for one test. The state file is addressed by path
    /// here rather than through `HARMONIUM_DATA_DIR`, so these tests don't race
    /// the other modules' tests over one process-wide variable.
    fn temp_dir(test: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("harmonium-state-{}-{test}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn state_with_project(path: &str) -> AppState {
        AppState {
            projects: vec![ProjectRecord::new(PathBuf::from(path))],
            ..AppState::default()
        }
    }

    /// Read a state file back without taking the lock the live handle holds.
    fn reload(path: &Path) -> AppState {
        read_at(path).unwrap().unwrap()
    }

    #[test]
    fn saving_replaces_the_file_it_last_wrote() {
        let file = temp_dir("save").join("nested/state.json");
        let (mut handle, state) = StateFile::load_from(file.clone()).unwrap();
        // Nothing there yet: the parent directory is created on the way.
        assert!(state.projects.is_empty());
        handle.save(&state_with_project("/one")).unwrap();
        handle.save(&state_with_project("/two")).unwrap();

        assert_eq!(reload(&file).projects[0].path, PathBuf::from("/two"));
        // Every write goes through a temporary file, and none is left behind.
        let strays: Vec<_> = std::fs::read_dir(file.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name != "state.json" && name != LOCK_FILE_NAME)
            .collect();
        assert!(strays.is_empty(), "left behind {strays:?}");
    }

    #[test]
    fn a_second_harmonium_does_not_get_the_session() {
        let file = temp_dir("lock").join("state.json");
        let (first, _) = StateFile::load_from(file.clone()).unwrap();
        match StateFile::load_from(file.clone()) {
            Err(LoadError::Locked { path }) => {
                assert_eq!(path, file.with_file_name(LOCK_FILE_NAME))
            }
            Err(error) => panic!("expected the session to be locked, got {error}"),
            Ok(_) => panic!("expected the session to be locked"),
        }
        // Looking without claiming is always allowed — `harmonium plan` does it
        // while the app is running.
        assert!(read_at(&file).unwrap().is_none());

        // The lock goes with the handle, so quitting hands the session on —
        // though not quite at once here: a test forking a process in
        // parallel gives its child a copy of every open file until it execs,
        // and the lock is released only when the last copy closes.
        drop(first);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
        while StateFile::load_from(file.clone()).is_err() {
            assert!(
                std::time::Instant::now() < deadline,
                "the session was not handed on"
            );
            std::thread::yield_now();
        }
    }

    #[test]
    fn a_foreign_write_is_parked_not_overwritten() {
        let dir = temp_dir("conflict");
        let file = dir.join("state.json");
        let (mut handle, _) = StateFile::load_from(file.clone()).unwrap();
        handle.save(&state_with_project("/mine")).unwrap();

        // Somebody edits the file behind harmonium's back — the jq splice, an
        // editor, a second harmonium.
        let theirs = r#"{"projects": [{"path": "/theirs", "name": "theirs", "agents": []}]}"#;
        std::fs::write(&file, theirs).unwrap();

        let rejected = match handle.save(&state_with_project("/mine")) {
            Err(SaveError::Conflict { rejected, .. }) => rejected.unwrap(),
            other => panic!("expected a conflict, got {other:?}"),
        };
        // Neither side is lost: their file stands, ours is next to it.
        assert_eq!(std::fs::read_to_string(&file).unwrap(), theirs);
        assert_eq!(rejected, dir.join(REJECTED_FILE_NAME));
        assert_eq!(reload(&rejected).projects[0].path, PathBuf::from("/mine"));

        // And it stays refused for the rest of the session — the later save is
        // the one that ends up parked, not an extra file.
        assert!(matches!(
            handle.save(&state_with_project("/mine-again")),
            Err(SaveError::Conflict { .. })
        ));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), theirs);
        assert_eq!(
            reload(&rejected).projects[0].path,
            PathBuf::from("/mine-again")
        );
    }

    #[test]
    fn a_state_file_that_is_only_read_still_counts_as_ours() {
        let file = temp_dir("reload").join("state.json");
        std::fs::write(
            &file,
            r#"{"projects": [{"path": "/repo", "name": "repo", "agents": []}]}"#,
        )
        .unwrap();
        // Loaded, then saved without anyone else touching it: no conflict,
        // even though what harmonium writes back isn't byte-identical to what
        // it read (migrations, formatting).
        let (mut handle, state) = StateFile::load_from(file).unwrap();
        handle.save(&state).unwrap();
        handle.save(&state).unwrap();
    }

    #[test]
    fn a_deleted_state_file_is_recreated() {
        let file = temp_dir("deleted").join("state.json");
        let (mut handle, _) = StateFile::load_from(file.clone()).unwrap();
        handle.save(&state_with_project("/one")).unwrap();
        // Moving it aside is what harmonium tells people to do; there is
        // nothing left to clobber, so this is not a conflict.
        std::fs::remove_file(&file).unwrap();
        handle.save(&state_with_project("/two")).unwrap();
        assert_eq!(reload(&file).projects[0].path, PathBuf::from("/two"));
    }

    /// The floor under every test in this crate: whatever `HARMONIUM_DATA_DIR`
    /// happens to be — unset, or pointed somewhere by another module's test —
    /// a test process must not resolve to the directory a real harmonium runs
    /// out of, where it would take that session's lock, save over its state
    /// file, or delete worktrees agents are working in.
    #[test]
    fn a_test_never_lands_on_the_real_data_dir() {
        assert_ne!(
            data_dir(),
            crate::platform::default_data_dir(),
            "a test would be working in the running harmonium's data directory"
        );
    }

    #[test]
    fn isolated_presets_only_created_when_installed() {
        // Counted on the *resolved* commands: only the base still spells the
        // wrapper out, and the two built on it reach it through their parent.
        let running_the_wrapper = |presets: &[PresetRecord]| {
            presets
                .iter()
                .filter(|preset| {
                    preset
                        .resolved(presets)
                        .command
                        .starts_with(ISOLATION_WRAPPER)
                })
                .count()
        };
        assert_eq!(
            running_the_wrapper(&seeded_presets(true, None, ENVIRONMENTS)),
            3
        );
        assert_eq!(
            running_the_wrapper(&seeded_presets(false, None, ENVIRONMENTS)),
            0
        );
        // The plain preset is there either way.
        for presets in [
            seeded_presets(true, None, ENVIRONMENTS),
            seeded_presets(false, None, ENVIRONMENTS),
        ] {
            assert!(presets.iter().any(
                |preset| preset.name == "claude-code" && preset.command.starts_with("claude ")
            ));
        }
        // And the real list is one of the two, whichever this machine is.
        let shipped = default_presets().len();
        let counts: Vec<usize> = [(true, true), (true, false), (false, true), (false, false)]
            .iter()
            .map(|(isolation, opencode)| {
                seeded_presets(*isolation, opencode.then_some(true), &[]).len()
            })
            .collect();
        assert!(counts.contains(&shipped), "{shipped} not in {counts:?}");
    }

    /// Environments as the extensions hand them over, spelled out: core's
    /// tests may not name an extension either.
    const ENVIRONMENTS: &[SeededEnvironment] = &[
        SeededEnvironment {
            name: "harmonium",
            claude_flags: "\"${HARMONIUM_MCP_CLAUDE_FLAGS[@]}\"",
            sandbox_flags: "\"${HARMONIUM_CLAUDE_ISOL_FLAGS[@]}\"",
            opencode_setup: r#"[ -z "${HARMONIUM_MCP_SERVER:-}" ] ||
  config=$(jq -c --arg server "$HARMONIUM_MCP_SERVER" \
    '.mcp.harmonium = {type: "local", command: [$server]}' <<<"$config")"#,
        },
        SeededEnvironment {
            name: "agent state",
            claude_flags: "\"${HARMONIUM_AGENT_STATE_CLAUDE_FLAGS[@]}\"",
            sandbox_flags: "\"${HARMONIUM_AGENT_STATE_CLAUDE_ISOL_FLAGS[@]}\"",
            opencode_setup: r#"[ -z "${HARMONIUM_AGENT_STATE_OPENCODE_PLUGIN:-}" ] ||
  config=$(jq -c --arg plugin "$HARMONIUM_AGENT_STATE_OPENCODE_PLUGIN" \
    '.plugin += [$plugin]' <<<"$config")"#,
        },
    ];

    /// The seeded presets name what the environments provide, each where
    /// its program reads it: claude's flags among claude's arguments,
    /// claude-isol's in front of its `--` and claude's behind it.
    #[test]
    fn seeded_presets_name_the_environments_they_extend() {
        let presets = seeded_presets(true, None, ENVIRONMENTS);
        for preset in presets.iter().filter(|preset| !preset.template) {
            let resolved = preset.resolved(&presets);
            assert_eq!(
                resolved.env_presets,
                ["harmonium", "agent state"],
                "{}",
                preset.name
            );
            let command = &resolved.command;
            let claude = match command.split_once(" -- ") {
                Some((wrapper, claude)) => {
                    assert!(wrapper.starts_with(ISOLATION_WRAPPER), "{command}");
                    for environment in ENVIRONMENTS {
                        assert!(wrapper.contains(environment.sandbox_flags), "{command}");
                        assert!(!wrapper.contains(environment.claude_flags), "{command}");
                    }
                    claude
                }
                None => command.strip_prefix("claude ").expect(command),
            };
            for environment in ENVIRONMENTS {
                assert!(claude.contains(environment.claude_flags), "{command}");
                assert!(!claude.contains(environment.sandbox_flags), "{command}");
            }
        }
        assert_eq!(presets.iter().filter(|preset| !preset.template).count(), 3);
    }

    /// Built without any extension, the presets are what they always were.
    #[test]
    fn seeded_presets_without_environments_name_none() {
        let presets = seeded_presets(true, None, &[]);
        let commands: Vec<String> = presets
            .iter()
            .map(|preset| preset.resolved(&presets).command)
            .collect();
        assert_eq!(
            commands,
            [
                "claude".to_string(),
                format!("claude-isol {MOUNT_GIT_ROOT}"),
                format!("claude-isol {MOUNT_GIT_ROOT} --local --"),
                format!("claude-isol {MOUNT_GIT_ROOT} --"),
            ]
        );
        assert!(presets.iter().all(|preset| preset.env_presets.is_empty()));
    }

    /// Restarting resumes with the very command the agent started with, so
    /// `--continue` lands after the flags rather than in place of them.
    #[test]
    fn resuming_a_seeded_preset_keeps_its_flags() {
        let presets = seeded_presets(true, None, ENVIRONMENTS);
        for preset in presets.iter().filter(|preset| !preset.template) {
            let mut agent = project(&[], &["a"]).agents.remove(0);
            agent.set_runs(Runs::Preset(preset.name.clone()));
            let launch = agent.launch(&presets).unwrap();
            assert_eq!(launch.resume, format!("{} {RESUME_FLAG}", launch.start));
            for environment in ENVIRONMENTS {
                assert!(
                    launch.resume.contains(environment.claude_flags),
                    "{}",
                    launch.resume
                );
            }
        }
    }

    /// With the environments unticked — or for the planner, which gets none
    /// of harmonium's — the arrays are not set at all. Commands run under
    /// `bash -u`, and an unset array named as `"${NAME[@]}"` must still be
    /// no arguments rather than an error.
    #[test]
    fn seeded_commands_run_with_the_environments_unticked() {
        let presets = seeded_presets(true, None, ENVIRONMENTS);
        for preset in presets.iter().filter(|preset| !preset.template) {
            let command = preset.resolved(&presets).command;
            // The program prints what it is given in its place.
            let (_, args) = command.split_once(' ').unwrap();
            let argv = crate::shell::bash_command("", &format!("printf '%s\\n' {args}"));
            let output = std::process::Command::new(&argv[0])
                .args(&argv[1..])
                .arg(RESUME_FLAG)
                .env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap_or_default())
                .env("HARMONIUM_TASK_GIT_ROOT", "/repo")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "`{command}`: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let printed = String::from_utf8(output.stdout).unwrap();
            let printed: Vec<&str> = printed.lines().collect();
            let expected: &[&str] = match preset.name.as_str() {
                "claude-code" => &[RESUME_FLAG],
                "claude-code isolated bubblewrap" => {
                    &["-v", "/repo:/repo", "--local", "--", RESUME_FLAG]
                }
                _ => &["-v", "/repo:/repo", "--", RESUME_FLAG],
            };
            assert_eq!(printed, expected, "`{command}`");
        }
    }

    /// Presets saved as they used to be seeded take up the flags and the
    /// environments; one the user has changed keeps what they wrote.
    #[test]
    fn seeded_presets_saved_before_the_flags_are_migrated_unless_customised() {
        let current = seeded_presets(true, None, ENVIRONMENTS);
        let state = parse_state_with(
            r#"{"projects": [], "settings": {"presets": [
                {"name": "claude-code", "command": "claude"},
                {"name": "claude-code isolated base", "command": "claude-isol", "template": true},
                {"name": "claude-code isolated bubblewrap",
                 "command": "$HARMONIUM_PARENT_PRESET_CMD --local --",
                 "parent": "claude-code isolated base"},
                {"name": "claude-code isolated container",
                 "command": "$HARMONIUM_PARENT_PRESET_CMD --",
                 "parent": "claude-code isolated base"},
                {"name": "mine", "command": "claude"}
            ]}}"#,
            ENVIRONMENTS,
        )
        .unwrap();
        let saved = &state.settings.presets;
        for (saved, seeded) in saved.iter().zip(&current) {
            assert_eq!(saved.name, seeded.name);
            assert_eq!(saved.command, seeded.command);
            assert_eq!(saved.env_presets, seeded.env_presets, "{}", saved.name);
        }
        assert_eq!(saved[4].command, "claude", "not one of the seeded presets");
        assert!(saved[4].env_presets.is_empty());

        // opencode as it was first seeded, naming nothing.
        let state = parse_state_with(
            r#"{"projects": [], "settings": {"presets": [
                {"name": "opencode", "command": "opencode", "prompt_flag": "--prompt"},
                {"name": "opencode", "command": "opencode --auto"}
            ]}}"#,
            ENVIRONMENTS,
        )
        .unwrap();
        let saved = &state.settings.presets;
        let jq = program_available(JQ);
        let seeded = opencode_preset(ENVIRONMENTS, jq);
        assert_eq!(saved[0].command, seeded.command);
        assert_eq!(saved[0].env_presets, seeded.env_presets);
        assert_eq!(saved[0].setup, seeded.setup);
        assert_eq!(saved[1].command, "opencode --auto", "customised");
        assert!(saved[1].env_presets.is_empty());

        // Customised: the plain one by hand, and the base — so the sandboxes
        // built on it are left alone too, rather than given claude's flags
        // without the mounts that make them work.
        let state = parse_state_with(
            r#"{"projects": [], "settings": {"presets": [
                {"name": "claude-code", "command": "claude --model haiku"},
                {"name": "claude-code isolated base", "command": "claude-isol -v /x:/x"},
                {"name": "claude-code isolated container",
                 "command": "$HARMONIUM_PARENT_PRESET_CMD --",
                 "parent": "claude-code isolated base"}
            ]}}"#,
            ENVIRONMENTS,
        )
        .unwrap();
        let saved = &state.settings.presets;
        assert_eq!(saved[0].command, "claude --model haiku");
        assert!(saved[0].env_presets.is_empty());
        assert!(!saved[1].command.contains(ENVIRONMENTS[0].sandbox_flags));
        assert_eq!(saved[2].command, "$HARMONIUM_PARENT_PRESET_CMD --");

        // Saved before the base: one line each, the flags on either side of
        // the separator.
        let state = parse_state_with(
            r#"{"projects": [], "settings": {"presets": [
                {"name": "claude-code isolated bubblewrap", "command": "claude-isol --local --"}
            ]}}"#,
            ENVIRONMENTS,
        )
        .unwrap();
        let preset = &state.settings.presets[0];
        assert_eq!(
            preset.command,
            format!(
                "claude-isol --local {MOUNT_GIT_ROOT} {} -- {}",
                sandbox_flags(ENVIRONMENTS),
                claude_flags(ENVIRONMENTS)
            )
        );
        assert_eq!(preset.env_presets, ["harmonium", "agent state"]);
    }

    /// The preset the spawn form opens on used to be one for every project,
    /// saved by name or, before that, by position. Read now, it becomes the
    /// last one used of every project that has none of its own, and is not
    /// written back.
    #[test]
    fn a_last_preset_saved_for_every_project_goes_to_each() {
        let presets = r#""presets":[{"name":"a","command":"x"},{"name":"b","command":"y"}]"#;
        let projects = r#"[{"path":"/p","name":"p","agents":[]},
            {"path":"/q","name":"q","agents":[],"last_spawned_preset":"a"}]"#;
        let lasts = |state: &AppState| -> Vec<Option<String>> {
            state
                .projects
                .iter()
                .map(|p| p.last_spawned_preset.clone())
                .collect()
        };
        for settings in [r#""last_preset":1"#, r#""last_spawned_preset":"b""#] {
            let state = parse_state(&format!(
                r#"{{"projects":{projects},"settings":{{{settings},{presets}}}}}"#
            ))
            .unwrap();
            assert_eq!(lasts(&state), [Some("b".into()), Some("a".into())]);
            let written = serde_json::to_value(&state).unwrap();
            assert_eq!(written["projects"][0]["last_spawned_preset"], "b");
            assert!(written["settings"].get("last_preset").is_none());
            assert!(written["settings"].get("last_spawned_preset").is_none());
        }
        // An index past the end names nothing, rather than failing the load.
        let state = parse_state(&format!(
            r#"{{"projects":{projects},"settings":{{"last_preset":9}}}}"#
        ))
        .unwrap();
        assert_eq!(lasts(&state), [None, Some("a".into())]);
    }

    #[test]
    fn an_environment_and_its_variable_are_renamed_wherever_they_are_saved() {
        let var = |name: &str, value: &str| EnvVar::expanded(name, value);
        let mut state = AppState::default();
        let mut project = ProjectRecord::new("/p".into());
        project.agents.push(AgentRecord {
            id: "a".into(),
            name: "a".into(),
            description: String::new(),
            workdir: "/p".into(),
            branch: None,
            preset: None,
            command: Some("claude $OLD_FLAGS".into()),
            resume_command: None,
            env: Env::from_vars([var("OLD_FLAGS", "$OLD_FLAGS --more")]),
            terminals: Vec::new(),
            tab_order: Vec::new(),
            env_presets: vec!["gpu".into(), "old".into()],
            group: None,
            cli: Default::default(),
            setup: Default::default(),
        });
        state.projects.push(project);
        state.settings.presets[0].command = "claude ${OLD_FLAGS}".into();
        state.settings.presets[0].env_presets = vec!["old".into()];
        state.settings.planner_env_presets = vec!["old".into()];
        state.settings.environment_order = vec!["mine".into(), "old".into()];
        state.settings.env_presets.push(EnvPresetRecord {
            name: "mine".into(),
            env: Env::default(),
            extends: vec!["old".into()],
            agents_only: false,
            valid_for: Default::default(),
            setup: String::new(),
        });
        state.settings.env_additions.insert(
            "old".into(),
            Env::from_vars([var("X", "$OLD_FLAGS"), EnvVar::literal("Y", "$OLD_FLAGS")]),
        );

        assert!(state.rename_environment("old", "new"));
        assert!(state.rename_variable("OLD_FLAGS", "NEW_FLAGS"));
        let agent = &state.projects[0].agents[0];
        assert_eq!(agent.env_presets, ["gpu", "new"]);
        assert_eq!(agent.command.as_deref(), Some("claude $NEW_FLAGS"));
        assert_eq!(agent.env.vars()[0], var("NEW_FLAGS", "$NEW_FLAGS --more"));
        let settings = &state.settings;
        assert_eq!(settings.presets[0].command, "claude ${NEW_FLAGS}");
        assert_eq!(settings.presets[0].env_presets, ["new"]);
        assert_eq!(settings.planner_env_presets, ["new"]);
        assert_eq!(settings.env_presets[0].extends, ["new"]);
        assert_eq!(settings.environment_order, ["mine", "new"]);
        assert!(!settings.env_additions.contains_key("old"));
        assert_eq!(settings.env_additions["new"].vars()[0].value, "$NEW_FLAGS");
        assert_eq!(
            settings.env_additions["new"].vars()[1].value,
            "$OLD_FLAGS",
            "a literal value names nothing"
        );
        // Done once: a second start finds nothing left to rename.
        assert!(!state.rename_environment("old", "new"));
        assert!(!state.rename_variable("OLD_FLAGS", "NEW_FLAGS"));
    }
}
