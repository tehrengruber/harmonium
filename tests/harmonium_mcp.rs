//! Drives the real `harmonium-mcp` binary: MCP over its stdin/stdout, as
//! claude would, against a fake app on a Unix socket.

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(10);

/// A directory short enough for a socket path (sun_path is 108 bytes), which
/// a deep `$TMPDIR` is not always.
struct ShortDir(PathBuf);

impl ShortDir {
    fn new() -> Self {
        static N: AtomicUsize = AtomicUsize::new(0);
        let name = format!(
            "hm-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        );
        let base = std::env::temp_dir();
        let base = if base.as_os_str().len() < 60 {
            base
        } else {
            PathBuf::from("/tmp")
        };
        let dir = base.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        ShortDir(dir)
    }
    fn socket(&self) -> PathBuf {
        self.0.join("sock")
    }
}

impl Drop for ShortDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

type Responder = Box<dyn Fn(&Value) -> Value + Send>;

/// The app's end of the socket: records every line the client sends,
/// answers requests with `respond`, and can push lines of its own.
struct FakeApp {
    lines: Receiver<Value>,
    conn: Arc<Mutex<Option<UnixStream>>>,
}

impl FakeApp {
    fn start(socket: &Path, respond: Responder) -> Self {
        let listener = UnixListener::bind(socket).unwrap();
        let (tx, lines) = channel();
        let conn = Arc::new(Mutex::new(None));
        let shared = conn.clone();
        std::thread::spawn(move || {
            let Ok((stream, _)) = listener.accept() else {
                return;
            };
            *shared.lock().unwrap() = Some(stream.try_clone().unwrap());
            for line in BufReader::new(stream).lines() {
                let Ok(line) = line else { break };
                let value: Value = serde_json::from_str(&line).unwrap();
                if value["type"] == "request" {
                    let mut answer = respond(&value);
                    answer["type"] = "response".into();
                    answer["id"] = value["id"].clone();
                    send_line(&shared, &answer);
                }
                if tx.send(value).is_err() {
                    break;
                }
            }
        });
        FakeApp { lines, conn }
    }

    fn next_line(&self) -> Value {
        self.lines
            .recv_timeout(WAIT)
            .expect("a line from harmonium-mcp")
    }

    fn push(&self, value: Value) {
        send_line(&self.conn, &value);
    }
}

fn send_line(conn: &Mutex<Option<UnixStream>>, value: &Value) {
    let mut guard = conn.lock().unwrap();
    let stream = guard.as_mut().expect("connected");
    writeln!(stream, "{value}").unwrap();
}

/// The MCP client side: what claude does over the binary's stdio.
struct Mcp {
    child: Child,
    stdin: ChildStdin,
    messages: Receiver<Value>,
    /// Notifications read while waiting for something else.
    notifications: Vec<Value>,
    next_id: u64,
}

impl Mcp {
    fn spawn(socket: &Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_harmonium-mcp"))
            .args(["--agent", "agent-1", "--token", "secret-1", "--socket"])
            .arg(socket)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, messages): (Sender<Value>, _) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                let value = serde_json::from_str(&line)
                    .unwrap_or_else(|e| panic!("stdout must be JSON-RPC only: {e}: {line}"));
                if tx.send(value).is_err() {
                    break;
                }
            }
        });
        Mcp {
            child,
            stdin,
            messages,
            notifications: Vec::new(),
            next_id: 1,
        }
    }

    fn send(&mut self, value: Value) {
        writeln!(self.stdin, "{value}").unwrap();
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        let deadline = Instant::now() + WAIT;
        loop {
            let message = self
                .messages
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|_| panic!("no response to {method}"));
            if message["id"] == json!(id) {
                return message;
            }
            self.notifications.push(message);
        }
    }

    /// `initialize` only; `notifications/initialized` is sent separately so
    /// tests can act in between.
    fn initialize(&mut self) -> Value {
        let response = self.request(
            "initialize",
            json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": {"name": "test", "version": "0"}
            }),
        );
        response["result"].clone()
    }

    fn initialized(&mut self) {
        self.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
    }

    fn handshake(&mut self) -> Value {
        let result = self.initialize();
        self.initialized();
        result
    }

    fn call(&mut self, tool: &str, arguments: Value) -> Value {
        let response = self.request("tools/call", json!({"name": tool, "arguments": arguments}));
        response["result"].clone()
    }

    fn notification(&mut self, method: &str, timeout: Duration) -> Option<Value> {
        if let Some(at) = self
            .notifications
            .iter()
            .position(|n| n["method"] == method)
        {
            return Some(self.notifications.remove(at));
        }
        let deadline = Instant::now() + timeout;
        loop {
            match self
                .messages
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            {
                Ok(message) if message["method"] == method => return Some(message),
                Ok(message) => self.notifications.push(message),
                Err(RecvTimeoutError::Timeout) => return None,
                Err(RecvTimeoutError::Disconnected) => panic!("harmonium-mcp exited"),
            }
        }
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn text(result: &Value) -> &str {
    result["content"][0]["text"].as_str().unwrap_or_default()
}

fn is_error(result: &Value) -> bool {
    result["isError"] == json!(true)
}

fn answer_nothing() -> Responder {
    Box::new(|_| json!({"error": "unexpected request"}))
}

#[test]
fn says_hello_with_agent_and_token_then_ready_after_initialized() {
    let dir = ShortDir::new();
    let app = FakeApp::start(&dir.socket(), answer_nothing());
    let mut mcp = Mcp::spawn(&dir.socket());

    assert_eq!(
        app.next_line(),
        json!({"type": "hello", "agent": "agent-1", "token": "secret-1"})
    );
    mcp.initialize();
    assert!(
        app.lines.recv_timeout(Duration::from_millis(300)).is_err(),
        "nothing but the hello before claude has initialized"
    );
    mcp.initialized();
    assert_eq!(app.next_line(), json!({"type": "ready"}));
}

#[test]
fn declares_a_channel_and_lists_the_tools() {
    let dir = ShortDir::new();
    let _app = FakeApp::start(&dir.socket(), answer_nothing());
    let mut mcp = Mcp::spawn(&dir.socket());

    let init = mcp.handshake();
    assert_eq!(
        init["capabilities"]["experimental"]["claude/channel"],
        json!({})
    );
    assert_eq!(init["serverInfo"]["name"], "harmonium");
    assert!(init["instructions"]
        .as_str()
        .unwrap()
        .contains("send_message"));
    assert_ne!(init["protocolVersion"], "2026-07-28");

    let tools = mcp.request("tools/list", json!({}))["result"]["tools"].clone();
    let mut names: Vec<&str> = tools
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    names.sort();
    assert_eq!(
        names,
        [
            "list_agents",
            "list_projects",
            "send_message",
            "spawn_agent"
        ]
    );
    for tool in tools.as_array().unwrap() {
        assert_eq!(
            tool["_meta"]["anthropic/alwaysLoad"], true,
            "{}",
            tool["name"]
        );
    }
}

#[test]
fn refuses_the_protocol_revision_that_cannot_carry_channels() {
    let dir = ShortDir::new();
    let _app = FakeApp::start(&dir.socket(), answer_nothing());
    let mut mcp = Mcp::spawn(&dir.socket());

    // Claude Code's opening probe, verbatim apart from clientInfo.
    let probe = mcp.request(
        "server/discover",
        json!({"_meta": {
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientInfo": {"name": "test", "version": "0"},
            "io.modelcontextprotocol/clientCapabilities": {}
        }}),
    );
    assert!(probe.get("error").is_some(), "{probe}");
    // …after which the ordinary handshake still works.
    assert_eq!(mcp.handshake()["protocolVersion"], "2025-11-25");
}

#[test]
fn tool_calls_round_trip_through_the_app() {
    let dir = ShortDir::new();
    let app = FakeApp::start(
        &dir.socket(),
        Box::new(|request| match request["method"].as_str().unwrap() {
            "send_message" => json!({"result": {"msg_id": "m-9"}}),
            "list_agents" => json!({"result": {"agents": [
                {"id": "agent-2", "name": "fix-login", "project": "harmonium"}
            ]}}),
            "list_projects" => json!({"result": {"projects": [
                {"name": "harmonium", "path": "/src/harmonium", "default_branch": "main", "agent_count": 2}
            ]}}),
            "spawn_agent" => json!({"result": {"agent_id": "agent-3", "name": "add-tests"}}),
            other => json!({"error": format!("unknown method {other}")}),
        }),
    );
    let mut mcp = Mcp::spawn(&dir.socket());
    mcp.handshake();
    assert_eq!(app.next_line()["type"], "hello");
    assert_eq!(app.next_line()["type"], "ready");

    let sent = mcp.call(
        "send_message",
        json!({"to": "agent-2", "text": "done with the parser", "reply_to": "m-3"}),
    );
    assert!(!is_error(&sent), "{sent}");
    assert!(text(&sent).contains("m-9"));
    let request = app.next_line();
    assert_eq!(request["method"], "send_message");
    assert_eq!(
        request["params"],
        json!({"to": "agent-2", "text": "done with the parser", "reply_to": "m-3"})
    );

    let agents = mcp.call("list_agents", json!({"scope": "all"}));
    assert!(text(&agents).contains("fix-login"), "{agents}");
    assert_eq!(app.next_line()["params"], json!({"scope": "all"}));

    let projects = mcp.call("list_projects", json!({}));
    let listed: Value = serde_json::from_str(text(&projects)).unwrap();
    assert_eq!(listed["projects"][0]["default_branch"], "main");
    let request = app.next_line();
    assert_eq!(request["method"], "list_projects");
    assert!(request.get("params").is_none());

    let spawned = mcp.call(
        "spawn_agent",
        json!({"project": "harmonium", "task": "add tests", "workspace": "new_worktree"}),
    );
    assert!(text(&spawned).contains("agent-3"), "{spawned}");
    assert_eq!(
        app.next_line()["params"],
        json!({"project": "harmonium", "task": "add tests", "workspace": "new_worktree"})
    );
}

#[test]
fn a_declined_request_is_a_tool_error() {
    let dir = ShortDir::new();
    let _app = FakeApp::start(
        &dir.socket(),
        Box::new(|_| json!({"error": "declined by user"})),
    );
    let mut mcp = Mcp::spawn(&dir.socket());
    mcp.handshake();

    let spawned = mcp.call("spawn_agent", json!({"project": "harmonium", "task": "x"}));
    assert!(is_error(&spawned));
    assert_eq!(text(&spawned), "declined by user");

    let sent = mcp.call("send_message", json!({"to": "agent-2", "text": "hi"}));
    assert!(is_error(&sent));
    assert_eq!(text(&sent), "declined by user");
}

#[test]
fn bad_arguments_are_a_tool_error_without_asking_the_app() {
    let dir = ShortDir::new();
    let app = FakeApp::start(&dir.socket(), answer_nothing());
    let mut mcp = Mcp::spawn(&dir.socket());
    mcp.handshake();
    assert_eq!(app.next_line()["type"], "hello");
    assert_eq!(app.next_line()["type"], "ready");

    let result = mcp.call(
        "spawn_agent",
        json!({"project": "p", "task": "t", "workspace": "elsewhere"}),
    );
    assert!(is_error(&result));
    assert!(text(&result).contains("invalid arguments"), "{result}");
    assert!(app.lines.recv_timeout(Duration::from_millis(300)).is_err());
}

#[test]
fn a_pushed_message_becomes_a_channel_notification() {
    let dir = ShortDir::new();
    let app = FakeApp::start(&dir.socket(), answer_nothing());
    let mut mcp = Mcp::spawn(&dir.socket());
    mcp.handshake();
    assert_eq!(app.next_line()["type"], "hello");
    assert_eq!(app.next_line()["type"], "ready");

    app.push(
        json!({"type": "message", "msg_id": "m-4", "from": "agent-2",
                    "from_name": "fix-login", "text": "can you review?", "reply_to": "m-1",
                    "to_name": "api-refactor"}),
    );
    let notification = mcp
        .notification("notifications/claude/channel", WAIT)
        .expect("a channel notification");
    assert_eq!(
        notification["params"],
        json!({
            "content": "can you review?",
            "meta": {"from": "agent-2", "from_name": "fix-login", "msg_id": "m-4", "reply_to": "m-1",
                     "to_name": "api-refactor"}
        })
    );

    app.push(
        json!({"type": "message", "msg_id": "m-5", "from": "agent-2",
                    "from_name": "fix-login", "text": "ping"}),
    );
    let notification = mcp
        .notification("notifications/claude/channel", WAIT)
        .unwrap();
    assert_eq!(
        notification["params"]["meta"],
        json!({"from": "agent-2", "from_name": "fix-login", "msg_id": "m-5"})
    );
}

#[test]
fn a_message_pushed_before_initialized_waits_for_it() {
    let dir = ShortDir::new();
    let app = FakeApp::start(&dir.socket(), answer_nothing());
    let mut mcp = Mcp::spawn(&dir.socket());
    assert_eq!(app.next_line()["type"], "hello");

    app.push(
        json!({"type": "message", "msg_id": "m-1", "from": "agent-2",
                    "from_name": "fix-login", "text": "early"}),
    );
    mcp.initialize();
    assert!(
        mcp.notification("notifications/claude/channel", Duration::from_millis(500))
            .is_none(),
        "delivered before claude listens"
    );
    mcp.initialized();
    let notification = mcp
        .notification("notifications/claude/channel", WAIT)
        .expect("the early message, once initialized");
    assert_eq!(notification["params"]["content"], "early");
}

#[test]
fn an_unreachable_app_is_a_tool_error_not_a_crash() {
    let dir = ShortDir::new();
    let mut mcp = Mcp::spawn(&dir.socket());
    mcp.handshake();

    let result = mcp.call("list_agents", json!({}));
    assert!(is_error(&result));
    assert!(text(&result).contains("not reachable"), "{result}");

    // Still serving, and picks the app up once it appears.
    let app = FakeApp::start(
        &dir.socket(),
        Box::new(|_| json!({"result": {"projects": []}})),
    );
    assert_eq!(app.next_line()["type"], "hello");
    assert_eq!(app.next_line()["type"], "ready");
    let result = mcp.call("list_projects", json!({}));
    assert!(!is_error(&result), "{result}");
}
