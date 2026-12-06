//! `harmonium-mcp`: the MCP server an agent's `claude` spawns to talk to the
//! harmonium app. Which tools it has is the app's to say.
//!
//! ```text
//! claude --mcp-config '{"mcpServers":{"harmonium":{"command":"harmonium-mcp",
//!          "args":["--agent","<id>","--token","<token>","--socket","<path>"]}}}' \
//!        --dangerously-load-development-channels server:harmonium
//! ```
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
// Shared with the app, which includes the same file; see its docs.
#[path = "../../mcp/protocol.rs"]
mod protocol;
mod server;

use rmcp::ServiceExt;
use std::path::PathBuf;
use std::process::ExitCode;

const USAGE: &str = "usage: harmonium-mcp --agent <id> --token <token> --socket <path>";

#[derive(Debug, PartialEq)]
struct Args {
    agent: String,
    token: String,
    socket: PathBuf,
}

fn parse_args(mut args: impl Iterator<Item = String>) -> Result<Args, String> {
    let (mut agent, mut token, mut socket) = (None, None, None);
    while let Some(flag) = args.next() {
        let slot = match flag.as_str() {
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
    let missing = |name: &str| format!("missing --{name}\n{USAGE}");
    Ok(Args {
        agent: agent.ok_or_else(|| missing("agent"))?,
        token: token.ok_or_else(|| missing("token"))?,
        socket: socket.ok_or_else(|| missing("socket"))?.into(),
    })
}

fn main() -> ExitCode {
    let args = match parse_args(std::env::args().skip(1)) {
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
    let handler = server::HarmoniumServer::new(bridge);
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
        parse_args(args.iter().map(|s| s.to_string()))
    }

    #[test]
    fn takes_the_three_flags_in_any_order() {
        let args = parse(&["--socket", "/s", "--agent", "a1", "--token", "t"]).unwrap();
        assert_eq!(
            args,
            Args {
                agent: "a1".into(),
                token: "t".into(),
                socket: "/s".into()
            }
        );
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
}
