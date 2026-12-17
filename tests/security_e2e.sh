#!/usr/bin/env bash
# Security regression probes for the hardening pass. Temporary state only.
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN="$ROOT/target/debug"
TD="$(mktemp -d)"
FAIL=0
cleanup() { [ -n "${JQD_PID:-}" ] && kill "$JQD_PID" 2>/dev/null || true; rm -rf "$TD"; }
trap cleanup EXIT
ok()  { echo "PASS $1"; }
bad() { echo "FAIL $1"; FAIL=1; }

DB="$TD/db"; SOCK="$TD/sock"
mkdir -p "$TD/root" "$TD/defs"
"$BIN/jqinit" --db "$DB" >/dev/null || { echo init-failed; exit 1; }
JQ="$BIN/jobqtop"

echo "== image flag injection =="
cat >"$TD/inject.yaml" <<'YAML'
apiVersion: jobque/v1
kind: Job
metadata: { name: inject }
spec:
  class: batch
  steps: [{name: x, image: "--privileged", command: ["alpine", "sh", "-c", "id"]}]
YAML
$JQ --db "$DB" dry-run "$TD/inject.yaml" >/dev/null 2>&1 && bad "image --privileged rejected" || ok "image --privileged rejected"

echo "== run flag injection =="
# Host state injection and tracking-label spoofing must be rejected at
# validation time (the daemon re-parses with the same validator).
for badrun in \
  "--privileged alpine" \
  "--use-api-socket alpine" \
  "--pid container:jq_1_1_0 alpine" \
  "--ipc container:jq_1_1_0 alpine" \
  "--ipc shareable alpine" \
  "--log-driver syslog alpine" \
  "--log-opt syslog-address=unix:///dev/log alpine" \
  "--pids-limit -1 alpine" \
  "--memory 0 alpine" \
  "--cpus 8 alpine" \
  "--storage-opt size=10g alpine" \
  "--oom-kill-disable alpine" \
  "--label jobque.job_id=1 alpine"; do
  cat >"$TD/run-inject.yaml" <<YAML
apiVersion: jobque/v1
kind: Job
metadata: { name: run-inject }
spec:
  class: batch
  steps: [{name: x, run: "$badrun"}]
YAML
  $JQ --db "$DB" --allowed-image alpine dry-run "$TD/run-inject.yaml" >/dev/null 2>&1 \
    && bad "run flag was accepted: $badrun" || ok "run flag rejected: $badrun"
done

# Ordinary options (a non-jobque label, a named volume) still pass.
cat >"$TD/run-ok.yaml" <<'YAML'
apiVersion: jobque/v1
kind: Job
metadata: { name: run-ok }
spec:
  class: batch
  steps: [{name: x, run: "--label team=research -v data:/data alpine"}]
YAML
$JQ --db "$DB" --allowed-image alpine dry-run "$TD/run-ok.yaml" >/dev/null 2>&1 \
  && ok "ordinary run options still accepted" || bad "ordinary run options still accepted"

echo "== dsn symlink traversal =="
echo secret >"$TD/outside"
ln -s "$TD/outside" "$TD/root/link"
cat >"$TD/sym.yaml" <<'YAML'
apiVersion: jobque/v1
kind: Job
metadata: { name: sym }
spec:
  class: batch
  output: /link/x.log
  steps: [{name: x, image: alpine, command: ["/bin/true"]}]
YAML
$JQ --db "$DB" --allowed-root "$TD/root" dry-run "$TD/sym.yaml" >/dev/null 2>&1 && bad "symlink dsn rejected at validation" || ok "symlink dsn rejected at validation"

echo "== env reserved prefix =="
cat >"$TD/env.yaml" <<'YAML'
apiVersion: jobque/v1
kind: Job
metadata: { name: env }
spec:
  class: batch
  steps: [{name: x, image: alpine, command: ["/bin/true"], environment: {JOBQUE_JOB_ID: evil}}]
YAML
$JQ --db "$DB" dry-run "$TD/env.yaml" >/dev/null 2>&1 && bad "reserved env rejected" || ok "reserved env rejected"

echo "== huge array count =="
cat >"$TD/arr.yaml" <<'YAML'
apiVersion: jobque/v1
kind: Job
metadata: { name: arr }
spec:
  class: batch
  steps: [{name: x, image: alpine, command: ["/bin/true"]}]
  array: {count: 999999}
YAML
$JQ --db "$DB" dry-run "$TD/arr.yaml" >/dev/null 2>&1 && bad "array count capped" || ok "array count capped"

echo "== extends traversal =="
cat >"$TD/ext.yaml" <<'YAML'
apiVersion: jobque/v1
kind: Job
metadata: { name: ext }
spec:
  extends: ../../../etc/passwd
  class: batch
  steps: [{name: x, image: alpine, command: ["/bin/true"]}]
YAML
$JQ --db "$DB" dry-run "$TD/ext.yaml" >/dev/null 2>&1 && bad "extends traversal rejected" || ok "extends traversal rejected"

echo "== local runner refuses without flag =="
if JOBQUE_RUNNER=local "$BIN/jobqd" --db "$DB" --socket "$SOCK.noflag" --allowed-root "$TD/root" \
  --catalog-dir "$TD/defs" --poll-interval 0.2 --metrics "$TD/m.prom" >"$TD/noflag.log" 2>&1; then
  bad "local runner requires flag"
else
  ok "local runner requires flag"
fi

echo "== daemon, UDS blocking and file modes =="
JOBQUE_RUNNER=local "$BIN/jobqd" --db "$DB" --socket "$SOCK" --allowed-root "$TD/root" \
  --catalog-dir "$TD/defs" --allow-local-runner --poll-interval 0.2 --metrics "$TD/m.prom" >"$TD/jobqd.log" 2>&1 &
JQD_PID=$!
for i in $(seq 1 50); do [ -S "$SOCK" ] && break; sleep 0.1; done
python3 - "$SOCK" <<'PY'
import socket,sys,time
p=sys.argv[1]
s=socket.socket(socket.AF_UNIX,socket.SOCK_STREAM); s.connect(p); s.sendall(b"PING")
v=socket.socket(socket.AF_UNIX,socket.SOCK_STREAM); v.settimeout(3); v.connect(p); v.sendall(b"PING\n")
t=time.time()
try:
    r=v.recv(64).decode().strip()
    assert r.startswith("OK"), r
    print("PASS UDS non-blocking under silent client")
except Exception as e:
    print("FAIL UDS non-blocking:",e); raise SystemExit(1)
finally:
    s.close(); v.close()
PY
[ $? -eq 0 ] || FAIL=1
MODE=$(stat -c %a "$SOCK"); [ "$MODE" = 600 ] && ok "socket mode 0600" || bad "socket mode 0600 ($MODE)"
DMODE=$(stat -c %a "$(dirname "$SOCK")"); [ "$DMODE" = 700 ] && ok "socket dir 0700" || bad "socket dir 0700 ($DMODE)"

echo "== submitted job output modes =="
cat >"$TD/ok.yaml" <<'YAML'
apiVersion: jobque/v1
kind: Job
metadata: { name: ok }
spec:
  class: batch
  output: /out/log.txt
  steps: [{name: x, image: alpine, command: ["/bin/sh", "-c", "echo hi"]}]
YAML
JID=$($JQ --db "$DB" submit "$TD/ok.yaml" | awk '{print $2}')
for i in $(seq 1 80); do ST=$($JQ --db "$DB" list | awk -v j="$JID" '$1==j {print $4; exit}'); [ "$ST" = A ] && break; sleep 0.1; done
LM=$(stat -c %a "$TD/root/out/log.txt" 2>/dev/null)
[ "$LM" = 600 ] && ok "log mode 0600" || bad "log mode 0600 ($LM)"
SM=$(stat -c %a "$TD/root/.jobque/scratch" 2>/dev/null)
[ "$SM" = 700 ] && ok "scratch mode 0700" || bad "scratch mode 0700 ($SM)"

echo "== backup sidecar and restore =="
$JQ --db "$DB" backup "$TD/bak.db" >/dev/null 2>&1
[ -f "$TD/bak.db.sha256" ] && ok "backup sidecar" || bad "backup sidecar"
kill "$JQD_PID" 2>/dev/null; wait "$JQD_PID" 2>/dev/null || true; unset JQD_PID
rm -f "$TD/bak.db.sha256"
$JQ --db "$DB" restore "$TD/bak.db" >/dev/null 2>&1 && bad "restore requires sidecar" || ok "restore requires sidecar"

echo "RESULT: $([ $FAIL -eq 0 ] && echo ALL_PASS || echo SOME_FAIL)"
exit $FAIL
