//! What collaboration keeps between runs, in files of its own beside
//! harmonium's state rather than in it.

use std::collections::HashMap;
use std::io::{BufRead as _, Write as _};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::state::{AgentId, GroupId};

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Settings {
    /// How long allowing one agent to message another lasts. 0 asks every
    /// time.
    pub ask_again_hours: u64,
}

impl Settings {
    /// How long the links in a project last until an agent's form picks
    /// otherwise for it: as long as allowing a message does.
    pub fn default_period(&self) -> Period {
        Period::Hours(self.ask_again_hours)
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            ask_again_hours: 24,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Parent {
    pub id: AgentId,
    /// As it was at the spawn; the row shows this without asking harmonium.
    pub name: String,
}

/// One end of a [`Link`]: a single agent, or all agents in a group or
/// project, including agents added to it later.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum Target {
    Agent {
        id: AgentId,
        project: PathBuf,
    },
    /// The sidebar group of that id, in the project at `project`.
    Group {
        project: PathBuf,
        id: GroupId,
    },
    Project {
        path: PathBuf,
    },
}

impl Target {
    pub fn is_agent(&self, agent: &str) -> bool {
        matches!(self, Self::Agent { id, .. } if id == agent)
    }

    /// The project the target is in, or for a project, the project itself.
    pub fn project(&self) -> &Path {
        match self {
            Self::Project { path } => path,
            Self::Group { project, .. } | Self::Agent { project, .. } => project,
        }
    }
}

/// Which way messages go between an agent and a target, seen from the
/// agent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    /// The agent may message the target.
    To,
    /// The target may message the agent.
    From,
    /// Both.
    Both,
}

/// How long something stays allowed, counted from when it was picked;
/// ordered from what allows least to what allows most, 0 hours aside.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum Period {
    /// Until one message has gone each way it lets: see
    /// [`Store::take_permission`].
    Once,
    Hours(u64),
    Always,
}

impl Period {
    /// When something picked at `since` for this period runs out, in
    /// seconds since the epoch; `None` if time does not end it.
    fn end(self, since: u64) -> Option<u64> {
        const HOUR: u64 = 3600;
        match self {
            Period::Hours(hours) => Some(since.saturating_add(hours.saturating_mul(HOUR))),
            Period::Once | Period::Always => None,
        }
    }
}

/// How long a [`Link`] stays allowed.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Lasts {
    /// As long as the project's period: see [`Links::project_period`].
    #[default]
    Project,
    For(Period),
}

/// The two ends of a [`Link`], sorted, so that a pair has one key in
/// whichever order its ends are named.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Key(Target, Target);

impl Key {
    pub fn new(a: &Target, b: &Target) -> Self {
        if a <= b {
            Self(a.clone(), b.clone())
        } else {
            Self(b.clone(), a.clone())
        }
    }

    pub fn ends(&self) -> [&Target; 2] {
        [&self.0, &self.1]
    }
}

/// How long one end of a [`Link`] may message the other.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Way {
    #[serde(default)]
    pub lasts: Lasts,
    /// When it was last picked or changed; seconds since the epoch.
    pub since: u64,
}

/// A standing permission between the two ends of its [`Key`], `a` and
/// `b`: an end with a [`Way`] may message the other without the user being
/// asked, for as long as its way says.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Link {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_a: Option<Way>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_b: Option<Way>,
}

impl Link {
    /// How long the end `from` of `key`, this link's, may message the
    /// other, if it may.
    pub fn way(&self, key: &Key, from: &Target) -> Option<&Way> {
        if *from == key.0 {
            self.from_a.as_ref()
        } else if *from == key.1 {
            self.from_b.as_ref()
        } else {
            None
        }
    }

    /// Whether the end `from` of `key` may message the other.
    pub fn lets(&self, key: &Key, from: &Target) -> bool {
        self.way(key, from).is_some()
    }

    /// Lets the end `from` of `key` message the other as `way` says, or not
    /// at all.
    pub fn set(&mut self, key: &Key, from: &Target, way: Option<Way>) {
        if *from == key.0 {
            self.from_a = way;
        } else if *from == key.1 {
            self.from_b = way;
        }
    }

    pub fn is_empty(&self) -> bool {
        self.from_a.is_none() && self.from_b.is_none()
    }

    fn ways_mut(&mut self) -> impl Iterator<Item = &mut Way> {
        self.from_a.iter_mut().chain(self.from_b.iter_mut())
    }
}

/// How long each agent has the links with each project last, where it set
/// that; elsewhere [`Settings::default_period`].
pub type ProjectPeriods = HashMap<AgentId, HashMap<PathBuf, Period>>;

/// An agent, as needed to check which [`Target`]s include it.
pub struct Member {
    /// A [`Target::Agent`].
    pub agent: Target,
    pub group: Option<GroupId>,
}

impl Member {
    /// Every [`Target`] that includes this agent: itself, its group and its
    /// project.
    fn ends(&self) -> Vec<Target> {
        let project = self.agent.project();
        let mut ends = vec![self.agent.clone()];
        ends.extend(self.group.as_ref().map(|id| Target::Group {
            project: project.into(),
            id: id.clone(),
        }));
        ends.push(Target::Project {
            path: project.into(),
        });
        ends
    }
}

/// The links and project periods of the [`Store`], with a form's [`Edits`]
/// over them if there are any. Everything asked of either is answered
/// here.
#[derive(Clone, Copy)]
pub struct Links<'a> {
    store: &'a Store,
    edits: Option<&'a Edits>,
}

impl<'a> Links<'a> {
    pub fn link(self, key: &Key) -> Option<&'a Link> {
        match self.edits.and_then(|edits| edits.links.get(key)) {
            Some(edited) => edited.as_ref(),
            None => self.store.permissions.get(key),
        }
    }

    /// Every link, as edited.
    fn all(self) -> impl Iterator<Item = (&'a Key, &'a Link)> {
        let edited = self.edits.into_iter().flat_map(|edits| &edits.links);
        let kept = self.store.permissions.iter().filter(move |(key, _)| {
            !self
                .edits
                .is_some_and(|edits| edits.links.contains_key(*key))
        });
        edited
            .filter_map(|(key, link)| Some((key, link.as_ref()?)))
            .chain(kept)
    }

    pub fn default_period(self) -> Period {
        self.store.settings.default_period()
    }

    /// How long `agent` has the links with `project` last.
    pub fn project_period(self, agent: &str, project: &Path) -> Period {
        let edited = self
            .edits
            .and_then(|edits| edits.periods.get(&(agent.into(), project.into())));
        match edited {
            Some(edited) => *edited,
            None => self
                .store
                .project_periods
                .get(agent)
                .and_then(|periods| periods.get(project))
                .copied(),
        }
        .unwrap_or_else(|| self.default_period())
    }

    /// How long `way` lets `from` message `to`.
    fn period(self, way: &Way, from: &Target, to: &Target) -> Period {
        match (way.lasts, project_setting(way.lasts, from, to)) {
            (_, Some((agent, project))) => self.project_period(agent, project),
            (Lasts::For(period), None) => period,
            // Between two groups or projects: never stored.
            (Lasts::Project, None) => self.default_period(),
        }
    }

    /// Whether `way` still lets `from` message `to` at `now`.
    fn lives(self, way: &Way, from: &Target, to: &Target, now: u64) -> bool {
        self.period(way, from, to)
            .end(way.since)
            .is_none_or(|end| now < end)
    }

    /// How much `way` lets `from` message `to`, to compare: one message is
    /// least, then a period ending later, and always most.
    fn reach(self, way: &Way, from: &Target, to: &Target) -> (u8, u64) {
        let period = self.period(way, from, to);
        match period.end(way.since) {
            _ if period == Period::Once => (0, 0),
            Some(end) => (1, end),
            None => (2, 0),
        }
    }

    /// Whether `link` lets `from` message `to` at `now`: it goes that way
    /// and has not run out.
    fn lets(self, link: &Link, from: &Target, to: &Target, now: u64) -> bool {
        link.way(&Key::new(from, to), from)
            .is_some_and(|way| self.lives(way, from, to, now))
    }

    /// Whether `from` may message `to` by the link between the two.
    fn allows(self, from: &Target, to: &Target, now: u64) -> bool {
        self.link(&Key::new(from, to))
            .is_some_and(|link| self.lets(link, from, to, now))
    }

    /// The links by which `from` may message `to`, each with the end it
    /// goes from and for how long: see [`Self::permitted`].
    fn permitting(self, from: &Member, to: &Member, now: u64) -> Vec<(Key, Target, Period)> {
        let receivers = to.ends();
        let mut found = Vec::new();
        for sender in from.ends() {
            for receiver in &receivers {
                let key = Key::new(&sender, receiver);
                let Some(link) = self.link(&key) else {
                    continue;
                };
                let Some(way) = link.way(&key, &sender) else {
                    continue;
                };
                if self.lives(way, &sender, receiver, now) {
                    let period = self.period(way, &sender, receiver);
                    found.push((key, sender.clone(), period));
                }
            }
        }
        found
    }

    /// Whether `from` may message `to` without the user being asked: a
    /// link lets `from`, its group or its project message `to`, its group
    /// or its project.
    pub fn permitted(self, from: &Member, to: &Member, now: u64) -> bool {
        let receivers = to.ends();
        from.ends().iter().any(|sender| {
            receivers
                .iter()
                .any(|receiver| self.allows(sender, receiver, now))
        })
    }

    /// How `me` and `other` may message each other by every link, those
    /// on groups and projects too.
    pub fn between(self, me: &Member, other: &Member, now: u64) -> Option<Direction> {
        direction(
            self.permitted(me, other, now),
            self.permitted(other, me, now),
        )
    }

    /// How the agent `me` and `target` may message each other by the link
    /// between the two. One this form changed shows as changed even if it
    /// has run out, so that how long it lasts can still be set.
    pub fn picked(self, me: &Target, target: &Target, now: u64) -> Option<Direction> {
        let key = Key::new(me, target);
        let link = self.link(&key)?;
        if self
            .edits
            .is_some_and(|edits| edits.links.contains_key(&key))
        {
            return direction(link.lets(&key, me), link.lets(&key, target));
        }
        direction(
            self.lets(link, me, target, now),
            self.lets(link, target, me, now),
        )
    }

    /// How long the link between `me` and `target` lets each message the
    /// other, `me` first, the ways it is picked.
    pub fn lasts(self, me: &Target, target: &Target, now: u64) -> Option<[Option<Lasts>; 2]> {
        let picked = self.picked(me, target, now)?;
        let key = Key::new(me, target);
        let link = self.link(&key)?;
        let lasts = |from: &Target, on: bool| {
            on.then(|| link.way(&key, from).map(|way| way.lasts))
                .flatten()
        };
        Some([
            lasts(me, picked != Direction::From),
            lasts(target, picked != Direction::To),
        ])
    }

    /// Whether `link` lets either end message the other at `now`.
    fn live(self, key: &Key, link: &Link, now: u64) -> bool {
        let [a, b] = key.ends();
        self.lets(link, a, b, now) || self.lets(link, b, a, now)
    }
}

/// Whose project period a way lasting `lasts` takes from `from` to `to`, if
/// it takes one:
/// when it lasts as the project's, and always to or from a whole project.
/// It is the sending agent's for the receiver's project, or, sent by a
/// group or project, the receiving agent's for the sender's.
fn project_setting<'t>(
    lasts: Lasts,
    from: &'t Target,
    to: &'t Target,
) -> Option<(&'t str, &'t Path)> {
    let whole_project = [from, to]
        .into_iter()
        .any(|end| matches!(end, Target::Project { .. }));
    if lasts != Lasts::Project && !whole_project {
        return None;
    }
    match (from, to) {
        (Target::Agent { id, .. }, other) | (other, Target::Agent { id, .. }) => {
            Some((id, other.project()))
        }
        _ => None,
    }
}

fn direction(to: bool, from: bool) -> Option<Direction> {
    match (to, from) {
        (true, true) => Some(Direction::Both),
        (true, false) => Some(Direction::To),
        (false, true) => Some(Direction::From),
        (false, false) => None,
    }
}

/// A form's changes, kept apart from the [`Store`] until the form is saved
/// with [`Store::apply`]; [`Edits::over`] shows them over the store. Each
/// entry is one link or one project period, so that saving writes only
/// what the form changed.
#[derive(Debug, Default)]
pub struct Edits {
    /// `None` for a link removed.
    links: HashMap<Key, Option<Link>>,
    /// By agent and project; `None` for back to the default.
    periods: HashMap<(AgentId, PathBuf), Option<Period>>,
}

impl Edits {
    pub fn over<'a>(&'a self, store: &'a Store) -> Links<'a> {
        Links {
            store,
            edits: Some(self),
        }
    }

    /// An edit that leaves the link as the store has it is no edit: saving
    /// it would undo what another form saved meanwhile.
    fn set_link(&mut self, store: &Store, key: Key, link: Option<Link>) {
        if store.permissions.get(&key) == link.as_ref() {
            self.links.remove(&key);
        } else {
            self.links.insert(key, link);
        }
    }

    /// Sets the link between the agent `me` and `target` to let messages go
    /// `direction`, starting now, or removes it if it already does: both
    /// ways, whichever form picked either. A way it had keeps how long it
    /// lasts; one added lasts as the other way did.
    pub fn toggle(
        &mut self,
        store: &Store,
        me: &Target,
        target: &Target,
        direction: Direction,
        now: u64,
    ) {
        let links = self.over(store);
        let key = Key::new(me, target);
        let link = (links.picked(me, target, now) != Some(direction)).then(|| {
            let had = links.link(&key);
            let lasts_of = |end: &Target| {
                had.and_then(|link| link.way(&key, end))
                    .map(|way| way.lasts)
            };
            let other = lasts_of(me).or(lasts_of(target)).unwrap_or_default();
            let mut link = Link::default();
            for (end, on) in [
                (me, direction != Direction::From),
                (target, direction != Direction::To),
            ] {
                let lasts = lasts_of(end).unwrap_or(other);
                link.set(&key, end, on.then_some(Way { lasts, since: now }));
            }
            link
        });
        self.set_link(store, key, link);
    }

    /// Takes away the way of the link between `me` and `target` that goes
    /// from `from`, one of the two.
    pub fn remove_way(&mut self, store: &Store, me: &Target, target: &Target, from: &Target) {
        let key = Key::new(me, target);
        if let Some(link) = self.over(store).link(&key) {
            let mut link = link.clone();
            link.set(&key, from, None);
            self.set_link(store, key, (!link.is_empty()).then_some(link));
        }
    }

    /// Has each way of the link between `me` and `target` last `lasts`,
    /// starting now.
    pub fn set_lasts(
        &mut self,
        store: &Store,
        me: &Target,
        target: &Target,
        lasts: Lasts,
        now: u64,
    ) {
        let key = Key::new(me, target);
        if let Some(link) = self.over(store).link(&key) {
            let mut link = link.clone();
            for way in link.ways_mut() {
                *way = Way { lasts, since: now };
            }
            self.set_link(store, key, Some(link));
        }
    }

    /// Has `agent`'s links with `project` last `period`, starting now: the
    /// ways with the project itself, and those of `agent`'s, still allowed,
    /// that last as the project's.
    pub fn set_project_period(
        &mut self,
        store: &Store,
        agent: &AgentId,
        project: &Path,
        period: Period,
        now: u64,
    ) {
        let links = self.over(store);
        let restarted: Vec<(Key, Link)> = links
            .all()
            .filter_map(|(key, link)| {
                let [a, b] = key.ends();
                let mut restarted = link.clone();
                let mut any = false;
                for (from, to) in [(a, b), (b, a)] {
                    let Some(way) = link.way(key, from) else {
                        continue;
                    };
                    let ours =
                        project_setting(way.lasts, from, to) == Some((agent.as_str(), project));
                    if ours && links.lives(way, from, to, now) {
                        restarted.set(
                            key,
                            from,
                            Some(Way {
                                since: now,
                                ..way.clone()
                            }),
                        );
                        any = true;
                    }
                }
                any.then(|| (key.clone(), restarted))
            })
            .collect();
        let kept = store
            .project_periods
            .get(agent)
            .and_then(|periods| periods.get(project))
            .copied();
        let period = (period != links.default_period()).then_some(period);
        let key = (agent.clone(), project.to_path_buf());
        if kept == period {
            self.periods.remove(&key);
        } else {
            self.periods.insert(key, period);
        }
        for (key, link) in restarted {
            self.set_link(store, key, Some(link));
        }
    }
}

impl Store {
    pub fn links(&self) -> Links<'_> {
        Links {
            store: self,
            edits: None,
        }
    }

    /// Saves a form's `edits`. An edit with an end `exists` says is gone was
    /// made while that end was being removed, and is dropped.
    pub fn apply(&mut self, edits: &Edits, exists: impl Fn(&Target) -> bool) {
        for (key, link) in &edits.links {
            if !key.ends().into_iter().all(&exists) {
                continue;
            }
            match link {
                Some(link) => self.permissions.insert(key.clone(), link.clone()),
                None => self.permissions.remove(key),
            };
        }
        for ((agent, project), period) in &edits.periods {
            let ends = [
                Target::Agent {
                    id: agent.clone(),
                    project: project.clone(),
                },
                Target::Project {
                    path: project.clone(),
                },
            ];
            if !ends.iter().all(&exists) {
                continue;
            }
            let periods = self.project_periods.entry(agent.clone()).or_default();
            match period {
                Some(period) => periods.insert(project.clone(), *period),
                None => periods.remove(project),
            };
            if periods.is_empty() {
                self.project_periods.remove(agent);
            }
        }
    }

    /// Drops the links that no longer let either end message the other.
    fn prune(&mut self, now: u64) {
        let links = self.links();
        let dead: Vec<Key> = self
            .permissions
            .iter()
            .filter(|(key, link)| !links.live(key, link, now))
            .map(|(key, _)| key.clone())
            .collect();
        for key in dead {
            self.permissions.remove(&key);
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Store {
    pub settings: Settings,
    pub parents: HashMap<AgentId, Parent>,
    /// Who may message whom without the user being asked, across all
    /// agents and projects: one link per pair of ends.
    #[serde(with = "saved_links")]
    pub permissions: HashMap<Key, Link>,
    pub project_periods: ProjectPeriods,
}

/// Saves [`Store::permissions`] as a list, since JSON object keys can only
/// be strings.
mod saved_links {
    use super::{HashMap, Key, Lasts, Link, Target, Way};
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[derive(Serialize, Deserialize)]
    struct Entry {
        a: Target,
        b: Target,
        #[serde(flatten)]
        link: Link,
        /// As saved before each way lasted on its own: the ways, all
        /// lasting `lasts` from `since`.
        #[serde(default, skip_serializing)]
        ways: Option<OldWays>,
        #[serde(default, skip_serializing)]
        lasts: Lasts,
        #[serde(default, skip_serializing)]
        since: u64,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "snake_case")]
    enum OldWays {
        Both,
        From(Target),
    }

    impl Entry {
        fn link(self) -> (Key, Link) {
            let key = Key::new(&self.a, &self.b);
            let mut link = self.link;
            // Saved with the ends the other way round from the key.
            if key.0 != self.a {
                std::mem::swap(&mut link.from_a, &mut link.from_b);
            }
            let old = Way {
                lasts: self.lasts,
                since: self.since,
            };
            match self.ways {
                Some(OldWays::Both) => {
                    link.set(&key, &self.a, Some(old.clone()));
                    link.set(&key, &self.b, Some(old));
                }
                // From neither end, it lets nothing.
                Some(OldWays::From(sender)) if sender == self.a || sender == self.b => {
                    link.set(&key, &sender, Some(old));
                }
                Some(OldWays::From(_)) | None => {}
            }
            (key, link)
        }
    }

    pub fn serialize<S: Serializer>(links: &HashMap<Key, Link>, to: S) -> Result<S::Ok, S::Error> {
        to.collect_seq(links.iter().map(|(Key(a, b), link)| Entry {
            a: a.clone(),
            b: b.clone(),
            link: link.clone(),
            ways: None,
            lasts: Lasts::default(),
            since: 0,
        }))
    }

    /// Permissions saved in a format no longer read are dropped, with a
    /// note in the log; the rest of the store still loads.
    pub fn deserialize<'de, D: Deserializer<'de>>(from: D) -> Result<HashMap<Key, Link>, D::Error> {
        let value = serde_json::Value::deserialize(from)?;
        match serde_json::from_value::<Vec<Entry>>(value) {
            // What the form could not have made is dropped: a link without
            // an agent end, or that lets neither end message the other.
            Ok(entries) => Ok(entries
                .into_iter()
                .map(Entry::link)
                .filter(|(key, link)| {
                    let agent = |end: &&Target| matches!(end, Target::Agent { .. });
                    key.ends().iter().any(agent) && !link.is_empty()
                })
                .collect()),
            Err(error) => {
                crate::log::error(format!(
                    "collaboration: dropped the messaging permissions, saved in a form no \
                     longer read ({error})"
                ));
                Ok(HashMap::new())
            }
        }
    }
}

/// Appended to the name of a store file that could not be read, as it is
/// moved aside.
const UNREADABLE_SUFFIX: &str = ".unreadable";

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default()
}

impl Store {
    /// What was saved at `path`, or a fresh store when nothing was.
    ///
    /// A file that is there but cannot be read is moved aside, named with
    /// [`UNREADABLE_SUFFIX`], and said so in the log, rather than given up
    /// for a default: the first save would otherwise write the default over
    /// it, taking every grant and setting in it along.
    pub fn load(path: &Path) -> Self {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Self::default(),
            Err(error) => return Self::set_aside(path, &error.to_string()),
        };
        let mut store: Self = serde_json::from_str(&text)
            .unwrap_or_else(|error| Self::set_aside(path, &error.to_string()));
        store.prune(now());
        store
    }

    fn set_aside(path: &Path, why: &str) -> Self {
        let mut aside = path.as_os_str().to_os_string();
        aside.push(UNREADABLE_SUFFIX);
        let moved = std::fs::rename(path, &aside);
        crate::log::error(match moved {
            Ok(()) => format!(
                "collaboration: cannot read {} ({why}) — moved it to {} and started afresh",
                path.display(),
                Path::new(&aside).display()
            ),
            Err(error) => format!(
                "collaboration: cannot read {} ({why}), nor move it aside ({error})",
                path.display()
            ),
        });
        Self::default()
    }

    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        let text = serde_json::to_string_pretty(self)?;
        crate::fsutil::write_atomic(path, text.as_bytes(), None)
    }

    /// Has the link between the agent `from`, whose message the user
    /// allowed, and the agent `to` let messages go `direction`, seen from
    /// `from`, for `lasts`, starting now. A way that `direction` leaves out
    /// is kept as it is, and so is the way back where it already allows
    /// more. The message allowed is the first that goes from `from`: for
    /// one message that way, it is used up.
    pub fn allow(
        &mut self,
        from: &Target,
        to: &Target,
        direction: Direction,
        lasts: Lasts,
        now: u64,
    ) {
        let links = self.links();
        let key = Key::new(from, to);
        let mut link = Link::default();
        if let Some(had) = links.link(&key) {
            for (a, b) in [(from, to), (to, from)] {
                if links.lets(had, a, b, now) {
                    link.set(&key, a, had.way(&key, a).cloned());
                }
            }
        }
        let new = Way { lasts, since: now };
        if direction != Direction::From {
            link.set(&key, from, Some(new.clone()));
        }
        let allows_more = link
            .way(&key, to)
            .is_some_and(|back| links.reach(back, to, from) > links.reach(&new, to, from));
        if direction != Direction::To && !allows_more {
            link.set(&key, to, Some(new));
        }
        let once = link
            .way(&key, from)
            .is_some_and(|way| links.period(way, from, to) == Period::Once);
        if once {
            link.set(&key, from, None);
        }
        // Nothing is kept of a way that lasts no time.
        for (a, b) in [(from, to), (to, from)] {
            if !links.lets(&link, a, b, now) {
                link.set(&key, a, None);
            }
        }
        if link.is_empty() {
            self.permissions.remove(&key);
        } else {
            self.permissions.insert(key, link);
        }
    }

    /// Whether `from` may send `to` a message without the user being asked,
    /// as [`Links::permitted`]: `None` if not. A way that lets it for one
    /// message only is used up when no other lets it, and handed back for
    /// [`Used::give_back`] to undo should the message not arrive.
    pub fn take_permission(
        &mut self,
        from: &Member,
        to: &Member,
        now: u64,
    ) -> Option<Option<Used>> {
        let permitting = self.links().permitting(from, to, now);
        if permitting
            .iter()
            .any(|(_, _, period)| *period != Period::Once)
        {
            return Some(None);
        }
        let (key, sender, _) = permitting.into_iter().next()?;
        let before = self.permissions.get(&key)?.clone();
        let mut after = before.clone();
        after.set(&key, &sender, None);
        let after = (!after.is_empty()).then_some(after);
        match &after {
            Some(link) => self.permissions.insert(key.clone(), link.clone()),
            None => self.permissions.remove(&key),
        };
        Some(Some(Used { key, before, after }))
    }

    pub fn forget(&mut self, agent: &str) {
        self.parents.remove(agent);
        self.permissions
            .retain(|key, _| !key.ends().into_iter().any(|end| end.is_agent(agent)));
        self.project_periods.remove(agent);
    }

    /// Removes everything kept for the project at `path`, once it is
    /// removed: permissions with an end in it, and duration settings for
    /// it.
    pub fn forget_project(&mut self, path: &Path) {
        self.permissions
            .retain(|key, _| key.ends().into_iter().all(|end| end.project() != path));
        for periods in self.project_periods.values_mut() {
            periods.remove(path);
        }
        self.project_periods
            .retain(|_, periods| !periods.is_empty());
    }

    /// Removes the links with the sidebar group `group`, once it is removed.
    pub fn forget_group(&mut self, group: &str) {
        let is_group = |end: &Target| matches!(end, Target::Group { id, .. } if id == group);
        self.permissions
            .retain(|key, _| !key.ends().into_iter().any(is_group));
    }
}

/// A way for one message, used up by [`Store::take_permission`].
#[derive(Debug)]
pub struct Used {
    key: Key,
    before: Link,
    after: Option<Link>,
}

impl Used {
    /// Puts the link back as it was, unless it was changed since.
    pub fn give_back(self, store: &mut Store) {
        if store.permissions.get(&self.key) == self.after.as_ref() {
            store.permissions.insert(self.key, self.before);
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct LoggedMessage {
    pub at: u64,
    pub msg_id: String,
    pub from: AgentId,
    pub from_name: String,
    /// The project the sender is in. Empty in logs from before it was kept.
    #[serde(default)]
    pub from_project: String,
    pub to: AgentId,
    pub to_name: String,
    #[serde(default)]
    pub to_project: String,
    pub text: String,
    /// The `msg_id` this one answers, if it answers one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
    /// The user declined it: it never reached `to`, and is kept in the
    /// sender's log only.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub rejected: bool,
    #[serde(default, skip_serializing_if = "EntryKind::is_message")]
    pub kind: EntryKind,
}

/// What an entry in the log stands for.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EntryKind {
    /// A message from one agent to another.
    #[default]
    Message,
    /// A request for a new agent: `text` is the task, `to_project` where
    /// it was to work, and `to` empty — there is no agent to send it to.
    SpawnRequest,
}

impl EntryKind {
    fn is_message(&self) -> bool {
        *self == Self::Message
    }
}

/// Each agent's messages, in and out, one JSON object per line.
pub struct MessageLog {
    dir: PathBuf,
}

impl MessageLog {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    fn path(&self, agent: &str) -> PathBuf {
        self.dir.join(format!("{agent}.jsonl"))
    }

    pub fn append(&self, agent: &str, message: &LoggedMessage) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.path(agent))?;
        let mut line = serde_json::to_string(message).map_err(std::io::Error::other)?;
        line.push('\n');
        file.write_all(line.as_bytes())
    }

    pub fn read(&self, agent: &str) -> Vec<LoggedMessage> {
        let Ok(file) = std::fs::File::open(self.path(agent)) else {
            return Vec::new();
        };
        std::io::BufReader::new(file)
            .lines()
            .map_while(Result::ok)
            .filter_map(|line| serde_json::from_str(&line).ok())
            .collect()
    }

    /// Agents that have a log at all.
    pub fn agents(&self) -> Vec<AgentId> {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        entries
            .filter_map(|entry| {
                let name = entry.ok()?.file_name().into_string().ok()?;
                name.strip_suffix(".jsonl").map(str::to_string)
            })
            .collect()
    }

    pub fn remove(&self, agent: &str) {
        let _ = std::fs::remove_file(self.path(agent));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A store that will not parse is kept, beside a fresh one, so the
    /// permissions in it are still there to recover.
    #[test]
    fn an_unreadable_store_is_moved_aside_not_overwritten() {
        let dir = std::env::temp_dir().join(format!("harmonium-store-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.json");
        std::fs::write(&path, "{ not json").unwrap();
        assert_eq!(Store::load(&path), Store::default());
        assert!(!path.exists());
        let aside = dir.join(format!("state.json{UNREADABLE_SUFFIX}"));
        assert_eq!(std::fs::read_to_string(aside).unwrap(), "{ not json");
        assert_eq!(Store::load(&dir.join("missing.json")), Store::default());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Allowing a message leaves a link, which the agents' forms show,
    /// lasting as the setting says, the ways picked.
    #[test]
    fn allowing_a_message_lasts_as_the_setting_says() {
        let (a, b) = (member("a", "/p", None), member("b", "/q", None));
        for (direction, back) in [(Direction::Both, true), (Direction::To, false)] {
            let mut store = Store::default();
            store.allow(&a.agent, &b.agent, direction, Lasts::Project, 1000);
            assert_eq!(
                store.links().picked(&a.agent, &b.agent, 1000),
                Some(direction)
            );
            assert!(permitted(&store, &a, &b, 1000 + 23 * 3600));
            assert!(!permitted(&store, &a, &b, 1000 + 24 * 3600));
            assert_eq!(permitted(&store, &b, &a, 1000), back);
        }
    }

    /// Allowing sets the way from the sender as picked, and the way back
    /// too where it does not already allow more; each lasts on its own.
    #[test]
    fn allowing_keeps_the_way_back_where_it_allows_more() {
        let (a, b) = (agent("a", "/p"), agent("b", "/q"));
        let way = |lasts, since| Some(Way { lasts, since });
        let allowed = |back: Lasts, direction, lasts| {
            let mut store = Store::default();
            let_message(&mut store, b.clone(), a.clone(), back);
            store.allow(&a, &b, direction, lasts, 2000);
            let link = store.permissions[&Key::new(&a, &b)].clone();
            let key = Key::new(&a, &b);
            (link.way(&key, &a).cloned(), link.way(&key, &b).cloned())
        };
        let (once, always) = (Lasts::For(Period::Once), Lasts::For(Period::Always));
        // The one message from a is the one allowed.
        let kept = (None, way(hours(48), 1000));
        assert_eq!(allowed(hours(48), Direction::To, once), kept);
        assert_eq!(allowed(hours(48), Direction::Both, once), kept);
        let project = Lasts::Project;
        assert_eq!(
            allowed(hours(48), Direction::Both, project),
            (way(project, 2000), way(hours(48), 1000)),
            "48 hours from 1000 end after 24 from 2000"
        );
        assert_eq!(
            allowed(hours(48), Direction::Both, always),
            (way(always, 2000), way(always, 2000))
        );
        assert_eq!(
            allowed(hours(1), Direction::Both, project),
            (way(project, 2000), way(project, 2000))
        );
        assert_eq!(
            allowed(always, Direction::To, hours(1)),
            (way(hours(1), 2000), way(always, 1000)),
            "a way not picked is kept"
        );
    }

    /// One message allowed is the one sent: only the way back is kept.
    #[test]
    fn allowing_one_message_keeps_only_the_one_back() {
        let (a, b) = (agent("a", "/p"), agent("b", "/q"));
        let once = Lasts::For(Period::Once);
        let mut store = Store::default();
        store.allow(&a, &b, Direction::To, once, 1000);
        assert!(store.permissions.is_empty());
        store.allow(&a, &b, Direction::Both, once, 1000);
        let link = &store.permissions[&Key::new(&a, &b)];
        let key = Key::new(&a, &b);
        assert_eq!(link.way(&key, &a), None);
        assert_eq!(link.way(&key, &b).map(|way| way.lasts), Some(once));
    }

    fn member(id: &str, project: &str, group: Option<&str>) -> Member {
        Member {
            agent: agent(id, project),
            group: group.map(Into::into),
        }
    }

    fn agent(id: &str, project: &str) -> Target {
        Target::Agent {
            id: id.into(),
            project: project.into(),
        }
    }

    fn project(path: &str) -> Target {
        Target::Project { path: path.into() }
    }

    fn group(project: &str, id: &str) -> Target {
        Target::Group {
            project: project.into(),
            id: id.into(),
        }
    }

    fn hours(hours: u64) -> Lasts {
        Lasts::For(Period::Hours(hours))
    }

    /// Lets `from` message `to` in `store`, lasting `lasts` from 1000,
    /// keeping the way back.
    fn let_message(store: &mut Store, from: Target, to: Target, lasts: Lasts) {
        let key = Key::new(&from, &to);
        let way = Way { lasts, since: 1000 };
        let link = store.permissions.entry(key.clone()).or_default();
        link.set(&key, &from, Some(way));
    }

    fn permitted(store: &Store, from: &Member, to: &Member, now: u64) -> bool {
        store.links().permitted(from, to, now)
    }

    /// `me` toggles `target` as `direction` in a form, saved at once.
    fn toggle(store: &mut Store, me: &Target, target: &Target, direction: Direction, now: u64) {
        let mut edits = Edits::default();
        edits.toggle(store, me, target, direction, now);
        store.apply(&edits, |_| true);
    }

    #[test]
    fn a_pair_has_one_key_in_either_order() {
        let (a, b) = (agent("a", "/p"), project("/q"));
        assert_eq!(Key::new(&a, &b), Key::new(&b, &a));
    }

    #[test]
    fn a_permission_covers_its_target_one_way_or_both() {
        let mut store = Store::default();
        let (a, b, c) = (
            member("a", "/p", None),
            member("b", "/q", Some("g")),
            member("c", "/q", None),
        );
        let always = Lasts::For(Period::Always);
        let_message(&mut store, agent("a", "/p"), group("/q", "g"), always);
        assert!(permitted(&store, &a, &b, 1000));
        assert!(!permitted(&store, &b, &a, 1000), "only to");
        assert!(!permitted(&store, &a, &c, 1000), "not in the group");
        store.permissions.clear();
        let_message(&mut store, agent("a", "/p"), project("/q"), Lasts::Project);
        let_message(&mut store, project("/q"), agent("a", "/p"), Lasts::Project);
        assert!(permitted(&store, &a, &c, 1000));
        assert!(permitted(&store, &c, &a, 1000), "both ways");
        assert!(!permitted(&store, &b, &c, 1000), "between others");
        assert_eq!(store.permissions.len(), 1, "one link for the pair");
    }

    /// A project's links last a day unless the agent says otherwise, and so
    /// do those in it that take the project's; one of its own outlasts it.
    #[test]
    fn a_permission_lasts_as_its_own_or_its_projects_says() {
        let mut store = Store::default();
        let (a, b, c) = (
            member("a", "/p", None),
            member("b", "/q", None),
            member("c", "/q", None),
        );
        let_message(
            &mut store,
            agent("a", "/p"),
            agent("b", "/q"),
            Lasts::Project,
        );
        let_message(&mut store, agent("a", "/p"), agent("c", "/q"), hours(48));
        let day = 1000 + 24 * 3600;
        assert!(permitted(&store, &a, &b, day - 1));
        assert!(!permitted(&store, &a, &b, day), "the project's day is over");
        assert!(permitted(&store, &a, &c, day), "its own two days are not");
        store
            .project_periods
            .insert("a".into(), [("/q".into(), Period::Always)].into());
        assert!(
            permitted(&store, &a, &b, day * 10),
            "the project's now lasts"
        );
    }

    /// The setting that says how long allowing a message lasts is what a
    /// project's links last too, unless picked otherwise.
    #[test]
    fn a_projects_permissions_last_as_the_setting_says() {
        let mut store = Store::default();
        store.settings.ask_again_hours = 2;
        let (a, b) = (member("a", "/p", None), member("b", "/q", None));
        let_message(&mut store, agent("a", "/p"), project("/q"), Lasts::Project);
        assert!(permitted(&store, &a, &b, 1000 + 2 * 3600 - 1));
        assert!(!permitted(&store, &a, &b, 1000 + 2 * 3600));
        store.settings.ask_again_hours = 0;
        assert!(!permitted(&store, &a, &b, 1000), "0 asks every time");
    }

    /// Each way of a link lasting as its project's takes the sender's
    /// period for the receiver's project.
    #[test]
    fn each_way_lasts_as_its_senders_project() {
        let mut store = Store::default();
        let (a, b) = (member("a", "/p", None), member("b", "/q", None));
        let_message(
            &mut store,
            agent("a", "/p"),
            agent("b", "/q"),
            Lasts::Project,
        );
        let_message(
            &mut store,
            agent("b", "/q"),
            agent("a", "/p"),
            Lasts::Project,
        );
        store
            .project_periods
            .insert("a".into(), [("/q".into(), Period::Always)].into());
        let later = 1000 + 48 * 3600;
        assert!(permitted(&store, &a, &b, later), "a's for /q: always");
        assert!(!permitted(&store, &b, &a, later), "b's for /p: the default");
    }

    /// Both ways between two agents is one link, which the forms of both
    /// show and change, and either can take back whole.
    #[test]
    fn both_ways_is_one_link_either_agent_edits() {
        let (a, b) = (agent("a", "/p"), agent("b", "/q"));
        let (ma, mb) = (member("a", "/p", None), member("b", "/q", None));
        let mut store = Store::default();
        toggle(&mut store, &a, &b, Direction::Both, 1000);
        let links = store.links();
        assert_eq!(
            links.picked(&b, &a, 1000),
            Some(Direction::Both),
            "b's form"
        );

        let mut edits = Edits::default();
        edits.set_lasts(&store, &b, &a, Lasts::For(Period::Always), 2000);
        store.apply(&edits, |_| true);
        assert_eq!(store.permissions.len(), 1, "one link");

        // ← in b's form: only a may message b now.
        toggle(&mut store, &b, &a, Direction::From, 2000);
        assert!(permitted(&store, &ma, &mb, 2000));
        assert!(!permitted(&store, &mb, &ma, 2000));
        assert_eq!(store.links().picked(&a, &b, 2000), Some(Direction::To));
        toggle(&mut store, &b, &a, Direction::From, 2000);
        assert!(store.permissions.is_empty(), "taken back from b's form");
    }

    /// A link changed from the other side starts afresh, rather than
    /// keeping a clock it may have run out under.
    #[test]
    fn a_changed_link_starts_afresh() {
        let (a, b) = (agent("a", "/p"), agent("b", "/q"));
        let mut store = Store::default();
        toggle(&mut store, &a, &b, Direction::To, 1000);
        let week = 1000 + 7 * 24 * 3600;
        toggle(&mut store, &b, &a, Direction::Both, week);
        assert_eq!(store.links().picked(&b, &a, week), Some(Direction::Both));
    }

    /// Edits show over the store, change nothing in it until applied, and
    /// applying writes only what they changed.
    #[test]
    fn edits_show_over_the_store_and_apply_only_what_changed() {
        let (a, b, c) = (agent("a", "/p"), agent("b", "/p"), agent("c", "/p"));
        let mut store = Store::default();
        toggle(&mut store, &a, &b, Direction::To, 1000);
        let mut edits = Edits::default();
        edits.toggle(&store, &a, &c, Direction::Both, 1000);
        // Picked and taken back: no edit, so it cannot undo another form's.
        edits.toggle(&store, &a, &b, Direction::Both, 1000);
        edits.toggle(&store, &a, &b, Direction::Both, 1000);
        edits.toggle(&store, &a, &b, Direction::To, 1000);
        let shown = edits.over(&store).picked(&a, &c, 1000);
        assert_eq!(shown, Some(Direction::Both));
        assert_eq!(store.links().picked(&a, &c, 1000), None, "not applied yet");

        // Meanwhile b's form changes a↔b; a's edits do not touch it.
        toggle(&mut store, &b, &a, Direction::Both, 1000);
        store.apply(&edits, |_| true);
        assert_eq!(store.links().picked(&a, &b, 1000), Some(Direction::Both));
        assert_eq!(store.links().picked(&a, &c, 1000), Some(Direction::Both));
    }

    /// An edit naming what was removed while the form was open is dropped,
    /// a link and a project period alike.
    #[test]
    fn edits_to_what_is_gone_are_dropped() {
        let (a, c) = (agent("a", "/p"), agent("c", "/p"));
        let mut store = Store::default();
        let mut edits = Edits::default();
        edits.toggle(&store, &a, &c, Direction::To, 1000);
        edits.set_project_period(&store, &"a".into(), Path::new("/q"), Period::Always, 1000);
        store.apply(&edits, |end| {
            !end.is_agent("c") && end.project() != Path::new("/q")
        });
        assert!(store.permissions.is_empty());
        assert!(store.project_periods.is_empty());
    }

    /// A link the form just picked shows even when it lasts no time, so that
    /// how long it lasts can be set.
    #[test]
    fn a_new_pick_shows_though_it_lasts_no_time() {
        let mut store = Store::default();
        store.settings.ask_again_hours = 0;
        let (a, b) = (agent("a", "/p"), agent("b", "/p"));
        let mut edits = Edits::default();
        edits.toggle(&store, &a, &b, Direction::To, 1000);
        let links = edits.over(&store);
        assert_eq!(links.picked(&a, &b, 1000), Some(Direction::To));
        assert_eq!(
            links.lasts(&a, &b, 1000),
            Some([Some(Lasts::Project), None])
        );
    }

    /// Removing the way back in a form keeps the way there, and changes
    /// nothing until the form is saved.
    #[test]
    fn removing_the_way_back_waits_for_the_save() {
        let mut store = Store::default();
        let (a, b) = (agent("a", "/p"), agent("b", "/q"));
        let_message(&mut store, a.clone(), b.clone(), hours(24));
        let_message(&mut store, b.clone(), a.clone(), Lasts::For(Period::Once));
        let mut edits = Edits::default();
        edits.remove_way(&store, &a, &b, &b);
        assert_eq!(edits.over(&store).picked(&a, &b, 1000), Some(Direction::To));
        assert_eq!(store.links().picked(&a, &b, 1000), Some(Direction::Both));
        store.apply(&edits, |_| true);
        assert_eq!(store.links().picked(&a, &b, 1000), Some(Direction::To));
        let mut edits = Edits::default();
        edits.remove_way(&store, &a, &b, &a);
        store.apply(&edits, |_| true);
        assert!(store.permissions.is_empty());
    }

    /// Changing a project's period restarts the links that take it, but
    /// not one that has run out.
    #[test]
    fn a_new_project_period_restarts_only_live_links() {
        let mut store = Store::default();
        let (a, b, c) = (agent("a", "/p"), agent("b", "/q"), agent("c", "/q"));
        let_message(&mut store, a.clone(), b.clone(), Lasts::Project);
        let_message(&mut store, a.clone(), c.clone(), Lasts::Project);
        let now = 2 * 24 * 3600;
        let way = Way {
            lasts: Lasts::Project,
            since: now - 3600,
        };
        let link = store.permissions.get_mut(&Key::new(&a, &b)).unwrap();
        link.set(&Key::new(&a, &b), &a, Some(way));
        let mut edits = Edits::default();
        edits.set_project_period(&store, &"a".into(), Path::new("/q"), Period::Hours(1), now);
        let links = edits.over(&store);
        assert_eq!(links.picked(&a, &b, now + 1800), Some(Direction::To));
        assert_eq!(links.picked(&a, &c, now), None, "ran out before");
    }

    /// How two agents may message each other counts links on groups and
    /// projects, and a form's unsaved picks too.
    #[test]
    fn between_counts_every_link_and_unsaved_picks() {
        let mut store = Store::default();
        let_message(&mut store, agent("a", "/p"), project("/q"), Lasts::Project);
        let_message(&mut store, project("/q"), agent("a", "/p"), Lasts::Project);
        let_message(&mut store, agent("c", "/p"), project("/q"), Lasts::Project);
        let_message(&mut store, project("/q"), agent("d", "/p"), Lasts::Project);
        let b = member("b", "/q", None);
        let between = |links: Links, id, now| links.between(&b, &member(id, "/p", None), now);
        assert_eq!(between(store.links(), "a", 1000), Some(Direction::Both));
        assert_eq!(between(store.links(), "d", 1000), Some(Direction::To));
        assert_eq!(between(store.links(), "c", 1000), Some(Direction::From));
        assert_eq!(
            between(store.links(), "a", 1000 + 24 * 3600),
            None,
            "run out"
        );
        let mut edits = Edits::default();
        edits.toggle(
            &store,
            &agent("b", "/q"),
            &project("/p"),
            Direction::To,
            1000,
        );
        let unsaved = between(edits.over(&store), "c", 1000);
        assert_eq!(unsaved, Some(Direction::Both));
    }

    /// Permissions saved in an older format are dropped, and the rest of
    /// the store kept.
    #[test]
    fn permissions_in_an_old_form_are_dropped() {
        let old = serde_json::json!({
            "settings": {"ask_again_hours": 5},
            "permissions": {
                "a": {"picked": [{"target": {"kind": "agent", "id": "b", "project": "/q"},
                                   "direction": "both", "lasts": "project", "since": 1000}]}
            }
        });
        let store: Store = serde_json::from_value(old).unwrap();
        assert!(store.permissions.is_empty());
        assert_eq!(store.settings.ask_again_hours, 5);
    }

    #[test]
    fn permissions_read_back_as_saved() {
        let mut store = Store::default();
        let always = Lasts::For(Period::Always);
        let_message(&mut store, agent("a", "/p"), agent("b", "/q"), always);
        let_message(&mut store, project("/q"), agent("a", "/p"), Lasts::Project);
        store
            .project_periods
            .insert("a".into(), [("/q".into(), Period::Hours(3))].into());
        let text = serde_json::to_string(&store).unwrap();
        assert_eq!(serde_json::from_str::<Store>(&text).unwrap(), store);
    }

    /// What a form could not have made is dropped as the store is read, and
    /// what has run out too.
    #[test]
    fn a_read_store_keeps_only_sound_live_links() {
        let dir = std::env::temp_dir().join(format!("collab-store-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.json");
        // As saved before each way lasted on its own, and after.
        let old = |a: &Target, b: &Target, ways, since: u64| serde_json::json!({"a": a, "b": b, "ways": ways, "lasts": "project", "since": since});
        let (a, b, c) = (agent("a", "/p"), agent("b", "/p"), agent("c", "/p"));
        let both = serde_json::json!("both");
        let from_x = serde_json::json!({ "from": agent("x", "/p") });
        let way = serde_json::json!({ "lasts": "project", "since": now() });
        let entries = [
            old(&a, &b, both.clone(), now()),
            old(&a, &c, from_x, now()),
            old(&project("/p"), &project("/q"), both.clone(), now()),
            old(&a, &project("/q"), both, 0),
            serde_json::json!({ "a": c, "b": b, "from_b": way }),
            serde_json::json!({ "a": b, "b": project("/q"), "from_a": { "lasts": "project", "since": 0 } }),
        ];
        let saved = serde_json::json!({ "permissions": entries });
        std::fs::write(&path, saved.to_string()).unwrap();
        let store = Store::load(&path);
        let _ = std::fs::remove_dir_all(dir);
        let mut kept: Vec<&Key> = store.permissions.keys().collect();
        kept.sort_by_key(|key| key.ends()[0].clone());
        assert_eq!(kept, [&Key::new(&a, &b), &Key::new(&b, &c)]);
        let ab = &store.permissions[&Key::new(&a, &b)];
        assert!(ab.lets(&Key::new(&a, &b), &a) && ab.lets(&Key::new(&a, &b), &b));
        let bc = &store.permissions[&Key::new(&b, &c)];
        let key = Key::new(&b, &c);
        assert!(bc.lets(&key, &b) && !bc.lets(&key, &c));
    }

    #[test]
    fn forgetting_an_agent_drops_permissions_naming_it() {
        let mut store = Store::default();
        for (from, to) in [("a", "b"), ("c", "a"), ("c", "b")] {
            let (from, to) = (agent(from, "/p"), agent(to, "/p"));
            let_message(&mut store, from, to, Lasts::Project);
        }
        store.forget("a");
        assert_eq!(store.permissions.len(), 1);
        let (c, b) = (member("c", "/p", None), member("b", "/p", None));
        assert!(permitted(&store, &c, &b, 1000));
    }

    #[test]
    fn forgetting_a_project_drops_permissions_over_it_and_its_periods() {
        let mut store = Store::default();
        let_message(&mut store, agent("a", "/p"), project("/q"), Lasts::Project);
        let_message(
            &mut store,
            agent("a", "/p"),
            group("/q", "g"),
            Lasts::Project,
        );
        let_message(&mut store, agent("a", "/p"), project("/r"), Lasts::Project);
        let always = |path: &str| (PathBuf::from(path), Period::Always);
        store
            .project_periods
            .insert("a".into(), [always("/q"), always("/r")].into());
        store
            .project_periods
            .insert("b".into(), [always("/q")].into());
        store.forget_project(Path::new("/q"));
        let left: Vec<&Key> = store.permissions.keys().collect();
        assert_eq!(left, [&Key::new(&agent("a", "/p"), &project("/r"))]);
        let periods: ProjectPeriods = [("a".into(), [always("/r")].into())].into();
        assert_eq!(store.project_periods, periods);
    }

    #[test]
    fn forgetting_a_group_drops_permissions_over_it() {
        let mut store = Store::default();
        let_message(
            &mut store,
            agent("a", "/p"),
            group("/q", "g"),
            Lasts::Project,
        );
        let_message(
            &mut store,
            agent("a", "/p"),
            group("/q", "h"),
            Lasts::Project,
        );
        store.forget_group("g");
        let left: Vec<&Key> = store.permissions.keys().collect();
        assert_eq!(left, [&Key::new(&agent("a", "/p"), &group("/q", "h"))]);
    }

    /// A link for one message lets one message go each way it goes, and
    /// one that lasts lets more without using it up.
    #[test]
    fn a_link_for_one_message_is_used_up_each_way() {
        let mut store = Store::default();
        let (a, b) = (member("a", "/p", None), member("b", "/q", None));
        let once = Lasts::For(Period::Once);
        let_message(&mut store, a.agent.clone(), b.agent.clone(), once);
        let_message(&mut store, b.agent.clone(), a.agent.clone(), once);
        let used = store.take_permission(&a, &b, 1000).unwrap().unwrap();
        assert!(store.take_permission(&a, &b, 1000).is_none(), "used up");
        used.give_back(&mut store);
        assert!(store.take_permission(&a, &b, 1000).is_some(), "given back");
        assert!(
            store.take_permission(&b, &a, 1_000_000).is_some(),
            "b's way"
        );
        assert!(store.permissions.is_empty());

        let_message(&mut store, a.agent.clone(), b.agent.clone(), once);
        let_message(&mut store, a.agent.clone(), project("/q"), hours(1));
        assert!(matches!(store.take_permission(&a, &b, 1000), Some(None)));
        assert_eq!(store.permissions.len(), 2, "the lasting one let it");
    }

    #[test]
    fn allowing_where_links_last_one_message_keeps_none() {
        let mut store = Store::default();
        store
            .project_periods
            .insert("a".into(), [("/q".into(), Period::Once)].into());
        let (a, b) = (agent("a", "/p"), agent("b", "/q"));
        store.allow(&a, &b, Direction::To, Lasts::Project, 1000);
        assert!(store.permissions.is_empty());
    }

    #[test]
    fn zero_hours_asks_every_time() {
        let mut store = Store::default();
        store.settings.ask_again_hours = 0;
        let (a, b) = (agent("a", "/p"), agent("b", "/p"));
        store.allow(&a, &b, Direction::Both, Lasts::Project, 1000);
        assert!(store.permissions.is_empty());
    }

    #[test]
    fn forgetting_an_agent_drops_what_it_was_allowed_both_ways() {
        let mut store = Store::default();
        let (a, b, c) = (agent("a", "/p"), agent("b", "/p"), agent("c", "/p"));
        store.allow(&a, &b, Direction::To, hours(1), 1);
        store.allow(&b, &c, Direction::To, hours(1), 1);
        store.allow(&c, &a, Direction::To, hours(1), 1);
        store.forget("a");
        let left: Vec<&Key> = store.permissions.keys().collect();
        assert_eq!(left, [&Key::new(&b, &c)]);
    }

    #[test]
    fn the_log_reads_back_what_was_appended() {
        let dir = std::env::temp_dir().join(format!("collab-log-{}", uuid::Uuid::new_v4()));
        let log = MessageLog::new(dir.clone());
        let message = LoggedMessage {
            at: 1,
            msg_id: "m-1".into(),
            from: "a".into(),
            from_name: "A".into(),
            from_project: "p".into(),
            to: "b".into(),
            to_name: "B".into(),
            to_project: "q".into(),
            text: "hi".into(),
            reply_to: Some("m-0".into()),
            rejected: false,
            kind: EntryKind::Message,
        };
        log.append("a", &message).unwrap();
        assert_eq!(log.read("a"), vec![message]);
        assert_eq!(log.agents(), vec!["a".to_string()]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_line_from_before_rejections_were_logged_reads_as_delivered() {
        let line = r#"{"at":1,"msg_id":"m","from":"a","from_name":"A","to":"b","to_name":"B","text":"hi"}"#;
        let message: LoggedMessage = serde_json::from_str(line).unwrap();
        assert!(!message.rejected);
        assert_eq!(message.to_project, "");
        assert_eq!(message.reply_to, None);
        assert_eq!(message.kind, EntryKind::Message);
    }
}
