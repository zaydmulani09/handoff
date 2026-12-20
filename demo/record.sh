#!/usr/bin/env bash
set -eu
cd "$(dirname "$0")/.."
ROOT=$PWD
cargo build --release --quiet --bin handoff --example loadgen
install -m 755 target/release/handoff /usr/local/bin/handoff
install -m 755 target/release/examples/loadgen /usr/local/bin/loadgen
pkill -f "py_server.py" 2>/dev/null || true
tmux kill-session -t demo 2>/dev/null || true

COLS=112
ROWS=40
CAST=$(mktemp -d)/demo.cast

tmux -f /dev/null new-session -d -s demo -x $COLS -y $ROWS -c "$ROOT/tests/servers"
tmux set -t demo status off
tmux set -t demo pane-border-style fg=colour244
tmux set -t demo pane-active-border-style fg=colour244
tmux set -t demo pane-border-status top
tmux set -t demo pane-border-format " #{pane_title} "
tmux split-window -v -t demo -l 22 -c "$ROOT/tests/servers"
tmux select-pane -t demo:0.0 -T "load: 8 clients, one new connection per request, counts every 2s"
tmux select-pane -t demo:0.1 -T "shell"
tmux send-keys -t demo:0.0 "export PS1='load\$ '; clear" Enter
tmux send-keys -t demo:0.1 "export PS1='\$ '; clear" Enter
sleep 0.5

type_in() {
  local pane=$1 text=$2
  for ((i = 0; i < ${#text}; i++)); do
    local c=${text:i:1}
    if [ "$c" = ";" ]; then
      tmux send-keys -t "demo:0.$pane" -l '\;'
    else
      tmux send-keys -t "demo:0.$pane" -l "$c"
    fi
    sleep 0.03
  done
  sleep 0.3
  tmux send-keys -t "demo:0.$pane" Enter
}

script -qfec "asciinema rec --overwrite -q --cols $COLS --rows $ROWS -c 'tmux attach -t demo' $CAST" /dev/null >/dev/null &
REC=$!
sleep 1.5

type_in 1 "python3 py_server.py v1 &"
sleep 1.5
type_in 0 "loadgen -a 127.0.0.1:8000 -c 8 -d 24 -i 2"
sleep 3
type_in 1 "kill %1; python3 py_server.py v2 &"
sleep 5
type_in 1 "handoff \$(pgrep -f 'py_server.py v2') -- python3 py_server.py v3"
sleep 15
type_in 1 "curl -s localhost:8000/"
sleep 4

tmux kill-session -t demo
wait $REC || true
pkill -f "py_server.py" 2>/dev/null || true

mkdir -p docs
python3 - "$CAST" docs/demo.cast <<'PY'
import json, sys
lines = open(sys.argv[1]).read().splitlines()
out = list(lines)
while len(out) > 1 and any(m in json.loads(out[-1])[2] for m in ("\x1b[?1000l", "\x1b[?1049l", "[exited]")):
    out.pop()
last = json.loads(out[-1])[0]
out.append(json.dumps([last + 3.0, "o", ""]))
open(sys.argv[2], "w").write("\n".join(out) + "\n")
PY
CAST=docs/demo.cast
agg --font-size 16 --theme monokai --idle-time-limit 2 "$CAST" docs/demo.gif
ffmpeg -y -loglevel error -i docs/demo.gif -movflags +faststart -pix_fmt yuv420p -vf "scale=trunc(iw/2)*2:trunc(ih/2)*2" docs/demo.mp4
ls -la docs
