#!/usr/bin/env bash
# Conformance checks for the review fixes. All state is temporary.
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN="$ROOT/target/debug"
TD="$(mktemp -d)"
FAIL=0
cleanup() { [ -n "${JQD_PID:-}" ] && kill "$JQD_PID" 2>/dev/null || true; rm -rf "$TD"; }
trap cleanup EXIT
ok()   { echo "PASS $1"; }
bad()  { echo "FAIL $1: $2"; FAIL=1; }

mkdir -p "$TD/root" "$TD/defs"
DB="$TD/jobque.db"; SOCK="$TD/jobqd.sock"
JQ="$BIN/jobqtop"
$BIN/jqinit --db "$DB" >/dev/null || { echo "init failed"; exit 1; }

cat >"$TD/ok.yaml" <<'YAML'
apiVersion: jobque/v1
kind: Job
metadata: { name: conf-ok }
spec:
  class: batch
  steps:
    - name: main
      image: alpine
      command: ["/bin/true"]
YAML

echo "== M1: explain --dry-run syntax =="
if $JQ --db "$DB" explain --dry-run "$TD/ok.yaml" >/dev/null 2>&1; then ok "explain --dry-run"; else bad "explain --dry-run" "exit $?"; fi

echo "== M15: v_job_timeline view =="
python3 - "$DB" <<'PY'
import sqlite3,sys
c=sqlite3.connect(sys.argv[1])
n=c.execute("select count(*) from sqlite_master where type='view' and name='v_job_timeline'").fetchone()[0]
raise SystemExit(0 if n else 1)
PY
[ $? -eq 0 ] && ok "v_job_timeline" || bad "v_job_timeline" "missing"

echo "== M25: validation rules =="
check_bad() { # name yaml
  printf '%s' "$2" > "$TD/bad.yaml"
  if $JQ --db "$DB" dry-run "$TD/bad.yaml" >/dev/null 2>&1; then bad "$1" "accepted"; else ok "$1"; fi
}
check_bad "dot-jobque substring" 'apiVersion: jobque/v1
kind: Job
metadata: { name: bad }
spec:
  class: batch
  output: /data/.jobque/x.log
  steps: [{name: x, image: alpine, command: ["/bin/true"]}]
'
check_bad "bad memory unit" 'apiVersion: jobque/v1
kind: Job
metadata: { name: bad }
spec:
  class: batch
  steps: [{name: x, image: alpine, command: ["/bin/true"], resources: {memory: "16Xx"}}]
'
check_bad "job name control characters" 'apiVersion: jobque/v1
kind: Job
metadata: { name: "evil\nBcc: attacker@example.com" }
spec:
  class: batch
  steps: [{name: x, image: alpine, command: ["/bin/true"]}]
'
check_bad "startOn after endOn" 'apiVersion: jobque/v1
kind: Job
metadata: { name: bad }
spec:
  class: batch
  steps: [{name: x, image: alpine, command: ["/bin/true"]}]
  schedule: {freq: daily, time: "09:00", startOn: "2026-12-31", endOn: "2026-01-01"}
'
check_bad "negative array start" 'apiVersion: jobque/v1
kind: Job
metadata: { name: bad }
spec:
  class: batch
  steps: [{name: x, image: alpine, command: ["/bin/true"]}]
  array: {count: 2, start: -1}
'
printf '%s' 'apiVersion: jobque/v1
kind: Job
metadata: { name: ok0 }
spec:
  class: batch
  steps: [{name: x, image: alpine, command: ["/bin/true"]}]
  array: {count: 2, maxConcurrent: 0}
' >"$TD/mc0.yaml"
$JQ --db "$DB" dry-run "$TD/mc0.yaml" >/dev/null 2>&1 && ok "maxConcurrent=0 accepted" || bad "maxConcurrent=0" "rejected"

echo "== H5: restore refuses garbage and keeps DB =="
$JQ --db "$DB" submit "$TD/ok.yaml" >/dev/null 2>&1
$JQ --db "$DB" backup "$TD/bak.db" >/dev/null 2>&1
echo "garbage" >"$TD/garbage.db"
$JQ --db "$DB" restore "$TD/garbage.db" >/dev/null 2>&1 && bad "garbage restore refused" "accepted" || ok "garbage restore refused"
python3 - "$DB" <<'PY'
import sqlite3,sys
try:
    print(sqlite3.connect(sys.argv[1]).execute("select count(*) from jobs").fetchone()[0])
except Exception as e:
    print("BROKEN", e); raise SystemExit(1)
PY
[ $? -eq 0 ] && ok "DB intact after garbage" || bad "DB intact" "corrupted"

echo "== H5: restore refuses while daemon running =="
JOBQUE_RUNNER=local "$BIN/jobqd" --db "$DB" --socket "$SOCK" --allowed-root "$TD/root" \
  --catalog-dir "$TD/defs" --allow-local-runner --poll-interval 0.2 --metrics "$TD/m.prom" >"$TD/jobqd.log" 2>&1 &
JQD_PID=$!
for i in $(seq 1 50); do [ -S "$SOCK" ] && break; sleep 0.1; done
if $JQ --db "$DB" --socket "$SOCK" restore "$TD/bak.db" >/dev/null 2>&1; then bad "restore while running" "accepted"; else ok "restore while running"; fi
kill "$JQD_PID" 2>/dev/null; wait "$JQD_PID" 2>/dev/null || true; unset JQD_PID

echo "== H5: restore OK prints counts =="
OUT=$($JQ --db "$DB" --socket "$SOCK" restore "$TD/bak.db" 2>&1)
echo "$OUT" | grep -q 'OK' && ok "restore OK" || bad "restore OK" "$OUT"

echo "== H5: restore discards a stale WAL =="
python3 - "$DB" <<'PY'
import os, sqlite3, sys
c = sqlite3.connect(sys.argv[1], isolation_level=None)
c.execute("PRAGMA journal_mode=WAL")
c.execute("INSERT INTO meta(key,value) VALUES('after_backup','1')")
os._exit(0)
PY
if [ -e "$DB-wal" ] || [ -e "$DB-shm" ]; then ok "stale WAL created"; else bad "stale WAL created" "no WAL left by the writer"; fi
$JQ --db "$DB" --socket "$SOCK" restore "$TD/bak.db" >/dev/null 2>&1 \
  && ok "restore with stale WAL" || bad "restore with stale WAL" "restore failed"
if [ -e "$DB-wal" ] || [ -e "$DB-shm" ]; then bad "stale WAL removed" "still present"; else ok "stale WAL removed"; fi
python3 - "$DB" <<'PY'
import sqlite3, sys
c = sqlite3.connect(sys.argv[1])
rows = list(c.execute("SELECT value FROM meta WHERE key='after_backup'"))
raise SystemExit(0 if not rows else 1)
PY
[ $? -eq 0 ] && ok "post-backup row did not reappear" || bad "post-backup row" "resurrected"

echo "== M16: default backup under DB dir =="
$JQ --db "$DB" backup >"$TD/bakout.txt" 2>&1
grep -q "$TD/backups" "$TD/bakout.txt" && ok "backup dir" || bad "backup dir" "$(cat "$TD/bakout.txt")"

echo "== H1: non-zero exit is permanent (no retry) =="
TD2="$TD/h1"; mkdir -p "$TD2/root" "$TD2/defs"
DB2="$TD2/jobque.db"; $BIN/jqinit --db "$DB2" >/dev/null
cat >"$TD2/fail.yaml" <<'YAML'
apiVersion: jobque/v1
kind: Job
metadata: { name: fail-once }
spec:
  class: batch
  retryLimit: 3
  steps: [{name: x, image: alpine, command: ["/bin/sh", "-c", "exit 7"]}]
YAML
JID=$($JQ --db "$DB2" submit "$TD2/fail.yaml" | awk '{print $2}')
JOBQUE_RUNNER=local "$BIN/jobqd" --db "$DB2" --socket "$TD2/sock" --allowed-root "$TD2/root" \
  --catalog-dir "$TD2/defs" --allow-local-runner --poll-interval 0.2 --metrics "$TD2/m.prom" >"$TD2/log" 2>&1 &
P2=$!
for i in $(seq 1 50); do [ -S "$TD2/sock" ] && break; sleep 0.1; done
STATE=""; for i in $(seq 1 80); do STATE=$($JQ --db "$DB2" list | awk -v j="$JID" '$1==j {print $4; exit}'); [ -n "$STATE" ] && [ "$STATE" != Q ] && [ "$STATE" != R ] && break; sleep 0.1; done
ATT=$($JQ --db "$DB2" list | awk -v j="$JID" '$1==j {print $6; exit}')
kill "$P2" 2>/dev/null; wait "$P2" 2>/dev/null || true
[ "$STATE" = A ] && [ "${ATT%%/*}" = 0 ] && ok "permanent failure not retried" || bad "permanent failure" "state=$STATE attempt=$ATT"

echo "RESULT: $([ $FAIL -eq 0 ] && echo ALL_PASS || echo SOME_FAIL)"
exit $FAIL
