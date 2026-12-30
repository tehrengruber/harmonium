//! What an agent can ask about its own review over mcp: the states it
//! names, a file in one, the change between two, and a review again.
//!
//! States are named by id only. Every answer is worked out from the
//! caller's review and the states it keeps; nothing here waits on the UI.

use std::collections::BTreeSet;
use std::path::Path;

use anyhow::{bail, Context as _, Result};
use serde_json::{json, Value};

use super::diff::diff_paths;
use super::message::{compose, utc};
use super::state::{self, entry, tree_entries, Entry, State, StateId};
use super::store::{By, Review, ReviewId, Target, ThreadId};
use crate::mcp::protocol::Tool;

/// Who reviews is named so in the channel messages.
pub const FROM: &str = "user";

/// Bytes of a file looked at to tell text from binary, as git does.
const SNIFF: usize = 8000;

pub fn instructions() -> String {
    format!(
        "A message from=\"{FROM}\" is the user's: a review of your changes or a comment in one \
         of its threads. A review approves (you may commit), requests changes (make them, \
         uncommitted until approved) or only comments (answer, change nothing). Reply in every \
         thread you are sent a comment in, always with reply_to_thread: answer the comment, or \
         make the change it asks for and say what you did; unsure whether it asks for one, ask \
         there first. A lone comment, sent at once, is answered at once.\n\n\
         Threads are numbered and sit on lines, a file or the whole change. A review carries \
         only each thread's new messages; review_threads shows the open ones in full. Answer \
         with reply_to_thread and leave the thread open: resolving is the user's, as \
         resolve_thread takes a thread out of their comparison and only they can put it back. \
         The user reads answers only in the threads: don't repeat them in your output.\n\n\
         Reviews name versions of your code as states, by id. review_states lists states and \
         reviews; review_file reads a file at a state; review_diff compares two states, or one \
         with your code now (stat first on large changes); get_review shows a review again."
    )
}

pub fn tools() -> Vec<Tool> {
    let tool = |name: &str, description: &str, input_schema: Value, waits_on_user: bool| Tool {
        name: name.into(),
        description: description.into(),
        input_schema,
        waits_on_user,
        file_params: Vec::new(),
    };
    let id = |what: &str| json!({ "type": "integer", "minimum": 1, "description": what });
    vec![
        tool(
            "review_states",
            "List the states of your code your reviews name, newest last: id, when taken, the \
             commit HEAD was on, whether there were uncommitted changes, and what each is to the \
             review (the base, the current code, a review's from or to, written on by a comment). \
             Also lists the reviews sent: number, when, and the states each compared.",
            json!({ "type": "object", "properties": {} }),
            false,
        ),
        tool(
            "review_diff",
            "Compare two states as a git patch, or with `stat` as the files changed and their \
             line counts. Without `to`, compares with your code as it is now, which takes a \
             moment: it is captured as a new state first, whose id the answer gives. Paths whose \
             content a state did not keep (too large, not a regular file) are listed apart.",
            json!({
                "type": "object",
                "properties": {
                    "from": id("State id to compare from."),
                    "to": id("State id to compare with. Leave out for your code now."),
                    "paths": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Only these paths, from the repository root."
                    },
                    "stat": { "type": "boolean", "description": "Files and line counts instead of the patch." }
                },
                "required": ["from"]
            }),
            // Not the user: a capture may wait for a refresh, which can be
            // fetching, longer than an ordinary call is given.
            true,
        ),
        tool(
            "review_file",
            "Read a file as a state has it. Text comes with its line count, all of it or lines \
             start to end (from 1, inclusive). A symlink gives its target; a binary file, its \
             size; a file the state did not keep, why.",
            json!({
                "type": "object",
                "properties": {
                    "state": id("State id."),
                    "path": { "type": "string", "description": "Path from the repository root." },
                    "start": id("First line."),
                    "end": id("Last line.")
                },
                "required": ["state", "path"]
            }),
            false,
        ),
        tool(
            "get_review",
            "Show a review as it was sent to you.",
            json!({
                "type": "object",
                "properties": { "review": id("Review number.") },
                "required": ["review"]
            }),
            false,
        ),
        tool(
            "review_threads",
            "List the threads of your reviews that are open, each with where it is and every \
             message in it, the user's and yours. With `all`, the resolved ones too.",
            json!({
                "type": "object",
                "properties": {
                    "all": { "type": "boolean", "description": "Resolved threads too." }
                }
            }),
            false,
        ),
        tool(
            "reply_to_thread",
            "Answer in a thread: the user sees it at once.",
            json!({
                "type": "object",
                "properties": {
                    "thread": id("Thread number."),
                    "text": { "type": "string", "description": "Your answer." }
                },
                "required": ["thread", "text"]
            }),
            false,
        ),
        tool(
            "resolve_thread",
            "Resolve a thread the user has said is closed. It leaves their comparison, and \
             only they can reopen it.",
            json!({
                "type": "object",
                "properties": { "thread": id("Thread number.") },
                "required": ["thread"]
            }),
            false,
        ),
    ]
}

/// The tools as mcp serves them: each call goes to the caller's own review.
pub struct ReviewTools {
    pub reviews: gpui::Entity<super::Reviews>,
}

impl crate::mcp::Tools for ReviewTools {
    fn instructions(&self) -> String {
        instructions()
    }

    fn tools(&self) -> Vec<Tool> {
        tools()
    }

    fn call(&self, call: crate::mcp::Call, _window: &mut gpui::Window, cx: &mut gpui::App) {
        let request = match parse(&call.tool, &call.params) {
            Ok(request) => request,
            Err(error) => {
                let mcp = self.reviews.read(cx).shared.mcp.clone();
                mcp.answer::<Value>(call.reply, Err(format!("{error:#}")), cx);
                return;
            }
        };
        let review = self
            .reviews
            .update(cx, |reviews, cx| reviews.review(&call.caller.id, cx));
        review.update(cx, |review, cx| review.call(request, call.reply, cx));
    }
}

/// A call, its arguments checked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Request {
    States,
    Diff {
        from: StateId,
        /// `None`: the code as it is now, captured first.
        to: Option<StateId>,
        paths: Option<Vec<String>>,
        stat: bool,
    },
    File {
        state: StateId,
        path: String,
        start: Option<u32>,
        end: Option<u32>,
    },
    Review(ReviewId),
    Threads {
        all: bool,
    },
    Reply {
        thread: ThreadId,
        text: String,
    },
    Resolve(ThreadId),
}

impl Request {
    /// It needs the code captured first, as the review's current state.
    pub fn captures(&self) -> bool {
        matches!(self, Request::Diff { to: None, .. })
    }

    /// It changes the review, so it is answered where the review is kept.
    pub fn changes(&self) -> bool {
        matches!(self, Request::Reply { .. } | Request::Resolve(_))
    }
}

pub fn parse(tool: &str, params: &Value) -> Result<Request> {
    let number = |name: &str| -> Result<Option<u32>> {
        match params.get(name) {
            None | Some(Value::Null) => Ok(None),
            Some(value) => {
                let n = value
                    .as_u64()
                    .filter(|n| *n >= 1)
                    .and_then(|n| u32::try_from(n).ok())
                    .with_context(|| format!("`{name}` must be a whole number from 1"))?;
                Ok(Some(n))
            }
        }
    };
    let required = |name: &str| -> Result<u32> {
        number(name)?.with_context(|| format!("`{name}` is missing"))
    };
    Ok(match tool {
        "review_states" => Request::States,
        "review_diff" => Request::Diff {
            from: StateId(required("from")?),
            to: number("to")?.map(StateId),
            paths: match params.get("paths") {
                None | Some(Value::Null) => None,
                Some(paths) => Some(
                    serde_json::from_value(paths.clone())
                        .context("`paths` must be a list of paths")?,
                ),
            },
            stat: match params.get("stat") {
                None | Some(Value::Null) => false,
                Some(stat) => stat.as_bool().context("`stat` must be true or false")?,
            },
        },
        "review_file" => Request::File {
            state: StateId(required("state")?),
            path: params
                .get("path")
                .and_then(Value::as_str)
                .context("`path` is missing")?
                .to_string(),
            start: number("start")?,
            end: number("end")?,
        },
        "get_review" => Request::Review(ReviewId(required("review")?)),
        "review_threads" => Request::Threads {
            all: match params.get("all") {
                None | Some(Value::Null) => false,
                Some(all) => all.as_bool().context("`all` must be true or false")?,
            },
        },
        "reply_to_thread" => Request::Reply {
            thread: ThreadId(required("thread")?),
            text: params
                .get("text")
                .and_then(Value::as_str)
                .filter(|text| !text.trim().is_empty())
                .context("`text` is missing")?
                .to_string(),
        },
        "resolve_thread" => Request::Resolve(ThreadId(required("thread")?)),
        other => bail!("no tool {other}"),
    })
}

/// The answer to `request` about `review`, the review of `agent` working
/// in `workdir` as the call found it. One that [captures](Request::captures)
/// is given the state `captured` for it, and must be answered before the
/// next refresh begins: the states the capture left unnamed are still
/// there until then.
pub fn answer(
    request: &Request,
    review: &Review,
    captured: Option<StateId>,
    workdir: &Path,
    agent: &str,
) -> Result<Value> {
    let repo = super::repo::open(workdir)?;
    let states = state::states_dir(&repo, agent);
    let kept = review.kept();
    let load = |id: StateId| -> Result<State> {
        if !kept.contains(&id) && captured != Some(id) {
            bail!("there is no state {} in your review", id.0);
        }
        state::load(&states, id)?.with_context(|| format!("state {} is gone", id.0))
    };
    match request {
        Request::States => Ok(list(review, &states)),
        Request::Diff {
            from,
            to,
            paths,
            stat,
        } => {
            let to = match to {
                Some(to) => *to,
                None => captured.context("your code has not been captured")?,
            };
            let only: Option<BTreeSet<String>> =
                paths.as_ref().map(|p| p.iter().cloned().collect());
            let diff = diff_paths(&repo, &states, &load(*from)?, &load(to)?, only.as_ref())?;
            let mut answer = json!({
                "from": from.0,
                "to": to.0,
                "not_comparable": diff.not_comparable,
            });
            if *stat {
                answer["files"] = json!(diff.files);
            } else {
                answer["patch"] = json!(diff.patch);
            }
            Ok(answer)
        }
        Request::File {
            state,
            path,
            start,
            end,
        } => {
            let state = load(*state)?;
            let tree = tree_entries(&repo, &state.tree, &[path])?;
            let found = entry(&repo, &state, &states, tree.get(path.as_str()), path)?;
            file(&repo, &found, *start, *end)
        }
        Request::Review(id) => {
            let sent = review
                .review(*id)
                .with_context(|| format!("there is no review {}", id.0))?;
            Ok(json!({ "review": id.0, "text": compose(&repo, &states, review, sent)? }))
        }
        Request::Threads { all } => Ok(threads(review, *all)),
        Request::Reply { .. } | Request::Resolve(_) => {
            bail!("changes to the review are made where it is kept")
        }
    }
}

/// The threads the agent knows, open ones or `all`, with every message.
pub fn threads(review: &Review, all: bool) -> Value {
    let listed: Vec<Value> = review
        .threads
        .iter()
        .filter(|thread| thread.known_to_agent() && thread.shown() && (all || !thread.resolved))
        .map(|thread| {
            let messages: Vec<Value> = thread
                .messages
                .iter()
                .filter(|message| message.delivered() && message.deleted.is_none())
                .map(|message| {
                    let from = match (message.by, message.sent_now) {
                        (By::Agent, _) => "you".to_string(),
                        (By::Review(id), false) => format!("user, in review {}", id.0),
                        (By::Review(id), true) => format!("user, at once, in review {}", id.0),
                        _ => "user, at once".into(),
                    };
                    let mut said = json!({
                        "from": from,
                        "text": message.body,
                        "written": utc(message.written),
                    });
                    if let Some(suggestion) = &message.suggestion {
                        said["suggested_code"] = json!(suggestion);
                    }
                    said
                })
                .collect();
            json!({
                "thread": thread.id.0,
                "on": thread.target,
                "resolved": thread.resolved,
                "messages": messages,
            })
        })
        .collect();
    json!({ "threads": listed })
}

fn list(review: &Review, states: &Path) -> Value {
    let mut listed = Vec::new();
    for id in review.kept() {
        let Ok(Some(state)) = state::load(states, id) else {
            continue;
        };
        let mut roles = Vec::new();
        if let Some(base) = review
            .base
            .resolved
            .as_ref()
            .filter(|base| base.state == id)
        {
            roles.push(format!("base: {}", base.label));
        }
        if review.current == Some(id) {
            roles.push("current".into());
        }
        for sent in &review.reviews {
            if sent.from == id {
                roles.push(format!("review {} from", sent.id.0));
            }
            if sent.to == id {
                roles.push(format!("review {} to", sent.id.0));
            }
        }
        let commented = review.threads.iter().any(|thread| match &thread.target {
            Target::Lines { state, removed, .. } => {
                *state == id || removed.as_ref().is_some_and(|removed| removed.state == id)
            }
            _ => false,
        });
        if commented {
            roles.push("commented on".into());
        }
        listed.push(json!({
            "id": id.0,
            "taken": utc(state.taken),
            "commit": state.commit,
            "uncommitted": state.listed().next().is_some(),
            "roles": roles,
        }));
    }
    let reviews: Vec<Value> = review
        .reviews
        .iter()
        .map(|sent| {
            json!({
                "review": sent.id.0,
                "sent": utc(sent.sent),
                "from": sent.from.0,
                "to": sent.to.0,
                "comments": review.sent_in(sent.id).map(|(_, said)| said.len()).sum::<usize>(),
            })
        })
        .collect();
    json!({ "states": listed, "reviews": reviews })
}

fn file(
    repo: &git2::Repository,
    found: &Entry,
    start: Option<u32>,
    end: Option<u32>,
) -> Result<Value> {
    let bytes = match found {
        Entry::Absent => return Ok(json!({ "kind": "absent" })),
        Entry::Unknown(reason) => return Ok(json!({ "kind": "not_kept", "reason": reason })),
        Entry::Symlink(target) => return Ok(json!({ "kind": "symlink", "target": target })),
        Entry::File(_) => {
            super::diff::content(repo, found)?
                .context("a file without content")?
                .bytes
        }
    };
    if bytes[..bytes.len().min(SNIFF)].contains(&0) {
        return Ok(json!({ "kind": "binary", "bytes": bytes.len() }));
    }
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = text.lines().collect();
    let total = lines.len() as u32;
    let first = start.unwrap_or(1);
    let last = end.unwrap_or(total).min(total);
    if first > last.max(1) || (total > 0 && first > total) {
        bail!("the file has {total} lines");
    }
    let shown = if total == 0 {
        String::new()
    } else {
        let mut shown = lines[first as usize - 1..last as usize].join("\n");
        shown.push('\n');
        shown
    };
    Ok(json!({
        "kind": "text",
        "lines": total,
        "start": first,
        "end": last,
        "text": shown,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::review::repo::tests::{commit_all, no_pull_request, write, Repos};
    use crate::review::repo::Base;
    use crate::review::store::{self, Side};

    const AGENT: &str = "agent-1";

    /// A review whose base is HEAD and whose code changed `lib.rs`.
    fn reviewed(repos: &Repos) -> Review {
        let mut review = Review::default();
        review.set_base(Base::Head, false);
        write(&repos.clone, "lib.rs", "one\nTWO\nthree\n");
        let refreshed = store::refresh(
            &review,
            &repos.clone,
            AGENT,
            "main",
            &no_pull_request(),
            false,
        )
        .unwrap();
        review.apply(refreshed);
        review
    }

    fn ask(review: &Review, repos: &Repos, tool: &str, params: Value) -> Result<Value> {
        answer(&parse(tool, &params)?, review, None, &repos.clone, AGENT)
    }

    #[test]
    fn arguments_are_checked() {
        assert_eq!(parse("review_states", &json!({})).unwrap(), Request::States);
        assert_eq!(
            parse(
                "review_diff",
                &json!({ "from": 1, "paths": ["a"], "stat": true })
            )
            .unwrap(),
            Request::Diff {
                from: StateId(1),
                to: None,
                paths: Some(vec!["a".into()]),
                stat: true
            }
        );
        assert!(parse("review_diff", &json!({ "from": 1 }))
            .unwrap()
            .captures());
        assert!(!parse("review_diff", &json!({ "from": 1, "to": 2 }))
            .unwrap()
            .captures());
        assert!(parse("review_diff", &json!({})).is_err());
        assert!(parse("review_diff", &json!({ "from": 0 })).is_err());
        assert!(parse("review_diff", &json!({ "from": "base" })).is_err());
        assert!(parse("review_diff", &json!({ "from": 1, "paths": "a" })).is_err());
        assert!(parse("review_file", &json!({ "state": 1 })).is_err());
        assert!(parse("get_review", &json!({ "review": -1 })).is_err());
        assert!(parse("send_message", &json!({})).is_err());
        let names: Vec<String> = tools().into_iter().map(|tool| tool.name).collect();
        assert_eq!(
            names,
            [
                "review_states",
                "review_diff",
                "review_file",
                "get_review",
                "review_threads",
                "reply_to_thread",
                "resolve_thread"
            ]
        );
        assert_eq!(
            parse("reply_to_thread", &json!({ "thread": 2, "text": "done" })).unwrap(),
            Request::Reply {
                thread: ThreadId(2),
                text: "done".into()
            }
        );
        assert!(parse("reply_to_thread", &json!({ "thread": 2, "text": " " })).is_err());
        assert!(parse("resolve_thread", &json!({})).is_err());
    }

    #[test]
    fn the_states_are_listed_with_what_each_is_to_the_review() {
        let repos = Repos::new();
        let mut review = reviewed(&repos);
        review
            .comment(
                Target::Lines {
                    state: StateId(2),
                    side: Side::New,
                    path: "lib.rs".into(),
                    start: 2,
                    end: 2,
                    removed: None,
                },
                "caps",
                None,
                0,
            )
            .unwrap();
        let sent = review
            .prepare(
                "Till".into(),
                crate::review::store::Verdict::RequestChanges,
                String::new(),
                0,
            )
            .unwrap();
        review.record(sent).unwrap();
        let listed = ask(&review, &repos, "review_states", json!({})).unwrap();
        assert_eq!(listed["states"][0]["id"], 1);
        assert_eq!(
            listed["states"][0]["roles"],
            json!(["base: HEAD", "review 1 from"])
        );
        assert_eq!(listed["states"][0]["uncommitted"], false);
        assert_eq!(listed["states"][0]["commit"]["subject"], "start");
        assert_eq!(
            listed["states"][1]["roles"],
            json!(["current", "review 1 to", "commented on"])
        );
        assert_eq!(listed["states"][1]["uncommitted"], true);
        assert_eq!(
            listed["reviews"],
            json!([{ "review": 1, "sent": "1970-01-01 00:00 UTC", "from": 1, "to": 2, "comments": 1 }])
        );
    }

    #[test]
    fn two_states_are_compared_as_a_patch_or_a_stat_and_only_the_paths_asked_for() {
        let repos = Repos::new();
        write(&repos.clone, "other.rs", "x\n");
        commit_all(&repos.clone, "other");
        let mut review = Review::default();
        review.set_base(Base::Head, false);
        write(&repos.clone, "lib.rs", "one\nTWO\nthree\n");
        write(&repos.clone, "other.rs", "y\n");
        let refreshed = store::refresh(
            &review,
            &repos.clone,
            AGENT,
            "main",
            &no_pull_request(),
            false,
        )
        .unwrap();
        review.apply(refreshed);

        let patch = ask(
            &review,
            &repos,
            "review_diff",
            json!({ "from": 1, "to": 2 }),
        )
        .unwrap();
        let text = patch["patch"].as_str().unwrap();
        assert!(
            text.contains("-two\n+TWO\n") && text.contains("-x\n+y\n"),
            "{text}"
        );
        assert_eq!(patch["not_comparable"], json!([]));

        let stat = ask(
            &review,
            &repos,
            "review_diff",
            json!({ "from": 1, "to": 2, "stat": true, "paths": ["lib.rs"] }),
        )
        .unwrap();
        assert_eq!(
            stat["files"],
            json!([{ "path": "lib.rs", "added": 1, "removed": 1 }])
        );
        assert!(stat.get("patch").is_none());
    }

    #[test]
    fn a_diff_to_the_code_now_uses_the_state_captured_for_it() {
        let repos = Repos::new();
        let mut review = reviewed(&repos);
        write(&repos.clone, "lib.rs", "one\nTWO\nTHREE\n");
        // From the code as last captured, which the capture replaces.
        let request = parse("review_diff", &json!({ "from": 2 })).unwrap();
        assert!(request.captures());
        let captured = store::capture(&review, &repos.clone, AGENT).unwrap();
        let answer = answer(
            &request,
            &review,
            Some(captured.current),
            &repos.clone,
            AGENT,
        )
        .unwrap();
        review.apply(captured);
        assert_eq!(answer["to"], review.current.unwrap().0);
        assert_ne!(review.current, Some(StateId(2)));
        assert!(answer["patch"]
            .as_str()
            .unwrap()
            .contains("-three\n+THREE\n"));
        assert_eq!(review.base.resolved.as_ref().unwrap().state, StateId(1));
    }

    #[test]
    fn a_state_outside_the_review_is_refused() {
        let repos = Repos::new();
        let review = reviewed(&repos);
        // Stored, but not the review's.
        state::capture(
            &crate::review::repo::open(&repos.clone).unwrap(),
            AGENT,
            StateId(9),
            None,
        )
        .unwrap();
        let error = ask(
            &review,
            &repos,
            "review_file",
            json!({ "state": 9, "path": "lib.rs" }),
        )
        .unwrap_err();
        assert!(error.to_string().contains("no state 9"), "{error}");
        assert!(ask(&review, &repos, "get_review", json!({ "review": 1 })).is_err());
    }

    #[test]
    fn a_file_is_read_as_the_state_has_it() {
        let repos = Repos::new();
        std::os::unix::fs::symlink("lib.rs", repos.clone.join("link")).unwrap();
        std::fs::write(repos.clone.join("blob.bin"), b"a\0b").unwrap();
        let review = reviewed(&repos);
        let read = |state: u32, path: &str, range: Value| {
            let mut params = json!({ "state": state, "path": path });
            if let Value::Object(range) = range {
                params.as_object_mut().unwrap().extend(range);
            }
            ask(&review, &repos, "review_file", params)
        };
        assert_eq!(
            read(1, "lib.rs", json!(null)).unwrap(),
            json!({ "kind": "text", "lines": 3, "start": 1, "end": 3, "text": "one\ntwo\nthree\n" })
        );
        assert_eq!(
            read(2, "lib.rs", json!({ "start": 2, "end": 9 })).unwrap(),
            json!({ "kind": "text", "lines": 3, "start": 2, "end": 3, "text": "TWO\nthree\n" })
        );
        assert!(read(2, "lib.rs", json!({ "start": 4 })).is_err());
        assert_eq!(
            read(2, "link", json!(null)).unwrap(),
            json!({ "kind": "symlink", "target": "lib.rs" })
        );
        assert_eq!(
            read(1, "link", json!(null)).unwrap(),
            json!({ "kind": "absent" })
        );
        assert_eq!(
            read(2, "blob.bin", json!(null)).unwrap(),
            json!({ "kind": "binary", "bytes": 3 })
        );
    }

    #[test]
    fn a_review_is_shown_again() {
        let repos = Repos::new();
        let mut review = reviewed(&repos);
        review
            .comment(Target::Overall, "Looks good.", None, 0)
            .unwrap();
        let sent = review
            .prepare(
                "Till".into(),
                crate::review::store::Verdict::RequestChanges,
                String::new(),
                0,
            )
            .unwrap();
        review.record(sent).unwrap();
        let shown = ask(&review, &repos, "get_review", json!({ "review": 1 })).unwrap();
        let text = shown["text"].as_str().unwrap();
        assert!(text.starts_with("# Review 1\n\nFrom Till."), "{text}");
        assert!(
            text.ends_with("## Overall\n\nThread 1: Looks good.\n"),
            "{text}"
        );
    }

    #[test]
    fn the_instructions_name_every_tool() {
        let instructions = instructions();
        for tool in tools() {
            assert!(instructions.contains(&tool.name), "{}", tool.name);
        }
    }
}
