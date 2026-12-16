#!/usr/bin/env bash
# dependsOn / after safety E2E: static guards, durable cancel, dead-edge
# finalization, and wait-for cycle diagnosis. No Docker is required.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN="$ROOT/target/debug"
TD="$(mktemp -d)"
trap 'if [ -n "${JQD_PID:-}" ]; then kill "$JQD_PID" 2>/dev/null || true; wait "$JQD_PID" 2>/dev/null || true; fi; rm -rf "$TD"' EXIT

DB="$TD/jobque.db"; SOCK="$TD/jobqd.sock"; CAT="$TD/defs"; ALLOWED="$TD/root"
mkdir -p "$CAT" "$ALLOWED"
"$BIN/jqinit" --db "$DB" >/dev/null

top() {
  "$BIN/jobqtop" --db "$DB" --socket "$SOCK" --allowed-root "$ALLOWED" \
    --catalog-dir "$CAT" "$@"
}

field() {
  python3 - "$DB" "$1" "$2" <<'PY'
import sqlite3, sys
con = sqlite3.connect("file:" + sys.argv[1] + "?mode=ro", uri=True)
row = con.execute("SELECT " + sys.argv[3] + " FROM jobs WHERE job_id=?", (sys.argv[2],)).fetchone()
print("" if row is None or row[0] is None else row[0])
PY
}

uds() {
  python3 - "$SOCK" "$1" <<'PY'
import socket, sys
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.connect(sys.argv[1]); s.sendall((sys.argv[2] + "\n").encode())
print(s.recv(256).decode().strip())
PY
}

wait_state() {
  local id="$1" want="$2"
  for _ in $(seq 1 80); do
    [ "$(field "$id" state)" = "$want" ] && return 0
    sleep 0.1
  done
  echo "timeout waiting for $id -> $want (got $(field "$id" state))" >&2
  return 1
}

start_daemon() {
  JOBQUE_RUNNER=local "$BIN/jobqd" --db "$DB" --socket "$SOCK" \
    --allowed-root "$ALLOWED" --catalog-dir "$CAT" --allow-local-runner \
    --poll-interval 0.2 --dep-scan-interval 0.2 --dep-grace-seconds 1 \
    --metrics "$TD/m.prom" >"$TD/jobqd.log" 2>&1 &
  JQD_PID=$!
  for _ in $(seq 1 80); do [ -S "$SOCK" ] && return 0; sleep 0.1; done
  echo "daemon socket did not appear" >&2
  cat "$TD/jobqd.log" >&2
  return 1
}

yy() { # yy <file> <name> <spec-lines> [command]
  local file="$1" name="$2" extra="$3" cmd="${4:-exit 0}"
  cat >"$file" <<YAML
apiVersion: jobque/v1
kind: Job
metadata: { name: $name }
spec:
$extra
  steps:
    - name: main
      image: alpine:3.20
      command: ["/bin/sh", "-c", "$cmd"]
YAML
}

start_daemon

echo "== static cycle is rejected =="
yy "$CAT/cyc_a.yaml" cyc_a "  dependsOn: [cyc_b]" "exit 0"
yy "$CAT/cyc_b.yaml" cyc_b "  dependsOn: [cyc_a]" "exit 0"
if top submit "$CAT/cyc_a.yaml" --def-id cyc_a >"$TD/out" 2>"$TD/err"; then
  echo "cycle submission unexpectedly succeeded" >&2; exit 1
fi
grep -q "dependency cycle: cyc_a -> cyc_b -> cyc_a" "$TD/err"

echo "== unknown after id is rejected =="
yy "$TD/after_unknown.yaml" after_unknown '  after: ["999.jobque.local"]' "exit 0"
if top submit "$TD/after_unknown.yaml" --def-id after_unknown >"$TD/out" 2>"$TD/err"; then
  echo "unknown after id unexpectedly succeeded" >&2; exit 1
fi
grep -q "future job id" "$TD/err"

echo "== array self dependency is rejected =="
yy "$TD/arrself.yaml" arrself "  dependsOn: [arrself]
  array:
    count: 2" "exit 0"
if top submit "$TD/arrself.yaml" --def-id arrself >"$TD/out" 2>"$TD/err"; then
  echo "array self dependency unexpectedly succeeded" >&2; exit 1
fi
grep -q "array job cannot depend on its own definition" "$TD/err"

echo "== --def-id is required when a definition is referenced =="
yy "$CAT/guard_parent.yaml" guard_parent "" "exit 0"
yy "$CAT/guard_child.yaml" guard_child "  dependsOn: [guard_parent]" "exit 0"
top submit "$CAT/guard_child.yaml" --def-id guard_child >/dev/null
if top submit "$CAT/guard_parent.yaml" >"$TD/out" 2>"$TD/err"; then
  echo "referenced parent submitted without --def-id" >&2; exit 1
fi
grep -q "submit with --def-id guard_parent" "$TD/err"
GPID=$(top submit "$CAT/guard_parent.yaml" --def-id guard_parent | awk '{print $2}')
wait_state "$GPID" A
GCID=$(top list | awk '$2=="guard_child" {print $1}' | tail -1)
wait_state "$GCID" A
[ "$(field "$GCID" exit_status)" = "0" ]

echo "== cancel is durable across a daemon restart =="
yy "$TD/long.yaml" long_running "" "sleep 30"
LID=$(top submit "$TD/long.yaml" --def-id long_running | awk '{print $2}')
wait_state "$LID" R
uds "KILL $LID" >/dev/null
wait_state "$LID" A
[ "$(field "$LID" exit_status)" = "130" ]
kill "$JQD_PID"; wait "$JQD_PID" 2>/dev/null || true
JQD_PID=""
start_daemon
sleep 0.5
[ "$(field "$LID" state)" = "A" ]
[ "$(field "$LID" exit_status)" = "130" ]

echo "== a deleted after target finalizes the child with 125 =="
yy "$TD/dp.yaml" dead_parent "" "exit 0"
DPID=$(top submit "$TD/dp.yaml" --def-id dead_parent | awk '{print $2}')
wait_state "$DPID" A
yy "$TD/dc.yaml" dead_child "  after: [\"$DPID\"]" "exit 0"
DCID=$(top submit "$TD/dc.yaml" --def-id dead_child | awk '{print $2}')
wait_state "$DCID" Q
python3 - "$DB" "$DPID" <<'PY'
import sqlite3, sys
con = sqlite3.connect(sys.argv[1])
con.execute("DELETE FROM jobs WHERE job_id=?", (sys.argv[2],))
con.commit()
PY
wait_state "$DCID" A
[ "$(field "$DCID" exit_status)" = "125" ]
python3 - "$DB" "$DCID" <<'PY'
import sqlite3, sys
con = sqlite3.connect("file:" + sys.argv[1] + "?mode=ro", uri=True)
rows = [r[0] for r in con.execute("SELECT action FROM audit_log WHERE target_id=? ORDER BY id", (sys.argv[2],))]
assert "dependency_stuck" in rows and "dependency_failed" in rows, rows
PY

echo "== runtime wait-for cycle is reported =="
# Submitted from outside the catalog so the static definition check cannot
# reject them; the jobs themselves form the cycle.
yy "$TD/rcyc_a.yaml" rcyc_a "  dependsOn: [rcyc_b]" "exit 0"
yy "$TD/rcyc_b.yaml" rcyc_b "  dependsOn: [rcyc_a]" "exit 0"
RCA=$(top submit "$TD/rcyc_a.yaml" --def-id rcyc_a | awk '{print $2}')
RCB=$(top submit "$TD/rcyc_b.yaml" --def-id rcyc_b | awk '{print $2}')
wait_state "$RCA" Q
wait_state "$RCB" Q
top deps | grep -q "dependency cycles:"
top deps | grep -q "$RCA"
top explain "$RCA" | grep -q "dependency cycle among:"
grep -q 'jobque_dependency_cycles' "$TD/m.prom"
grep -q 'jobque_dependency_waiting' "$TD/m.prom"

echo "E2E DEPS OK"
