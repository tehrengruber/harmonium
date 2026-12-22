//! Reviewing an agent's changes and sending the comments to it.
//!
//! Built on [`crate::mcp`]: a review reaches the agent as a channel message,
//! and the agent asks about the states a review names through tools.

mod agent;
mod anchor;
mod diff;
mod file_tree;
mod message;
mod repo;
mod revert;
mod state;
mod store;
mod tools;
mod view;

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;

use gpui::{App, AppContext as _, Entity};

use crate::extension::{
    Activity, AgentTabKind, Extension, Host, TabLabel, TabView, WorkspaceEvent,
};
use crate::log;
use crate::mcp::Mcp;
use crate::state::AgentId;

use agent::{AgentReview, Shared};

/// The review tab's kind.
const TAB: &str = "review";

/// Every agent's review harmonium has needed in this run.
pub struct Reviews {
    shared: Rc<Shared>,
    agents: HashMap<AgentId, Entity<AgentReview>>,
    /// Where each agent works, and its project's checkout, kept for
    /// forgetting it: by the time it is removed, harmonium no longer knows.
    places: HashMap<AgentId, (PathBuf, PathBuf)>,
}

impl Reviews {
    fn review(&mut self, agent: &AgentId, cx: &mut App) -> Entity<AgentReview> {
        agent::entity(&mut self.agents, agent, &self.shared, cx)
    }

    fn heard(&mut self, event: &WorkspaceEvent, cx: &mut App) {
        match event {
            WorkspaceEvent::AgentAdded { agent } | WorkspaceEvent::AgentChanged { agent } => {
                self.remember(agent, cx);
            }
            WorkspaceEvent::ActivityChanged { agent, activity } => {
                if let Some(review) = self.agents.get(agent).cloned() {
                    review.update(cx, |review, cx| {
                        // Unanswered comments say what the agent is doing.
                        cx.notify();
                        // A turn ended: what it did is worth a look.
                        let ended = matches!(activity, Some(Activity::Done | Activity::Waiting));
                        if ended && review.active {
                            review.refresh(cx);
                        }
                    });
                }
            }
            WorkspaceEvent::ProjectRemoved { .. } | WorkspaceEvent::GroupRemoved { .. } => {}
            WorkspaceEvent::AgentRemoved { agent } => self.forget(agent, cx),
        }
    }

    fn remember(&mut self, agent: &AgentId, cx: &App) {
        if let Some(info) = self.shared.host.agent(agent, cx) {
            self.places
                .insert(agent.clone(), (info.workdir, info.project_path));
        }
    }

    fn forget(&mut self, agent: &AgentId, cx: &mut App) {
        self.agents.remove(agent);
        let (workdir, project) = self.places.remove(agent).unwrap_or_default();
        let (dir, agent) = (self.shared.dir.clone(), agent.clone());
        cx.background_spawn(async move {
            let places: Vec<&std::path::Path> = [&workdir, &project]
                .into_iter()
                .filter(|place| !place.as_os_str().is_empty())
                .map(PathBuf::as_path)
                .collect();
            if let Err(error) = store::forget(&dir, &agent, &places) {
                log::error(format!("review: cannot forget agent {agent}: {error:#}"));
            }
        })
        .detach();
    }
}

/// Install reviewing, on `mcp`.
pub fn install(host: &Host, mcp: &Mcp, cx: &mut App) {
    let reviews = new(host, mcp, store::dir(), cx);
    // The comment editor's: ctrl-enter adds to the review, this sends at
    // once. Text fields know no such key; elsewhere it is ctrl-enter.
    cx.bind_keys([gpui::KeyBinding::new(
        crate::platform::keys::SEND_NOW,
        gpui_component::input::Enter {
            secondary: true,
            shift: true,
        },
        Some("Input"),
    )]);
    // Search the whole diff, or the conversation. Outside a text field
    // only: those search themselves on it.
    cx.bind_keys([gpui::KeyBinding::new(
        crate::platform::keys::FIND,
        view::FindInDiff,
        Some(view::COMPARE_CONTEXT),
    )]);
    cx.bind_keys([gpui::KeyBinding::new(
        crate::platform::keys::FIND,
        view::FindInConversation,
        Some(view::CONVERSATION_CONTEXT),
    )]);
    // What is marked in the diff, copied from anywhere in the tab: the
    // diff's own binding is heard only while it holds the keyboard.
    cx.bind_keys([gpui::KeyBinding::new(
        crate::platform::keys::COPY,
        view::CopyMarked,
        Some(view::REVIEW_CONTEXT),
    )]);
    host.register_extension(ReviewExtension { reviews }, cx);
}

fn new(host: &Host, mcp: &Mcp, dir: PathBuf, cx: &mut App) -> Entity<Reviews> {
    let shared = Rc::new(Shared {
        host: host.clone(),
        mcp: mcp.clone(),
        dir,
        reviewers: RefCell::new(HashMap::new()),
    });
    let places = host
        .agents(cx)
        .into_iter()
        .map(|info| (info.id, (info.workdir, info.project_path)))
        .collect();
    let reviews = cx.new(|_| Reviews {
        shared,
        agents: HashMap::new(),
        places,
    });
    let hears = reviews.clone();
    host.subscribe(cx, move |event, cx| {
        hears.update(cx, |reviews, cx| reviews.heard(event, cx));
    })
    .detach();
    mcp.register(
        Rc::new(tools::ReviewTools {
            reviews: reviews.clone(),
        }),
        cx,
    );
    // Send follows whether the agent's session is there to receive.
    let host = host.clone();
    mcp.on_connections_changed(cx, move |cx| host.notify(cx))
        .detach();
    reviews
}

struct ReviewExtension {
    reviews: Entity<Reviews>,
}

impl Extension for ReviewExtension {
    fn agent_tab_kinds(&self) -> Vec<AgentTabKind> {
        let (labels, opens) = (self.reviews.clone(), self.reviews.clone());
        vec![AgentTabKind {
            id: TAB.into(),
            label: Box::new(move |agent, cx| {
                let (drafts, unseen) = labels
                    .read(cx)
                    .agents
                    .get(agent)
                    .and_then(|review| review.read(cx).review.as_ref())
                    .map_or((0, 0), |review| (review.drafts().count(), review.unseen()));
                Some(label(drafts, unseen))
            }),
            open: Box::new(move |agent, window, cx| {
                let review = opens.update(cx, |reviews, cx| reviews.review(agent, cx));
                let mcp = opens.read(cx).shared.mcp.clone();
                let view = cx.new(|cx| view::ReviewTab::new(review.clone(), mcp, window, cx));
                // Harmonium is mid-update while it opens a tab; reading the
                // review asks it about the agent, so it waits until after.
                cx.defer(move |cx| review.update(cx, |review, cx| review.activate(cx)));
                TabView {
                    focus: Some(view.read(cx).focus.clone()),
                    view: view.into(),
                    edits: None,
                    // Its own find bars are bound to the key in the tab.
                    search: None,
                }
            }),
        }]
    }
}

/// The tab's label: the drafts as its count, and the agent's answers the
/// user has not seen as wanting attention.
fn label(drafts: usize, unseen: usize) -> TabLabel {
    TabLabel {
        title: "Review".into(),
        badge: (drafts > 0).then(|| u32::try_from(drafts).unwrap_or(u32::MAX)),
        attention: unseen > 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::protocol::AppMessage;
    use crate::mcp::tests::{record, response, Fixture as Server};
    use gpui::{TestAppContext, VisualTestContext};
    use repo::tests::{write, Repos};
    use serde_json::json;

    pub(super) struct Fixture {
        pub(super) server: Server,
        pub(super) reviews: Entity<Reviews>,
        pub(super) repos: Repos,
        dir: PathBuf,
    }

    /// Agent `a` working in a repository of its own, and `b` in none,
    /// reviewing on the server.
    pub(super) fn fixture(cx: &mut TestAppContext) -> (Fixture, &mut VisualTestContext) {
        let repos = Repos::new();
        let mut a = record("a");
        a.workdir = repos.clone.clone();
        let (server, cx) = Server::new(vec![a, record("b")], cx);
        let dir =
            crate::state::data_dir().join(format!("review-{}", uuid::Uuid::new_v4().simple()));
        let reviews = cx.update(|_, cx| {
            let host = Host::new(server.workspace.downgrade());
            let reviews = new(&host, &server.mcp, dir.clone(), cx);
            host.register_extension(
                ReviewExtension {
                    reviews: reviews.clone(),
                },
                cx,
            );
            // No GitHub in tests: who reviews is known up front.
            reviews
                .read(cx)
                .shared
                .reviewers
                .borrow_mut()
                .insert(PathBuf::from("/repos/p"), "Tester (@tester)".into());
            reviews
        });
        (
            Fixture {
                server,
                reviews,
                repos,
                dir,
            },
            cx,
        )
    }

    fn review(fixture: &Fixture, agent: &str, cx: &mut VisualTestContext) -> Entity<AgentReview> {
        cx.update(|_, cx| {
            fixture
                .reviews
                .update(cx, |reviews, cx| reviews.review(&agent.to_string(), cx))
        })
    }

    /// Open `agent`'s tab, as far as the review is concerned, and let it
    /// settle.
    pub(super) fn open(
        fixture: &Fixture,
        agent: &str,
        cx: &mut VisualTestContext,
    ) -> Entity<AgentReview> {
        let review = review(fixture, agent, cx);
        cx.update(|_, cx| review.update(cx, |review, cx| review.activate(cx)));
        cx.run_until_parked();
        review
    }

    fn hear(fixture: &Fixture, event: WorkspaceEvent, cx: &mut VisualTestContext) {
        cx.update(|_, cx| {
            fixture
                .reviews
                .update(cx, |reviews, cx| reviews.heard(&event, cx))
        });
        cx.run_until_parked();
    }

    fn current(review: &Entity<AgentReview>, cx: &mut VisualTestContext) -> Option<u32> {
        review.read_with(cx, |review, _| {
            review
                .review
                .as_ref()
                .and_then(|r| r.current)
                .map(|id| id.0)
        })
    }

    /// A revert asked for while nothing is compared is answered where it is
    /// asked, and not kept: kept, it would fire at whatever the next capture
    /// happened to show, long after the click that confirmed it.
    #[gpui::test]
    fn a_revert_asked_with_nothing_compared_is_not_kept(cx: &mut TestAppContext) {
        use crate::review::revert::What;

        let (fixture, cx) = fixture(cx);
        write(&fixture.repos.clone, "lib.rs", "one\nTWO\nthree\n");
        let held = || std::fs::read_to_string(fixture.repos.clone.join("lib.rs")).unwrap();
        let review = review(&fixture, "a", cx);
        cx.update(|_, cx| {
            review.update(cx, |review, cx| {
                review.revert(
                    What::File {
                        path: "lib.rs".into(),
                    },
                    cx,
                )
            })
        });
        review.read_with(cx, |review, _| {
            assert_eq!(
                review.error.as_deref(),
                Some(agent::NOTHING_COMPARED),
                "refused as it was asked"
            );
            assert!(review.reverted().is_none());
        });
        assert_eq!(held(), "one\nTWO\nthree\n", "nothing written");

        // The tab opened and compared, settled: the refused revert is not in
        // the queue to be carried out now.
        cx.update(|_, cx| review.update(cx, |review, cx| review.activate(cx)));
        cx.run_until_parked();
        review.read_with(cx, |review, _| {
            assert!(review.shown.is_some(), "a comparison to revert against")
        });
        assert_eq!(held(), "one\nTWO\nthree\n", "still nothing written");
    }

    #[gpui::test]
    fn opening_the_tab_starts_the_review_and_shows_the_change(cx: &mut TestAppContext) {
        let (fixture, cx) = fixture(cx);
        write(&fixture.repos.clone, "lib.rs", "one\nTWO\nthree\n");
        let review = open(&fixture, "a", cx);
        review.read_with(cx, |review, _| {
            assert_eq!(review.error, None);
            let shown = review.shown.as_ref().expect("a comparison");
            assert!(
                shown.diff.patch.contains("-two\n+TWO\n"),
                "{}",
                shown.diff.patch
            );
        });
        assert!(store::load(&fixture.dir, "a").unwrap().is_some(), "saved");
    }

    #[gpui::test]
    fn a_turn_ending_refreshes_only_reviews_shown_in_a_tab(cx: &mut TestAppContext) {
        let (fixture, cx) = fixture(cx);
        let shown = open(&fixture, "a", cx);
        let before = current(&shown, cx);
        write(&fixture.repos.clone, "lib.rs", "changed\n");
        let done = |agent: &str| WorkspaceEvent::ActivityChanged {
            agent: agent.into(),
            activity: Some(Activity::Done),
        };
        hear(
            &fixture,
            WorkspaceEvent::ActivityChanged {
                agent: "a".into(),
                activity: Some(Activity::Working),
            },
            cx,
        );
        assert_eq!(current(&shown, cx), before, "mid-turn");
        hear(&fixture, done("a"), cx);
        assert_ne!(current(&shown, cx), before, "the turn's work captured");

        let untouched = review(&fixture, "b", cx);
        hear(&fixture, done("b"), cx);
        untouched.read_with(cx, |review, _| {
            assert!(
                review.review.is_none() && !review.busy,
                "nothing done for b"
            );
        });
    }

    #[gpui::test]
    fn an_agent_without_a_review_is_told_so(cx: &mut TestAppContext) {
        let (fixture, cx) = fixture(cx);
        let b = fixture.server.connect(1, "b", "t-b", cx);
        fixture.server.call(1, 7, "review_states", json!({}), cx);
        cx.run_until_parked();
        assert_eq!(response(&b), (7, Err("you have no review yet".into())));
        fixture.server.call(1, 8, "review_file", json!({}), cx);
        cx.run_until_parked();
        let (id, answer) = response(&b);
        assert_eq!(id, 8);
        assert!(answer.unwrap_err().contains("`state` is missing"));
    }

    #[gpui::test]
    fn the_agent_asks_about_its_states_and_its_code_now(cx: &mut TestAppContext) {
        let (fixture, cx) = fixture(cx);
        write(&fixture.repos.clone, "lib.rs", "one\nTWO\nthree\n");
        let review = open(&fixture, "a", cx);
        let first = current(&review, cx).expect("captured");
        let a = fixture.server.connect(1, "a", "t-a", cx);

        fixture.server.call(1, 1, "review_states", json!({}), cx);
        cx.run_until_parked();
        let (_, states) = response(&a);
        let states = states.unwrap();
        assert!(states["states"]
            .as_array()
            .unwrap()
            .iter()
            .any(|state| state["id"] == first));

        write(&fixture.repos.clone, "lib.rs", "one\nTWO\nTHREE\n");
        fixture
            .server
            .call(1, 2, "review_diff", json!({ "from": first }), cx);
        cx.run_until_parked();
        let (_, diff) = response(&a);
        let diff = diff.unwrap();
        assert!(
            diff["patch"].as_str().unwrap().contains("-three\n+THREE\n"),
            "{diff}"
        );
        assert_eq!(
            Some(diff["to"].as_u64().unwrap() as u32),
            current(&review, cx),
            "the capture is the review's code now"
        );
    }

    #[gpui::test]
    fn a_review_is_sent_only_to_a_connected_agent_and_then_recorded(cx: &mut TestAppContext) {
        let (fixture, cx) = fixture(cx);
        write(&fixture.repos.clone, "lib.rs", "one\nTWO\nthree\n");
        let review = open(&fixture, "a", cx);
        let to = review.read_with(cx, |review, _| review.shown.as_ref().unwrap().to);
        let target = store::Target::Lines {
            state: to,
            side: store::Side::New,
            path: "lib.rs".into(),
            start: 2,
            end: 2,
            removed: None,
        };
        cx.update(|_, cx| {
            review.update(cx, |review, cx| {
                review.comment(target, "Why caps?".into(), None, cx)
            })
        });
        cx.run_until_parked();
        review.read_with(cx, |review, _| {
            let saved = review.review.as_ref().unwrap();
            assert_eq!(saved.drafts().count(), 1);
            let shown = review.shown.as_ref().unwrap();
            assert_eq!(
                shown.quotes[&saved.threads[0].id],
                ["TWO"],
                "quoted from the state"
            );
        });
        let blocked = cx.update(|_, cx| review.read(cx).cannot_send(cx));
        assert_eq!(blocked, Some("not connected"));

        let a = fixture.server.connect(1, "a", "t-a", cx);
        assert_eq!(cx.update(|_, cx| review.read(cx).cannot_send(cx)), None);
        cx.update(|_, cx| {
            review.update(cx, |review, cx| {
                review.send(store::Verdict::RequestChanges, String::new(), cx)
            })
        });
        cx.run_until_parked();
        let Ok(AppMessage::Message(message)) = a.try_recv() else {
            panic!("no review delivered");
        };
        assert_eq!(message.from, tools::FROM);
        assert_eq!(message.from_name, "Tester (@tester)");
        assert!(message.text.starts_with("# Review 1\n"), "{}", message.text);
        assert!(message.text.contains("Why caps?"));
        review.read_with(cx, |review, _| {
            let saved = review.review.as_ref().unwrap();
            assert!(!saved.has_drafts());
            assert_eq!(saved.reviews.len(), 1);
            assert_eq!(review.notice.as_deref(), Some("Review 1 sent."));
        });
        assert_eq!(
            store::load(&fixture.dir, "a")
                .unwrap()
                .unwrap()
                .reviews
                .len(),
            1,
            "saved"
        );
    }

    /// Call `tool` as the agent connected on `received`'s connection.
    fn tool_call(
        fixture: &Fixture,
        received: &std::sync::mpsc::Receiver<AppMessage>,
        id: u64,
        tool: &str,
        params: serde_json::Value,
        cx: &mut VisualTestContext,
    ) -> Result<serde_json::Value, String> {
        fixture.server.call(1, id, tool, params, cx);
        cx.run_until_parked();
        response(received).1
    }

    #[gpui::test]
    fn a_question_goes_at_once_and_the_agent_answers_and_resolves_in_its_thread(
        cx: &mut TestAppContext,
    ) {
        let (fixture, cx) = fixture(cx);
        write(&fixture.repos.clone, "lib.rs", "one\nTWO\nthree\n");
        let review = open(&fixture, "a", cx);
        let to = review.read_with(cx, |review, _| review.shown.as_ref().unwrap().to);
        let target = store::Target::Lines {
            state: to,
            side: store::Side::New,
            path: "lib.rs".into(),
            start: 2,
            end: 2,
            removed: None,
        };
        let a = fixture.server.connect(1, "a", "t-a", cx);
        cx.update(|_, cx| {
            review.update(cx, |review, cx| {
                review.ask(store::Asking::Target(target), "Why caps?".into(), None, cx)
            })
        });
        cx.run_until_parked();
        let Ok(AppMessage::Message(question)) = a.try_recv() else {
            panic!("no question delivered");
        };
        assert!(
            question.text.starts_with("# Comment in thread 1\n"),
            "{}",
            question.text
        );
        assert!(
            question.text.contains("```rust\nTWO\n```\n\nWhy caps?"),
            "{}",
            question.text
        );
        review.read_with(cx, |review, _| {
            let thread = &review.review.as_ref().unwrap().threads[0];
            assert!(
                thread.messages[0].sent_now,
                "sent, and part of the review being written"
            );
        });
        let asked = |cx: &mut VisualTestContext| {
            review.read_with(cx, |review, _| {
                review
                    .asked_while(Some(Activity::Working))
                    .get(&store::ThreadId(1))
                    .copied()
            })
        };
        assert_eq!(asked(cx), Some(agent::Asked::Working));

        assert!(tool_call(
            &fixture,
            &a,
            2,
            "reply_to_thread",
            json!({ "thread": 1, "text": "On purpose." }),
            cx
        )
        .is_ok());
        assert_eq!(asked(cx), None, "answered");
        assert!(tool_call(
            &fixture,
            &a,
            3,
            "reply_to_thread",
            json!({ "thread": 9, "text": "x" }),
            cx
        )
        .is_err());
        let threads = tool_call(&fixture, &a, 4, "review_threads", json!({}), cx).unwrap();
        assert_eq!(threads["threads"][0]["messages"][1]["text"], "On purpose.");
        assert_eq!(
            cx.update(|_, cx| review.read(cx).review.as_ref().unwrap().unseen()),
            1
        );
        assert!(tool_call(
            &fixture,
            &a,
            5,
            "resolve_thread",
            json!({ "thread": 1 }),
            cx
        )
        .is_ok());
        let open = tool_call(&fixture, &a, 6, "review_threads", json!({}), cx).unwrap();
        assert_eq!(open["threads"], json!([]), "resolved");
        assert!(
            store::load(&fixture.dir, "a").unwrap().unwrap().threads[0].resolved,
            "saved"
        );
    }

    #[gpui::test]
    fn a_question_to_an_agent_not_connected_is_not_asked(cx: &mut TestAppContext) {
        let (fixture, cx) = fixture(cx);
        write(&fixture.repos.clone, "lib.rs", "changed\n");
        let review = open(&fixture, "a", cx);
        assert_eq!(
            cx.update(|_, cx| review.read(cx).cannot_ask(cx)),
            Some("not connected")
        );
        cx.update(|_, cx| {
            review.update(cx, |review, cx| {
                review.ask(
                    store::Asking::Target(store::Target::Overall),
                    "Hm?".into(),
                    None,
                    cx,
                )
            })
        });
        cx.run_until_parked();
        review.read_with(cx, |review, _| {
            assert!(review.review.as_ref().unwrap().threads.is_empty());
            assert!(review.asked_while(None).is_empty());
        });
    }

    #[gpui::test]
    fn an_unanswered_question_says_what_the_agent_is_doing_however_many_turns_pass(
        cx: &mut TestAppContext,
    ) {
        let (fixture, cx) = fixture(cx);
        write(&fixture.repos.clone, "lib.rs", "changed\n");
        let review = open(&fixture, "a", cx);
        let a = fixture.server.connect(1, "a", "t-a", cx);
        cx.update(|_, cx| {
            review.update(cx, |review, cx| {
                review.ask(
                    store::Asking::Target(store::Target::Overall),
                    "Hm?".into(),
                    None,
                    cx,
                )
            })
        });
        let asked = |activity, cx: &mut VisualTestContext| {
            review.read_with(cx, |review, _| {
                review
                    .asked_while(activity)
                    .get(&store::ThreadId(1))
                    .copied()
            })
        };
        assert_eq!(asked(Some(Activity::Done), cx), Some(agent::Asked::Sending));
        cx.run_until_parked();
        use agent::Asked::{Unanswered, Waiting, Working};
        for (activity, shown) in [
            (Some(Activity::Working), Working),
            (Some(Activity::Waiting), Waiting),
            (Some(Activity::Done), Unanswered),
            (None, Unanswered),
            (Some(Activity::Working), Working),
        ] {
            assert_eq!(asked(activity, cx), Some(shown), "{activity:?}");
        }
        assert!(matches!(a.try_recv(), Ok(AppMessage::Message(_))));
        assert!(tool_call(
            &fixture,
            &a,
            2,
            "reply_to_thread",
            json!({ "thread": 1, "text": "Hm." }),
            cx
        )
        .is_ok());
        assert_eq!(asked(Some(Activity::Working), cx), None, "answered");
        assert_eq!(asked(None, cx), None, "answered");
    }

    #[gpui::test]
    fn a_removed_agent_takes_its_review_with_it(cx: &mut TestAppContext) {
        let (fixture, cx) = fixture(cx);
        write(&fixture.repos.clone, "lib.rs", "changed\n");
        open(&fixture, "a", cx);
        assert!(store::load(&fixture.dir, "a").unwrap().is_some());
        hear(
            &fixture,
            WorkspaceEvent::AgentRemoved { agent: "a".into() },
            cx,
        );
        assert!(store::load(&fixture.dir, "a").unwrap().is_none());
        let pins = repo::tests::run(&fixture.repos.clone, &["for-each-ref", state::REFS]);
        assert!(pins.trim().is_empty(), "{pins}");
        fixture
            .reviews
            .read_with(cx, |reviews, _| assert!(!reviews.agents.contains_key("a")));
    }
}
