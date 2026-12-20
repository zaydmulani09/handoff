#!/usr/bin/env bash
set -u
cd "$(dirname "$0")/.."
cargo build --release --quiet --bin handoff --example loadgen
HANDOFF=$PWD/target/release/handoff
LOAD=$PWD/target/release/examples/loadgen
RUNS=${RUNS:-5}
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
(cd tests/servers/go_server && CGO_ENABLED=0 go build -o "$WORK/goserver" .)
cc -static -O2 -pthread -o "$WORK/cserver" tests/servers/c_server.c

nginx_conf() {
  for v in v1 v2; do
    cat > "$WORK/$v.conf" <<EOF
daemon off;
master_process on;
worker_processes 2;
pid $WORK/$v.pid;
error_log $WORK/$v.err;
events { worker_connections 1024; }
http {
  access_log off;
  client_body_temp_path $WORK/t$v;
  proxy_temp_path $WORK/t$v;
  fastcgi_temp_path $WORK/t$v;
  uwsgi_temp_path $WORK/t$v;
  scgi_temp_path $WORK/t$v;
  server { listen $1; location / { return 200 "$v\n"; } }
}
EOF
  done
}

cmd_for() {
  local kind=$1 ver=$2 port=$3
  case $kind in
    python) echo "python3 tests/servers/py_server.py $ver 0.0.0.0:$port" ;;
    node) echo "node tests/servers/node_server.js $ver $port" ;;
    go) echo "$WORK/goserver $ver :$port" ;;
    c) echo "$WORK/cserver $ver $port 4" ;;
    nginx) echo "nginx -p $WORK -c $WORK/$ver.conf" ;;
  esac
}

wait_up() {
  for _ in $(seq 1 100); do
    curl -s "127.0.0.1:$1/" >/dev/null 2>&1 && return 0
    sleep 0.05
  done
  return 1
}

one() {
  local kind=$1 mode=$2 port=$3
  [ "$kind" = nginx ] && nginx_conf "$port"
  $(cmd_for "$kind" v1 "$port") >/dev/null 2>&1 &
  local old=$!
  wait_up "$port"
  "$LOAD" -a "127.0.0.1:$port" -c 8 -d 6 -q --kv > "$WORK/load.txt" &
  local lp=$!
  sleep 2
  if [ "$mode" = handoff ]; then
    "$HANDOFF" --pid-file "$WORK/new.pid" "$old" -- $(cmd_for "$kind" v2 "$port") 2> "$WORK/h.txt"
  else
    kill "$old"
    wait "$old" 2>/dev/null
    $(cmd_for "$kind" v2 "$port") >/dev/null 2>&1 &
    echo $! > "$WORK/new.pid"
  fi
  wait "$lp"
  local ok failed ready paused total
  ok=$(awk '$1=="ok"{print $2}' "$WORK/load.txt")
  failed=$(awk '$1=="failed"{print $2}' "$WORK/load.txt")
  if [ "$mode" = handoff ]; then
    ready=$(grep -o 'accepting on .*(\([0-9.]*m\?s\) after start)' "$WORK/h.txt" | grep -o '([0-9.]*m\?s' | tr -d '(')
    paused=$(grep -o 'paused [0-9.]*ms' "$WORK/h.txt" | awk '{gsub("ms","",$2); if ($2>m) m=$2} END {print m "ms"}')
    total=$(grep -o 'done in [0-9.]*m\?s' "$WORK/h.txt" | awk '{print $3}')
  else
    ready=-; paused=-; total=-
  fi
  echo "$kind $mode $((ok + failed)) $failed $ready $paused $total"
  kill "$(cat "$WORK/new.pid")" 2>/dev/null
  sleep 0.5
  pkill -f "tests/servers/py_server.py" 2>/dev/null
  pkill -f "$WORK/goserver" 2>/dev/null
  pkill -f "$WORK/cserver" 2>/dev/null
  pkill -f "nginx -p $WORK" 2>/dev/null
  sleep 0.3
}

echo "server mode requests failed ready max_pause total"
port=23000
for kind in python node go c nginx; do
  command -v "${kind/python/python3}" >/dev/null 2>&1 || [ "$kind" = go ] || [ "$kind" = c ] || continue
  for mode in restart handoff; do
    for _ in $(seq 1 "$RUNS"); do
      port=$((port + 1))
      one "$kind" "$mode" "$port"
    done
  done
done
