# Helpers for driving harmonium headlessly; sourced by record.sh, and handy
# in an interactive shell while re-deriving coordinates:
#
#   source docs/demo/lib.sh; start_sway; start_app; shot /tmp/x.png
#
# Needs sway, grim, wtype, wf-recorder and tools/wlpoint (see
# .claude/skills/headless-gui-testing/SKILL.md for installing them).

DEMO_DIR=${DEMO_DIR:-/tmp/claude-1000/demo}     # setup.sh's directory
DEMO_BIN=${DEMO_BIN:-/tmp/claude-1000/bin}      # harmonium, -mcp, -pdf, wlpoint
DEMO_SIZE=${DEMO_SIZE:-1280x800}
DEMO_SRC=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)

export XDG_RUNTIME_DIR=${XDG_RUNTIME_DIR:-/tmp/claude-1000/xrt}  # short: AF_UNIX
export WAYLAND_DISPLAY=wayland-1
export XDG_CACHE_HOME=/tmp/claude-1000/cache
export WLPOINT_EXTENT=$DEMO_SIZE

start_sway() {
  mkdir -p "$XDG_RUNTIME_DIR" && chmod 700 "$XDG_RUNTIME_DIR"
  local cfg=$XDG_RUNTIME_DIR/sway-config
  printf 'output HEADLESS-1 resolution %s\ndefault_border none\n' \
    "$DEMO_SIZE" > "$cfg"
  WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1 WLR_RENDERER=pixman \
    sway -c "$cfg" > "$XDG_RUNTIME_DIR/sway.log" 2>&1 &
  for _ in $(seq 50); do [[ -S $XDG_RUNTIME_DIR/$WAYLAND_DISPLAY ]] && break; sleep 0.1; done
  # The pointer: wlpoint stays connected and reads commands from a FIFO.
  rm -f "$XDG_RUNTIME_DIR/ptr.fifo"; mkfifo "$XDG_RUNTIME_DIR/ptr.fifo"
  "$DEMO_BIN/wlpoint" serve < "$XDG_RUNTIME_DIR/ptr.fifo" > /dev/null &
  # Holds the FIFO open, so wlpoint outlives each shell that writes to it.
  sleep infinity > "$XDG_RUNTIME_DIR/ptr.fifo" &
  echo "$!" > "$XDG_RUNTIME_DIR/ptr.holder"
}

# The app, with the demo's data directory, the stand-in agent and planner.
# Never without HARMONIUM_DATA_DIR: see CLAUDE.md.
start_app() {
  HARMONIUM_DATA_DIR=$DEMO_DIR/data \
  HARMONIUM_AGENT_BIN="python3 $DEMO_SRC/agent.py" \
  HARMONIUM_PLANNER_CMD="python3 $DEMO_SRC/planner.py" \
  DEMO_AGENT_PACE=${DEMO_AGENT_PACE:-0.6} DEMO_EVENTS=$DEMO_DIR/events \
    "$DEMO_BIN/harmonium" > "$DEMO_DIR/harmonium.log" 2>&1 &
  sleep 4
}

stop_all() {
  kill "$(cat "$XDG_RUNTIME_DIR/ptr.holder")" 2>/dev/null || true
  pkill -x harmonium; pkill -x wf-recorder; sleep 1; pkill -x sway
}

ptr() { echo "$*" >> "$XDG_RUNTIME_DIR/ptr.fifo"; }

# Pointer: the cursor glides to the target, so the video shows where it goes.
move() {
  local x=$1 y=$2 steps=${3:-12} i CUR_X=640 CUR_Y=400
  [[ -f $XDG_RUNTIME_DIR/cursor ]] && read -r CUR_X CUR_Y < "$XDG_RUNTIME_DIR/cursor"
  for ((i = 1; i <= steps; i++)); do
    ptr "move $((CUR_X + (x - CUR_X) * i / steps)) $((CUR_Y + (y - CUR_Y) * i / steps))" 
    sleep 0.02
  done
  echo "$x $y" > "$XDG_RUNTIME_DIR/cursor"
}
click() { move "$1" "$2"; sleep 0.15; ptr "click $1 $2" ; sleep "${3:-0.6}"; }
drag() {   # x0 y0 x1 y1: select lines
  move "$1" "$2"; ptr "press $1 $2" ; sleep 0.1
  move "$3" "$4" 15; ptr "release $3 $4" ; sleep 0.4
}
scroll() { ptr "scroll $1 $2 $3" ; sleep 0.3; }

# Keyboard: one wtype per interaction (see the skill: keys sent before the
# client binds a fresh virtual keyboard are lost, hence the leading delay).
typed() { wtype -s 400 -d 28 "$1"; sleep 0.4; }
keys() { wtype -s 400 "$@"; sleep 0.4; }

# Wait until the stand-in agent reports EVENT (see emit() in agent.py), at
# most ${2:-30} s; then hold ${3:-0} s so the viewer can take in the result.
await() {
  local i
  for ((i = 0; i < ${2:-30} * 10; i++)); do
    grep -qx "$1" "$DEMO_DIR/events" 2>/dev/null && { sleep "${3:-0}"; return; }
    sleep 0.1
  done
  echo "timed out waiting for agent event '$1'" >&2; return 1
}

shot() { grim "${1:-$DEMO_DIR/shot.png}"; }

# Recording: wf-recorder in the background until stop_recording.
start_recording() {
  wf-recorder -y -r 15 -c libx264 -p crf=18 -p preset=veryfast \
    -f "$1" > "$DEMO_DIR/wf-recorder.log" 2>&1 &
  sleep 1
}
stop_recording() { pkill -INT -x wf-recorder; sleep 2; }
