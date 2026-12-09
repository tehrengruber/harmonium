// harmonium's environment for pi: its MCP server, for the tools, and its
// messages. pi shows no channel messages, so the server runs tools-only and
// this extension takes the agent's messages: it connects to harmonium's
// socket as the agent and hands each one to the session as a message the
// model reads as input the user did not type, which starts a turn if pi is
// idle. Each is confirmed to harmonium once the session has it.
//
// The welcome on that connection carries the server's instructions, which
// pi shows the model for no server whose tools it declares directly: they
// go into the system prompt as a section of their own.
//
// On screen a message is one line, sender → recipient and its first line; the
// expand key (ctrl+o, as for tool output) shows it whole. The model always
// reads all of it.
//
// Without harmonium's environment (the planner) it does nothing.
import { createConnection } from "node:net";
import { readFileSync } from "node:fs";
// The legacy name, which newer pi maps to its renamed package.
import { Box, Text, truncateToWidth, visibleWidth } from "@mariozechner/pi-tui";

const server = process.env.HARMONIUM_MCP_SERVER;
const socket = process.env.HARMONIUM_MCP_SOCKET;
const agent = process.env.HARMONIUM_TASK_AGENT_ID;
const tokenFile = process.env.HARMONIUM_MCP_TOKEN_FILE;

const MIN_BACKOFF = 200;
const MAX_BACKOFF = 5000;

export default function (pi) {
  if (!server || !socket || !agent || !tokenFile) return;

  // A handful of tools, used often: declared to the model as they are, not
  // left to codemode or a tool search.
  pi.registerMcpServer("harmonium", {
    command: server,
    args: ["--tools-only"],
    exposure: "direct",
  });

  pi.registerMessageRenderer("harmonium", render);

  let instructions;
  pi.on("before_agent_start", (event) => {
    if (instructions) event.systemPromptOptions.sections.harmonium = instructions;
  });

  // One connection per session runtime: opened when it starts, closed when
  // it is torn down (quit, /new, /resume, /reload), so a message is never
  // handed to a session that is going away. One left unconfirmed is sent
  // again on the next connection.
  let stop;
  pi.on("session_start", () => {
    stop?.();
    stop = connect(pi, (text) => (instructions = text));
  });
  pi.on("session_shutdown", () => {
    stop?.();
    stop = undefined;
  });
}

function connect(pi, setInstructions) {
  let token;
  try {
    token = readFileSync(tokenFile, "utf8").trim();
  } catch (error) {
    console.error(`harmonium: cannot read the token in ${tokenFile}: ${error}`);
    return () => {};
  }
  let stopped = false;
  let conn;
  let backoff = MIN_BACKOFF;
  let timer;

  const send = (line) => {
    try {
      conn?.write(JSON.stringify(line) + "\n");
    } catch {}
  };

  const deliver = (message) => {
    try {
      pi.sendMessage(
        {
          customType: "harmonium",
          content: channelTag(message),
          display: true,
          details: {
            from_name: message.from_name ?? message.from,
            to_name: message.to_name,
            text: message.text,
          },
        },
        // Read after the tools running now, or at once if pi is idle.
        { deliverAs: "steer", triggerTurn: true },
      );
      send({ type: "delivered", msg_id: message.msg_id });
    } catch (error) {
      send({ type: "delivered", msg_id: message.msg_id, error: String(error?.message ?? error) });
    }
  };

  const open = () => {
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
          if (typeof message.instructions === "string") setInstructions(message.instructions);
          send({ type: "ready", confirms: true });
        } else if (message.type === "message") {
          deliver(message);
        }
      }
    });
    conn.on("error", () => {});
    conn.on("close", () => {
      conn = undefined;
      if (stopped) return;
      timer = setTimeout(open, backoff);
      backoff = Math.min(backoff * 2, MAX_BACKOFF);
    });
  };
  open();

  return () => {
    stopped = true;
    clearTimeout(timer);
    conn?.destroy();
  };
}

// A message as one line, `harmonium · sender → recipient: first line
// (+N lines)`, the first line cut to fit; expanded, the same label over the
// whole text.
function render(message, options, theme) {
  const { from_name, to_name, text } = message.details ?? {};
  const body = typeof text === "string" ? text : String(message.content ?? "");
  const label = theme.fg("accent", `harmonium · ${from_name ?? "?"} → ${to_name ?? "you"}`);
  const box = new Box(options.outputPad ?? 1, 0, (t) => theme.bg("customMessageBg", t));
  if (options.expanded) {
    box.addChild(new Text(`${label}\n${body}`, 0, 0));
    return box;
  }
  const lines = body.split("\n").filter((line) => line.trim());
  const headline = (lines[0] ?? "").replace(/^\s*#+\s*/, "").trim();
  let more = lines.length > 1 ? ` (+${lines.length - 1} lines)` : "";
  const hint = options.keyHint?.("app.tools.expand", "to expand");
  if (hint) more += ` ${hint}`;
  const prefix = `${label}: `;
  const tail = more ? theme.fg("dim", more) : "";
  box.addChild({
    render: (width) => {
      const room = Math.max(width - visibleWidth(prefix) - visibleWidth(tail), 1);
      return [truncateToWidth(prefix + truncateToWidth(headline, room) + tail, width)];
    },
    invalidate() {},
  });
  return box;
}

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
