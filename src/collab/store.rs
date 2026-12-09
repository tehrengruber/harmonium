//! What collaboration keeps between runs, in files of its own beside
//! harmonium's state rather than in it.

use std::collections::HashMap;
use std::io::{BufRead as _, Write as _};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::state::AgentId;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Settings {
    /// How long allowing one agent to message another lasts. 0 asks every
    /// time.
    pub ask_again_hours: u64,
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

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Grant {
    pub from: AgentId,
    pub to: AgentId,
    /// Seconds since the epoch.
    pub at: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Store {
    pub settings: Settings,
    pub grants: Vec<Grant>,
    pub parents: HashMap<AgentId, Parent>,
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
        serde_json::from_str(&text)
            .unwrap_or_else(|error| Self::set_aside(path, &error.to_string()))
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

    pub fn allowed(&self, from: &str, to: &str, now: u64) -> bool {
        let lasts = self.settings.ask_again_hours * 3600;
        self.grants
            .iter()
            .any(|grant| grant.from == from && grant.to == to && now < grant.at + lasts)
    }

    pub fn allow(&mut self, from: &str, to: &str, now: u64) {
        self.grants
            .retain(|grant| !(grant.from == from && grant.to == to));
        if self.settings.ask_again_hours > 0 {
            self.grants.push(Grant {
                from: from.into(),
                to: to.into(),
                at: now,
            });
        }
    }

    pub fn forget(&mut self, agent: &str) {
        self.grants
            .retain(|grant| grant.from != agent && grant.to != agent);
        self.parents.remove(agent);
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
    /// grants in it are still there to recover.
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

    #[test]
    fn a_grant_lasts_as_long_as_the_setting_says() {
        let mut store = Store::default();
        store.allow("a", "b", 1000);
        assert!(store.allowed("a", "b", 1000 + 23 * 3600));
        assert!(!store.allowed("a", "b", 1000 + 24 * 3600));
        assert!(!store.allowed("b", "a", 1000), "a grant is one way");
    }

    #[test]
    fn zero_hours_asks_every_time() {
        let mut store = Store::default();
        store.settings.ask_again_hours = 0;
        store.allow("a", "b", 1000);
        assert!(!store.allowed("a", "b", 1000));
    }

    #[test]
    fn forgetting_an_agent_drops_its_grants_both_ways() {
        let mut store = Store::default();
        store.allow("a", "b", 1);
        store.allow("b", "c", 1);
        store.allow("c", "a", 1);
        store.forget("a");
        assert_eq!(store.grants.len(), 1);
        assert_eq!(store.grants[0].from, "b");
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
