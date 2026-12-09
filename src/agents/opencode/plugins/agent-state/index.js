// harmonium's agent state for opencode: what claude's hooks write, written
// from opencode's events to `$HARMONIUM_AGENT_STATE_FILE`. Without it (the
// planner) it does nothing.
import { writeFileSync } from "node:fs";

const file = process.env.HARMONIUM_AGENT_STATE_FILE;

export default {
  id: "harmonium.agent-state",
  setup: (ctx) => {
    if (!file) return;
    const write = (word) => {
      try {
        writeFileSync(file, word);
      } catch {}
    };
    // Sessions mid-turn: a subagent's runs inside its parent's, so the
    // agent is done only once the last of them has ended.
    const running = new Set();
    write("idle");
    (async () => {
      for await (const event of ctx.event.subscribe()) {
        const session = event.data?.sessionID;
        switch (event.type) {
          case "session.execution.started":
            running.add(session);
            write("working");
            break;
          case "session.tool.success":
          case "session.tool.failed":
          case "permission.replied":
            if (running.size) write("working");
            break;
          case "permission.asked":
            write("waiting");
            break;
          case "session.execution.succeeded":
          case "session.execution.failed":
          case "session.execution.interrupted":
            running.delete(session);
            if (!running.size) write("done");
            break;
        }
      }
    })().catch(() => {});
  },
};
