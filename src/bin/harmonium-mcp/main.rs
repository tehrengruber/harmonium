//! `harmonium-mcp`: the MCP server an agent's `claude` spawns to talk to the
//! harmonium app. Which tools it has is the app's to say.
//!
//! ```text
//! claude --mcp-config '{"mcpServers":{"harmonium":{"command":"harmonium-mcp",
//!          "args":["--agent","<id>","--token","<token>","--socket","<path>"]}}}' \
//!        --dangerously-load-development-channels server:harmonium
//! ```
//!
//! Run without flags, it takes the same three from the environment harmonium
//! gives the agent — `$HARMONIUM_TASK_AGENT_ID`, the token in the file at
//! `$HARMONIUM_MCP_TOKEN_FILE` and `$HARMONIUM_MCP_SOCKET` — so any agent's
//! MCP config can name it as nothing but a program to run.
//!
//! It speaks MCP over stdio to claude and the line protocol in [`protocol`]
//! over the Unix socket to the app. Messages the app pushes become claude
//! channel notifications, which put them in front of the model as
//! `<channel source="harmonium" …>` tags and wake an idle session.
//!
//! Nothing but MCP may be written to stdout; diagnostics go to stderr, which
//! claude keeps in its MCP log.

mod bridge;
mod files;
mod hooks;
// Shared with the app, which includes the same file; see its docs.
#[path = "../../mcp/protocol.rs"]
mod protocol;
mod server;

use rmcp::ServiceExt;
use std::path::PathBuf;
use std::process::ExitCode;

const USAGE: &str =
    "usage: harmonium-mcp [--agent <id>] [--token <token>] [--socket <path>] [--tools-only]
       harmonium-mcp --before-edit [<file>] [--agent <id>] [--token <token>] [--socket <path>]
       harmonium-mcp --unsaved-notice [--agent <id>] [--token <token>] [--socket <path>]
Each of the first three left out is taken from $HARMONIUM_TASK_AGENT_ID, the
file at $HARMONIUM_MCP_TOKEN_FILE and $HARMONIUM_MCP_SOCKET.
--tools-only: serve the tools, but take no messages for the agent, for a
client that does not show channel messages; something else takes them.
--before-edit: ask harmonium whether the agent may edit <file> (without one,
the file in claude's hook input on stdin), for a hook to run before an edit
tool: exits 2, saying why, when the user wants it left alone.
--unsaved-notice: print harmonium's note on the files the user has unsaved
edits of, for a hook to add to a turn as it starts; nothing when there are none.";

#[derive(Debug, PartialEq)]
struct Args {
    agent: String,
    token: String,
    socket: PathBuf,
    tools_only: bool,
}

/// The flags, and for each one left out what `var` holds.
fn parse_args(
    mut args: impl Iterator<Item = String>,
    var: impl Fn(&str) -> Option<String>,
) -> Result<Args, String> {
    let (mut agent, mut token, mut socket) = (None, None, None);
    let mut tools_only = false;
    while let Some(flag) = args.next() {
        let slot = match flag.as_str() {
            "--tools-only" => {
                tools_only = true;
                continue;
            }
            "--agent" => &mut agent,
            "--token" => &mut token,
            "--socket" => &mut socket,
            "-h" | "--help" => return Err(USAGE.into()),
            other => return Err(format!("unexpected argument `{other}`\n{USAGE}")),
        };
        *slot = Some(
            args.next()
                .ok_or_else(|| format!("{flag} needs a value\n{USAGE}"))?,
        );
    }
    let var = |name: &str| var(name).filter(|value| !value.is_empty());
    let missing = |name: &str| format!("missing --{name}\n{USAGE}");
    let token = match token {
        Some(token) => token,
        None => {
            let file = var("HARMONIUM_MCP_TOKEN_FILE").ok_or_else(|| missing("token"))?;
            std::fs::read_to_string(&file)
                .map_err(|e| format!("cannot read the token in {file}: {e}"))?
                .trim()
                .to_string()
        }
    };
    Ok(Args {
        agent: agent
            .or_else(|| var("HARMONIUM_TASK_AGENT_ID"))
            .ok_or_else(|| missing("agent"))?,
        token,
        socket: socket
            .or_else(|| var("HARMONIUM_MCP_SOCKET"))
            .ok_or_else(|| missing("socket"))?
            .into(),
        tools_only,
    })
}

fn main() -> ExitCode {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    // `--before-edit`, and the file after it unless a flag comes next.
    let before_edit = (args.first().map(String::as_str) == Some("--before-edit")).then(|| {
        args.remove(0);
        (args.first().is_some_and(|next| !next.starts_with("--"))).then(|| args.remove(0))
    });
    let unsaved_notice = args.first().map(String::as_str) == Some("--unsaved-notice");
    if unsaved_notice {
        args.remove(0);
    }
    let args = match parse_args(args.into_iter(), |name| std::env::var(name).ok()) {
        Ok(args) => args,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::from(2);
        }
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("harmonium-mcp: cannot start the runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    if let Some(path) = before_edit {
        return runtime.block_on(hooks::before_edit(
            args.agent,
            args.token,
            args.socket,
            path,
        ));
    }
    if unsaved_notice {
        return runtime.block_on(hooks::unsaved_notice(args.agent, args.token, args.socket));
    }
    match runtime.block_on(run(args)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("harmonium-mcp: {e}");
            ExitCode::FAILURE
        }
    }
}

async fn run(args: Args) -> Result<(), Box<dyn std::error::Error>> {
    let (bridge, mut inbox) = bridge::Bridge::start(args.socket, args.agent, args.token);
    let handler = server::HarmoniumServer::new(bridge, !args.tools_only);
    let service = handler.clone().serve(rmcp::transport::stdio()).await?;

    let peer = service.peer().clone();
    let following = handler.clone();
    let following_peer = peer.clone();
    tokio::spawn(async move { following.follow_tools(following_peer).await });
    tokio::spawn(async move {
        // Messages that arrive before claude is listening wait in the inbox.
        handler.wait_listening().await;
        while let Some(message) = inbox.recv().await {
            if let Err(e) = peer
                .send_notification(server::channel_notification(&message))
                .await
            {
                eprintln!(
                    "harmonium-mcp: could not deliver message {}: {e}",
                    message.msg_id
                );
                break;
            }
        }
    });

    service.waiting().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Args, String> {
        parse_args(args.iter().map(|s| s.to_string()), |_| None)
    }

    #[test]
    fn takes_the_three_flags_in_any_order() {
        let args = parse(&["--socket", "/s", "--agent", "a1", "--token", "t"]).unwrap();
        assert_eq!(
            args,
            Args {
                agent: "a1".into(),
                token: "t".into(),
                socket: "/s".into(),
                tools_only: false,
            }
        );
        let tools_only = parse(&[
            "--tools-only",
            "--agent",
            "a1",
            "--token",
            "t",
            "--socket",
            "/s",
        ]);
        assert!(tools_only.unwrap().tools_only);
    }

    #[test]
    fn refuses_missing_or_unknown_flags() {
        assert!(parse(&["--agent", "a1", "--token", "t"])
            .unwrap_err()
            .contains("--socket"));
        assert!(parse(&["--agent"]).unwrap_err().contains("needs a value"));
        assert!(parse(&["--agnet", "a1"])
            .unwrap_err()
            .contains("unexpected"));
    }

    #[test]
    fn takes_what_the_flags_leave_out_from_the_environment() {
        let dir = std::env::temp_dir().join(format!("harmonium-mcp-args-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a1.token");
        std::fs::write(&file, "t\n").unwrap();
        let file = file.to_string_lossy().into_owned();
        let env = |name: &str| match name {
            "HARMONIUM_TASK_AGENT_ID" => Some("a1".to_string()),
            "HARMONIUM_MCP_TOKEN_FILE" => Some(file.clone()),
            "HARMONIUM_MCP_SOCKET" => Some("/s".to_string()),
            _ => None,
        };
        let from_env = parse_args(std::iter::empty(), env).unwrap();
        assert_eq!(
            from_env,
            Args {
                agent: "a1".into(),
                token: "t".into(),
                socket: "/s".into(),
                tools_only: false,
            }
        );
        let flagged = ["--agent", "a2"].map(String::from).into_iter();
        assert_eq!(parse_args(flagged, env).unwrap().agent, "a2", "a flag wins");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            parse_args(std::iter::empty(), |_| Some(String::new()))
                .unwrap_err()
                .contains("--token"),
            "an empty variable is not a value"
        );
    }
}
