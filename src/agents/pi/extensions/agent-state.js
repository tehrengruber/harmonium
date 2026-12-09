// harmonium's agent state for pi: what claude's hooks write, written from
// pi's events to `$HARMONIUM_AGENT_STATE_FILE`. Without it (the planner) it
// does nothing.
//
// pi asks no permission for tools; it waits on the user only in dialogs
// extensions open, which it reports as UI prompts.
import { writeFileSync } from "node:fs";

const file = process.env.HARMONIUM_AGENT_STATE_FILE;

export default function (pi) {
  if (!file) return;
  const write = (word) => {
    try {
      writeFileSync(file, word);
    } catch {}
  };
  // What pi is doing apart from a prompt, to go back to once it is answered.
  let state = "idle";
  let prompting = false;
  const set = (word) => {
    state = word;
    if (!prompting) write(word);
  };

  pi.on("session_start", () => {
    prompting = false;
    set("idle");
  });
  pi.on("agent_start", () => set("working"));
  // Final: no retry, compaction or queued message follows. An aborted run
  // ends here too.
  pi.on("agent_settled", () => set("done"));
  pi.on("ui_prompt_start", () => {
    prompting = true;
    write("waiting");
  });
  pi.on("ui_prompt_end", () => {
    prompting = false;
    write(state);
  });
}
