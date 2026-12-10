#!/usr/bin/env bash
# End-to-end smoke test for the Rust jobque port. Uses the local runner so it
# does not depend on a Docker daemon; set JOBQUE_RUNNER=docker for the real path.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN="$ROOT/target/debug"
TD="$(mktemp -d)"
trap 'if [ -n "${JQD_PID:-}" ]; then kill "$JQD_PID" 2>/dev/null || true; fi; rm -rf "$TD"' EXIT

DB="$TD/state/jobque.db"
SOCK="$TD/state/jobqd.sock"
CAT="$TD/defs"
ALLOWED="$TD/root"
mkdir -p "$CAT" "$ALLOWED"

echo "== init =="
"$BIN/jqinit" --db "$DB"
"$BIN/jobqtop" --db "$DB" queues

cat > "$TD/hello.yaml" <<'YAML'
apiVersion: jobque/v1
kind: Job
metadata:
  name: hello-rust
spec:
  class: batch
  priority: 5
  output: /out/hello.log
  error: /out/hello.err
  steps:
    - name: main
      image: alpine:3.20
      command: ["/bin/sh", "-c", "echo hello-from-jobque; echo err-from-jobque >&2"]
YAML

echo "== submit =="
IDS=$("$BIN/jobqtop" --db "$DB" --allowed-root "$ALLOWED" submit "$TD/hello.yaml")
echo "$IDS"
JID="${IDS##*: }"
"$BIN/jobqtop" --db "$DB" list

echo "== explain (before dispatch) =="
"$BIN/jobqtop" --db "$DB" explain "$JID" || true

echo "== daemon =="
JOBQUE_RUNNER=local "$BIN/jobqd" --db "$DB" --socket "$SOCK" \
  --allowed-root "$ALLOWED" --catalog-dir "$CAT" --allow-local-runner --poll-interval 0.2 \
  --metrics "$TD/metrics.prom" >"$TD/jobqd.log" 2>&1 &
JQD_PID=$!
for i in $(seq 1 50); do [ -S "$SOCK" ] && break; sleep 0.1; done

echo "== wait for terminal state =="
STATE=""
for i in $(seq 1 100); do
  STATE=$("$BIN/jobqtop" --db "$DB" list | awk -v j="$JID" '$1==j {print $4; exit}')
  [ "$STATE" = "A" ] && break
  sleep 0.1
done
echo "final state: $STATE"

echo "== output =="
cat "$ALLOWED/out/hello.log"
echo "--- stderr ---"
cat "$ALLOWED/out/hello.err"

echo "== audit =="
"$BIN/jobqtop" --db "$DB" history "$JID"

echo "== UDS PING =="
python3 - "$SOCK" <<'PY'
import socket, sys
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.connect(sys.argv[1]); s.sendall(b"PING\n")
print(s.recv(256).decode().strip())
PY

echo "== metrics =="
grep -E '^jobque_jobs' "$TD/metrics.prom"

echo "== backup =="
"$BIN/jobqtop" --db "$DB" backup "$TD/backup.db"
ls -l "$TD/backup.db"

[ "$STATE" = "A" ]
grep -q hello-from-jobque "$ALLOWED/out/hello.log"
grep -q err-from-jobque "$ALLOWED/out/hello.err"
echo "E2E OK"
