// harmonium's messages for opencode, which has no channel to push them
// through: this plugin connects to harmonium's socket as the agent and hands
// every message to the agent's session as a synthetic message, which the
// model reads as input the user did not type and which starts the agent if
// it is idle. Each is confirmed to harmonium once opencode has it.
//
// Without harmonium's environment (the planner) it does nothing.
import { createConnection } from "node:net";
import { readFileSync } from "node:fs";

const socket = process.env.HARMONIUM_MCP_SOCKET;
const agent = process.env.HARMONIUM_TASK_AGENT_ID;
const tokenFile = process.env.HARMONIUM_MCP_TOKEN_FILE;

const MIN_BACKOFF = 200;
const MAX_BACKOFF = 5000;
// How often messages wait for a session to exist.
const RETRY = 2000;

export default {
  id: "harmonium.messages",
  setup: (ctx) => {
    if (!socket || !agent || !tokenFile) return;
    let token;
    try {
      token = readFileSync(tokenFile, "utf8").trim();
    } catch (error) {
      console.error(`harmonium: cannot read the token in ${tokenFile}: ${error}`);
      return;
    }
    const directory = process.cwd();
    let stopped = false;
    let conn;
    let backoff = MIN_BACKOFF;
    // Messages not yet handed to a session, in order.
    const pending = [];
    let handing = false;
    let retry;

    const send = (line) => {
      try {
        conn?.write(JSON.stringify(line) + "\n");
      } catch {}
    };

    // The top-level session this server last ran: each agent has a server
    // of its own (`--standalone`). Subagents run in child sessions.
    let current;
    (async () => {
      for await (const event of ctx.event.subscribe({ types: ["session.execution.started"] })) {
        const sessionID = event.data?.sessionID;
        if (!sessionID || sessionID === current) continue;
        const info = await ctx.session.get({ sessionID }).catch(() => undefined);
        const top = info?.data ?? info;
        if (top && !top.parentID) current = sessionID;
      }
    })().catch(() => {});

    // Before it has run one: the newest in the agent's directory, the one
    // `--continue` resumes.
    const session = async () => {
      if (current) return current;
      const { data } = await ctx.session.list({ directory, archived: false, limit: 50 });
      return data
        .filter((info) => !info.parentID)
        .sort((a, b) => (b.time?.updated ?? 0) - (a.time?.updated ?? 0))[0]?.id;
    };

    const handOver = async () => {
      if (handing) return;
      handing = true;
      try {
        while (pending.length && !stopped) {
          const sessionID = await session().catch(() => undefined);
          if (!sessionID) {
            clearTimeout(retry);
            retry = setTimeout(handOver, RETRY);
            return;
          }
          const message = pending[0];
          try {
            await ctx.session.synthetic({
              sessionID,
              text: channelTag(message),
              description: `Message from ${message.from_name}`,
              delivery: "steer",
              resume: true,
            });
            send({ type: "delivered", msg_id: message.msg_id });
          } catch (error) {
            send({ type: "delivered", msg_id: message.msg_id, error: String(error?.message ?? error) });
          }
          pending.shift();
        }
      } finally {
        handing = false;
      }
    };

    const connect = () => {
      if (stopped) return;
      let buffer = "";
      conn = createConnection(socket);
      conn.setEncoding("utf8");
      conn.on("connect", () => {
        backoff = MIN_BACKOFF;
        send({ type: "hello", agent, token });
      });
      conn.on("data", (chunk) => {
        buffer += chunk;
        let newline;
        while ((newline = buffer.indexOf("\n")) >= 0) {
          const line = buffer.slice(0, newline).trim();
          buffer = buffer.slice(newline + 1);
          if (!line) continue;
          let message;
          try {
            message = JSON.parse(line);
          } catch {
            continue;
          }
          if (message.type === "welcome") {
            send({ type: "ready", confirms: true });
          } else if (message.type === "message") {
            pending.push(message);
            handOver();
          }
        }
      });
      conn.on("error", () => {});
      conn.on("close", () => {
        conn = undefined;
        if (stopped) return;
        setTimeout(connect, backoff);
        backoff = Math.min(backoff * 2, MAX_BACKOFF);
      });
    };
    connect();

    return () => {
      stopped = true;
      clearTimeout(retry);
      conn?.destroy();
    };
  },
};

// The message as Claude Code shows a channel message, so the server's
// instructions describe it the same way for every agent.
function channelTag(message) {
  const attributes = [
    ["source", "harmonium"],
    ["from", message.from],
    ["from_name", message.from_name],
    ["msg_id", message.msg_id],
    ["reply_to", message.reply_to],
    ["to_name", message.to_name],
  ]
    .filter(([, value]) => value != null)
    .map(([name, value]) => `${name}="${escape(String(value))}"`)
    .join(" ");
  return `<channel ${attributes}>${message.text}</channel>`;
}

function escape(value) {
  return value
    .replaceAll("&", "&amp;")
    .replaceAll('"', "&quot;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;");
}
