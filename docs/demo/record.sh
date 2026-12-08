#!/usr/bin/env bash
# Play the storyboard in docs/demo/README.md against a fresh demo world and
# record it to docs/demo/demo.webm (gitignored; $DEMO_DIR/demo.mp4 is the raw
# recording). A
# screenshot is kept after every step in $DEMO_DIR/steps/, to check each step
# landed — coordinates below are for a
# 1280x800 output and move whenever the UI does; README.md says how to
# re-derive them.
#
#   docs/demo/record.sh            # record
#   NO_RECORD=1 docs/demo/record.sh  # just play it (to check the steps)
set -euo pipefail
source "$(dirname "$0")/lib.sh"

"$DEMO_SRC/setup.sh" "$DEMO_DIR" > /dev/null
rm -rf "$DEMO_DIR/steps"; mkdir -p "$DEMO_DIR/steps"
rm -f "$XDG_RUNTIME_DIR/cursor"
n=0
checkpoint() { n=$((n + 1)); shot "$DEMO_DIR/steps/$(printf %02d "$n")-$1.png"; }

start_sway
[[ ${KEEP:-} ]] || trap stop_all EXIT   # KEEP=1 leaves it running
start_app

# Before the recording starts: an existing task is open, so the first frame
# shows a project already under way. Then the timeline below: "hold" is time
# for the viewer to read what just appeared, "await" waits for the agent.
click 100 90 3
move 700 450
rm -f "$DEMO_DIR/events"
checkpoint start

[[ ${NO_RECORD:-} ]] || start_recording "$DEMO_DIR/demo.mp4"
hold() { sleep "$1"; }
hold 1.5

# 1. A new task: + on the project opens the task form in the sidebar.
move 160 57 15; hold 0.4
click 229 57 0.8
checkpoint task-form
typed "Draft the introduction from notes/intro.md and show me the paper"
hold 0.5
keys -M ctrl -k Return -m ctrl
checkpoint spawned

# 2. The agent drafts it, builds the paper and shows the PDF in a tab.
await shown 30 3
checkpoint pdf-shown

# 3. Review: a comment on the introduction, sent now.
click 386 13 1.2                      # Review tab
click 1254 140 0.5                    # close the "no pull request" banner
checkpoint review
click 585 422 0.5                     # intro.typ line 1
click 609 422 0.6                     # its + button
typed "Two columns, please, like the venue template."
click 711 493 0.6                     # Comment now
click 316 13 0.3                      # Agent tab: watch it work
checkpoint comment-sent

# 4. The agent switches the layout; the PDF tab comes back, two columns.
await updated 30 3
checkpoint pdf-updated

# 5. Back in the review: the reply is on the thread. Ask about a number.
click 386 13 1                        # Review tab
click 323 109 2.5                     # Refresh; read the reply
checkpoint replied
move 900 500; scroll 900 500 360; scroll 900 500 200; hold 0.5
checkpoint scrolled
click 585 767 0.5                     # line 26, "3.2x the throughput..."
click 609 767 0.6
typed "Is the 3.2x from the pilot or the full study?"
keys -M ctrl -M shift -k Return -m shift -m ctrl   # Comment now
await answered 20 0.5
scroll 900 500 400
hold 3.5
checkpoint answered

# 6. A comment added to the review; then approve and submit.
click 585 329 0.5                     # line 16, the placeholder
click 609 329 0.6
typed "Still a placeholder: this needs the real plot from data/scaling.csv."
keys -M ctrl -k Return -m ctrl        # Add to review
checkpoint drafted
click 481 109 1                       # Submit review...
click 780 125 0.3                     # Overall message
typed "Great intro! Please hand the scaling plot to a new agent."
click 298 180 0.6                     # Approve
checkpoint approve
click 327 254 0.6                     # Submit
click 316 13 0.3                      # Agent tab: watch it work

# 7. The agent commits and asks for a follow-up agent: read it, spawn it.
await spawn 30 1.2
click 397 13 2                        # Messages tab
checkpoint spawn-request
click 1225 388 0.3                    # Spawn

# 8. The new agent plots. The first agent's message to it waits for the
#    user (first message between two agents): allow it, and watch the new
#    agent take it in and finish.
await plotted 30 1.5
checkpoint plotted
click 114 189 0.8                     # Draft introduction (has a dot)
click 397 13 1.8                      # its Messages tab
checkpoint message-request
click 1230 161 0.5                    # Allow
click 93 222 0.3                      # Scaling plot
await final 30 4.5
checkpoint final

[[ ${NO_RECORD:-} ]] || stop_recording

# The README's video: WebM (VP9), a little faster than real time
# (VIDEO_SPEED). docs/demo/upload.sh puts it on GitHub and in the README.
if [[ ! ${NO_RECORD:-} ]]; then
  ffmpeg -loglevel error -y -i "$DEMO_DIR/demo.mp4" \
    -vf "setpts=PTS/${VIDEO_SPEED:-1.15}" -c:v libvpx-vp9 -b:v 0 -crf 36 -row-mt 1 -an \
    "$DEMO_SRC/demo.webm"
  ls -l "$DEMO_SRC/demo.webm"
fi
