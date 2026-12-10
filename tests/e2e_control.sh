#!/usr/bin/env bash
# UDS control-channel E2E: priority, pause/resume, kill against a live daemon.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN="$ROOT/target/debug"
TD="$(mktemp -d)"
trap 'if [ -n "${JQD_PID:-}" ]; then kill "$JQD_PID" 2>/dev/null || true; fi; rm -rf "$TD"' EXIT
DB="$TD/jobque.db"; SOCK="$TD/jobqd.sock"; CAT="$TD/defs"; ALLOWED="$TD/root"
mkdir -p "$CAT" "$ALLOWED"
"$BIN/jqinit" --db "$DB" >/dev/null

uds() { python3 - "$SOCK" "$1" <<'PY'
import socket,sys
s=socket.socket(socket.AF_UNIX,socket.SOCK_STREAM); s.connect(sys.argv[1])
s.sendall((sys.argv[2]+"\n").encode()); print(s.recv(256).decode().strip())
PY
}
state() { "$BIN/jobqtop" --db "$DB" list | awk -v j="$1" '$1==j {print $4; exit}'; }
prio()  { "$BIN/jobqtop" --db "$DB" list | awk -v j="$1" '$1==j {print $5; exit}'; }

cat > "$TD/long.yaml" <<'YAML'
apiVersion: jobque/v1
kind: Job
metadata: { name: long-running }
spec:
  class: batch
  priority: 5
  steps:
    - name: main
      image: alpine
      command: ["/bin/sh", "-c", "sleep 30"]
YAML
JID=$("$BIN/jobqtop" --db "$DB" submit "$TD/long.yaml" | awk '{print $2}')
JOBQUE_RUNNER=local "$BIN/jobqd" --db "$DB" --socket "$SOCK" --allowed-root "$ALLOWED" \
  --catalog-dir "$CAT" --allow-local-runner --poll-interval 0.2 --metrics "$TD/m.prom" >"$TD/jobqd.log" 2>&1 &
JQD_PID=$!
for i in $(seq 1 50); do [ -S "$SOCK" ] && break; sleep 0.1; done
for i in $(seq 1 50); do [ "$(state "$JID")" = "R" ] && break; sleep 0.1; done
echo "state after dispatch: $(state "$JID")"

echo "-- priority +2 --"; uds "PRIO $JID 2"
echo "priority now: $(prio "$JID")"
[ "$(prio "$JID")" = "7" ]

echo "-- pause --"; uds "PAUSE $JID"
echo "state: $(state "$JID")"; [ "$(state "$JID")" = "S" ]

echo "-- resume --"; uds "RESUME $JID"
echo "state: $(state "$JID")"; [ "$(state "$JID")" = "R" ]

echo "-- kill --"; uds "KILL $JID"
sleep 0.2
echo "state: $(state "$JID")"; [ "$(state "$JID")" != "R" ]

echo "UDS CONTROL OK"
