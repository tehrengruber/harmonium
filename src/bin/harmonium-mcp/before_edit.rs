//! `harmonium-mcp --before-edit [path]`: what an agent's hook runs before
//! one of its edit tools writes a file. It asks the app, which asks the
//! user if they have edits of that file not saved yet, and exits with the
//! answer: 0 to go ahead, 2 to leave the file alone, with why on stderr,
//! which claude and pi both show the model.
//!
//! Without a path it reads claude's hook input on stdin and takes the
//! file from the tool's `file_path` (or `notebook_path`).
//!
//! A hook must never stop an agent because harmonium is not there: when the
//! app cannot be reached, or does not know the question, the edit goes
//! ahead.

use crate::protocol::{AppMessage, ClientMessage, USER_TIMEOUT};
use serde_json::{json, Value};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

/// The method the app answers this with.
pub const METHOD: &str = "before_edit";

/// Exit status that has claude and pi leave the file alone.
const DENY: u8 = 2;

pub async fn run(agent: String, token: String, socket: PathBuf, path: Option<String>) -> ExitCode {
    let path = match path {
        Some(path) => Some(path),
        None => {
            let mut input = String::new();
            let _ = std::io::stdin().read_to_string(&mut input);
            hook_path(&input)
        }
    };
    let Some(path) = path else {
        return ExitCode::SUCCESS;
    };
    let workdir = std::env::current_dir().unwrap_or_default();
    let path = resolve(&path, &workdir);
    match ask(&socket, agent, token, &path).await {
        Some(Answer {
            allow: false,
            reason,
        }) => {
            eprintln!("{reason}");
            ExitCode::from(DENY)
        }
        _ => ExitCode::SUCCESS,
    }
}

struct Answer {
    allow: bool,
    reason: String,
}

/// The file claude's hook input names, if any.
fn hook_path(input: &str) -> Option<String> {
    let input: Value = serde_json::from_str(input).ok()?;
    let tool = input.get("tool_input")?;
    ["file_path", "notebook_path"]
        .iter()
        .find_map(|key| tool.get(key)?.as_str())
        .map(String::from)
}

/// `path` as the app names files: absolute and symlinks resolved, as far
/// as it exists.
fn resolve(path: &str, workdir: &Path) -> String {
    let absolute = workdir.join(path);
    let resolved = absolute.canonicalize().ok().or_else(|| {
        let parent = absolute.parent()?.canonicalize().ok()?;
        Some(parent.join(absolute.file_name()?))
    });
    resolved.unwrap_or(absolute).to_string_lossy().into_owned()
}

async fn ask(socket: &Path, agent: String, token: String, path: &str) -> Option<Answer> {
    let stream = tokio::time::timeout(Duration::from_secs(2), UnixStream::connect(socket))
        .await
        .ok()?
        .ok()?;
    let (read, mut write) = stream.into_split();
    let hello = ClientMessage::Hello {
        agent,
        token,
        files: false,
    };
    let request = ClientMessage::Request {
        id: 1,
        method: METHOD.into(),
        params: Some(json!({ "path": path })),
    };
    for line in [hello, request] {
        let line = serde_json::to_string(&line).ok()? + "\n";
        write.write_all(line.as_bytes()).await.ok()?;
    }
    let answer = async {
        let mut lines = BufReader::new(read).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if let Ok(AppMessage::Response { id: 1, result, .. }) = serde_json::from_str(&line) {
                // An error, an app that does not know the question: go ahead.
                let result = result?;
                return Some(Answer {
                    allow: result.get("allow")?.as_bool()?,
                    reason: result.get("reason")?.as_str().unwrap_or_default().into(),
                });
            }
        }
        None
    };
    tokio::time::timeout(USER_TIMEOUT, answer).await.ok()?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_file_is_taken_from_claudes_hook_input() {
        let edit = r#"{"hook_event_name":"PreToolUse","tool_name":"Edit","tool_input":{"file_path":"/w/a.md","old_string":"a"}}"#;
        assert_eq!(hook_path(edit).as_deref(), Some("/w/a.md"));
        let notebook = r#"{"tool_input":{"notebook_path":"n.ipynb"}}"#;
        assert_eq!(hook_path(notebook).as_deref(), Some("n.ipynb"));
        assert_eq!(hook_path(r#"{"tool_input":{"command":"ls"}}"#), None);
        assert_eq!(hook_path("not json"), None);
    }

    #[test]
    fn a_path_is_resolved_as_far_as_it_exists() {
        let dir = std::env::temp_dir()
            .join(format!("hm-before-{}", std::process::id()))
            .join("work");
        std::fs::create_dir_all(&dir).unwrap();
        let real = dir.canonicalize().unwrap();
        assert_eq!(
            resolve("new.md", &dir),
            real.join("new.md").to_str().unwrap()
        );
        std::fs::write(dir.join("a.md"), "").unwrap();
        assert_eq!(resolve("./a.md", &dir), real.join("a.md").to_str().unwrap());
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }

    /// Nothing listening: the edit goes ahead, quickly.
    #[tokio::test]
    async fn without_harmonium_the_edit_goes_ahead() {
        let socket = std::env::temp_dir().join("hm-before-no-such.sock");
        let started = std::time::Instant::now();
        assert!(ask(&socket, "a".into(), "t".into(), "/w/a.md")
            .await
            .is_none());
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}
