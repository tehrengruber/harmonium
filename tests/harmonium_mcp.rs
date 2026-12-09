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

/// What the fake app says the server is: three tools, one of which waits on
/// the user and one of which takes a file.
fn welcome() -> Value {
    json!({
        "type": "welcome",
        "instructions": "Use greet to greet.",
        "tools": [
            {"name": "greet", "description": "Greets.", "input_schema": {
                "type": "object", "properties": {"who": {"type": "string"}}, "required": ["who"]}},
            {"name": "list", "description": "Lists.", "input_schema": {"type": "object"},
             "waits_on_user": true},
            {"name": "show", "description": "Shows.", "input_schema": {
                "type": "object", "properties": {"path": {"type": "string"}}},
             "file_params": ["path"]}
        ]
    })
}

/// The app's end of the socket: records every line the client sends,
/// welcomes a hello, answers requests with `respond`, and can push lines of
/// its own.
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
                if value["type"] == "hello" {
                    send_line(&shared, &welcome());
                }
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
            // As claude starts it: in the agent's working directory.
            .current_dir(socket.parent().unwrap())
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
fn declares_a_channel_and_serves_the_apps_tools_and_instructions() {
    let dir = ShortDir::new();
    let _app = FakeApp::start(&dir.socket(), answer_nothing());
    let mut mcp = Mcp::spawn(&dir.socket());

    let init = mcp.handshake();
    assert_eq!(
        init["capabilities"]["experimental"]["claude/channel"],
        json!({})
    );
    assert_eq!(init["capabilities"]["tools"]["listChanged"], true);
    assert_eq!(init["serverInfo"]["name"], "harmonium");
    assert_eq!(init["instructions"], "Use greet to greet.");
    assert_ne!(init["protocolVersion"], "2026-07-28");

    let tools = mcp.request("tools/list", json!({}))["result"]["tools"].clone();
    let names: Vec<&str> = tools
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["greet", "list", "show"]);
    assert_eq!(tools[0]["inputSchema"]["required"], json!(["who"]));
    for tool in tools.as_array().unwrap() {
        assert_eq!(
            tool["_meta"]["anthropic/alwaysLoad"], true,
            "{}",
            tool["name"]
        );
    }
}

#[test]
fn tools_listed_before_the_app_is_up_are_updated_once_it_is() {
    let dir = ShortDir::new();
    let mut mcp = Mcp::spawn(&dir.socket());
    let init = mcp.handshake();
    assert!(init["instructions"]
        .as_str()
        .unwrap()
        .contains("not reachable"));
    let tools = mcp.request("tools/list", json!({}))["result"]["tools"].clone();
    assert_eq!(tools, json!([]));

    let app = FakeApp::start(&dir.socket(), answer_nothing());
    assert_eq!(app.next_line()["type"], "hello");
    mcp.notification("notifications/tools/list_changed", WAIT)
        .expect("claude told to list again");
    let tools = mcp.request("tools/list", json!({}))["result"]["tools"].clone();
    assert_eq!(tools.as_array().unwrap().len(), 3);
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
            "greet" => json!({"result": {"greeted": request["params"]["who"]}}),
            "list" => json!({"result": {"items": [1, 2]}}),
            other => json!({"error": format!("unknown method {other}")}),
        }),
    );
    let mut mcp = Mcp::spawn(&dir.socket());
    mcp.handshake();
    assert_eq!(app.next_line()["type"], "hello");
    assert_eq!(app.next_line()["type"], "ready");

    let greeted = mcp.call("greet", json!({"who": "agent-2"}));
    assert!(!is_error(&greeted), "{greeted}");
    let answer: Value = serde_json::from_str(text(&greeted)).unwrap();
    assert_eq!(answer, json!({"greeted": "agent-2"}));
    let request = app.next_line();
    assert_eq!(request["method"], "greet");
    assert_eq!(request["params"], json!({"who": "agent-2"}));

    let listed = mcp.call("list", json!({}));
    assert!(text(&listed).contains("items"), "{listed}");
    let request = app.next_line();
    assert_eq!(request["method"], "list");
    assert!(request.get("params").is_none(), "no arguments, no params");
}

/// The app is sent a file's contents, read here, never a path to open.
#[test]
fn a_file_argument_is_read_by_the_server_and_sent_as_its_contents() {
    let dir = ShortDir::new();
    std::fs::write(dir.0.join("shot.png"), b"pixels").unwrap();
    let app = FakeApp::start(&dir.socket(), Box::new(|_| json!({"result": "shown"})));
    let mut mcp = Mcp::spawn(&dir.socket());
    mcp.handshake();
    assert_eq!(app.next_line()["type"], "hello");
    assert_eq!(app.next_line()["type"], "ready");

    let shown = mcp.call("show", json!({"path": "shot.png"}));
    assert!(!is_error(&shown), "{shown}");
    let request = app.next_line();
    let path = dir.0.join("shot.png").canonicalize().unwrap();
    assert_eq!(
        request["params"],
        json!({"path": {"path": path.to_str().unwrap(), "content": "cGl4ZWxz"}})
    );

    // A file that cannot be read is the agent's error; the app is not asked.
    let missing = mcp.call("show", json!({"path": "missing.png"}));
    assert!(is_error(&missing));
    assert!(
        text(&missing).contains("cannot open missing.png"),
        "{missing}"
    );
    assert!(app.lines.recv_timeout(Duration::from_millis(300)).is_err());
}

#[test]
fn an_error_from_the_app_is_a_tool_error() {
    let dir = ShortDir::new();
    let _app = FakeApp::start(
        &dir.socket(),
        Box::new(|_| json!({"error": "declined by user"})),
    );
    let mut mcp = Mcp::spawn(&dir.socket());
    mcp.handshake();

    let result = mcp.call("list", json!({}));
    assert!(is_error(&result));
    assert_eq!(text(&result), "declined by user");
}

#[test]
fn a_tool_the_app_does_not_offer_is_an_error_without_asking_it() {
    let dir = ShortDir::new();
    let app = FakeApp::start(&dir.socket(), answer_nothing());
    let mut mcp = Mcp::spawn(&dir.socket());
    mcp.handshake();
    assert_eq!(app.next_line()["type"], "hello");
    assert_eq!(app.next_line()["type"], "ready");

    let result = mcp.call("spawn_agent", json!({"project": "p"}));
    assert!(is_error(&result));
    assert_eq!(text(&result), "unknown tool: spawn_agent");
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

    let result = mcp.call("list", json!({}));
    assert!(is_error(&result));
    assert!(text(&result).contains("not reachable"), "{result}");

    // Still serving, and picks the app up once it appears.
    let app = FakeApp::start(
        &dir.socket(),
        Box::new(|_| json!({"result": {"items": []}})),
    );
    assert_eq!(app.next_line()["type"], "hello");
    assert_eq!(app.next_line()["type"], "ready");
    let result = mcp.call("list", json!({}));
    assert!(!is_error(&result), "{result}");
}
