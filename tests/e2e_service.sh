#!/usr/bin/env bash
# Real web-service E2E: start a container job, reach its published port over
# HTTP, then terminate it through UDS and verify cleanup.
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN="$ROOT/target/debug"
TD="$(mktemp -d)"
FAIL=0
cleanup() { [ -n "${JQD_PID:-}" ] && kill "$JQD_PID" 2>/dev/null || true; rm -rf "$TD"; }
trap cleanup EXIT
ok()  { echo "PASS $1"; }
bad() { echo "FAIL $1"; FAIL=1; }

PORT=$(python3 - <<'PY'
import socket
s=socket.socket(); s.bind(('127.0.0.1',0)); print(s.getsockname()[1]); s.close()
PY
)
DB="$TD/db"; SOCK="$TD/sock"
mkdir -p "$TD/root" "$TD/defs"
"$BIN/jqinit" --db "$DB" >/dev/null

cat >"$TD/web.yaml" <<YAML
apiVersion: jobque/v1
kind: Job
metadata: { name: web-demo }
spec:
  class: batch
  service: true
  output: /out/service.log
  steps:
    - name: web
      image: python:3.12-alpine
      pullPolicy: never
      network: bridge
      ports:
        - "127.0.0.1:${PORT}:80/tcp"
      command: ["python3", "-m", "http.server", "80", "--bind", "0.0.0.0"]
YAML

echo "== policy rejects 0.0.0.0 by default =="
sed "s/127.0.0.1:${PORT}/0.0.0.0:${PORT}/" "$TD/web.yaml" >"$TD/web-public.yaml"
"$BIN/jobqtop" --db "$DB" dry-run "$TD/web-public.yaml" >/dev/null 2>&1 \
  && bad "0.0.0.0 rejected by default" || ok "0.0.0.0 rejected by default"

echo "== submit service job =="
JID=$("$BIN/jobqtop" --db "$DB" --allowed-root "$TD/root" submit "$TD/web.yaml" | awk '{print $2}')
echo "job=$JID port=$PORT"

"$BIN/jobqd" --db "$DB" --socket "$SOCK" --allowed-root "$TD/root" \
  --catalog-dir "$TD/defs" --poll-interval 0.2 --metrics "$TD/m.prom" >"$TD/jobqd.log" 2>&1 &
JQD_PID=$!
for i in $(seq 1 50); do [ -S "$SOCK" ] && break; sleep 0.1; done

STATE=""; for i in $(seq 1 100); do
  STATE=$("$BIN/jobqtop" --db "$DB" list | awk -v j="$JID" '$1==j {print $4; exit}')
  [ "$STATE" = R ] && break; sleep 0.1
done
[ "$STATE" = R ] && ok "service job running" || bad "service job running ($STATE)"

echo "== HTTP reachability =="
HTTP_OK=0
for i in $(seq 1 60); do
  CODE=$(python3 - "$PORT" <<'PY'
import sys, urllib.request
try:
    with urllib.request.urlopen("http://127.0.0.1:%s/" % sys.argv[1], timeout=1) as r:
        print(r.status)
except Exception as e:
    print("000")
PY
)
  [ "$CODE" = 200 ] && HTTP_OK=1 && break
  sleep 0.5
done
[ $HTTP_OK -eq 1 ] && ok "HTTP 200 from published port" || bad "HTTP reachability"

echo "== UDS terminate and cleanup =="
python3 - "$SOCK" "$JID" <<'PY'
import socket,sys
s=socket.socket(socket.AF_UNIX,socket.SOCK_STREAM); s.connect(sys.argv[1])
s.sendall(("KILL %s\n"%sys.argv[2]).encode())
print(s.recv(256).decode().strip())
PY
sleep 1
STATE=$("$BIN/jobqtop" --db "$DB" list | awk -v j="$JID" '$1==j {print $4; exit}')
[ "$STATE" != R ] && ok "service terminated (state=$STATE)" || bad "service still running"
if docker ps -a --format '{{.Names}}' | grep -q "jq_"; then bad "container cleaned up"; else ok "container cleaned up"; fi

echo "== service job with run -itd (detach + tty) =="
PORT2=$(python3 - <<'PY'
import socket
s=socket.socket(); s.bind(('127.0.0.1',0)); print(s.getsockname()[1]); s.close()
PY
)
cat >"$TD/web-tty.yaml" <<YAML
apiVersion: jobque/v1
kind: Job
metadata: { name: web-tty }
spec:
  class: batch
  service: true
  output: /out/service-tty.log
  steps:
    - name: web
      image: python:3.12-alpine
      pullPolicy: never
      network: bridge
      ports:
        - "127.0.0.1:${PORT2}:80/tcp"
      run: "-itd"
      command: ["python3", "-m", "http.server", "80", "--bind", "0.0.0.0"]
YAML

JID2=$("$BIN/jobqtop" --db "$DB" --allowed-root "$TD/root" submit "$TD/web-tty.yaml" | awk '{print $2}')
STATE2=""
for i in $(seq 1 100); do
  STATE2=$("$BIN/jobqtop" --db "$DB" list | awk -v j="$JID2" '$1==j {print $4; exit}')
  [ "$STATE2" = R ] && break
  sleep 0.1
done
[ "$STATE2" = R ] && ok "service job with -itd running" || bad "service job with -itd running ($STATE2)"

CID=""
for i in $(seq 1 100); do
  CID=$(docker ps -q --filter "label=jobque.job_id=$JID2" | head -1)
  [ -n "$CID" ] && break
  sleep 0.2
done
if [ -n "$CID" ]; then
  TTY=$(docker inspect -f '{{.Config.Tty}}' "$CID")
  OPEN=$(docker inspect -f '{{.Config.OpenStdin}}' "$CID")
  [ "$TTY" = true ] && [ "$OPEN" = true ] && ok "container has TTY and open stdin" || bad "container TTY/open-stdin ($TTY/$OPEN)"
else
  bad "container for -itd job not found"
fi

python3 - "$SOCK" "$JID2" <<'PY'
import socket,sys
s=socket.socket(socket.AF_UNIX,socket.SOCK_STREAM); s.connect(sys.argv[1])
s.sendall(("KILL %s\n"%sys.argv[2]).encode())
print(s.recv(256).decode().strip())
PY
sleep 1
STATE2=$("$BIN/jobqtop" --db "$DB" list | awk -v j="$JID2" '$1==j {print $4; exit}')
[ "$STATE2" != R ] && ok "ttyd service terminated" || bad "ttyd service still running"

echo "== service job without ports (detached worker) =="
cat >"$TD/worker.yaml" <<'YAML'
apiVersion: jobque/v1
kind: Job
metadata: { name: worker-no-ports }
spec:
  class: batch
  service: true
  output: /out/service-worker.log
  steps:
    - name: worker
      image: alpine:latest
      pullPolicy: never
      network: none
      run: "-it"
      command: ["sleep", "infinity"]
YAML

JID3=$("$BIN/jobqtop" --db "$DB" --allowed-root "$TD/root" submit "$TD/worker.yaml" | awk '{print $2}')
STATE3=""
for i in $(seq 1 100); do
  STATE3=$("$BIN/jobqtop" --db "$DB" list | awk -v j="$JID3" '$1==j {print $4; exit}')
  [ "$STATE3" = R ] && break
  sleep 0.1
done
[ "$STATE3" = R ] && ok "service without ports running" || bad "service without ports running ($STATE3)"

CID3=""
for i in $(seq 1 100); do
  CID3=$(docker ps -q --filter "label=jobque.job_id=$JID3" | head -1)
  [ -n "$CID3" ] && break
  sleep 0.2
done
if [ -n "$CID3" ]; then
  PUB=$(docker inspect -f '{{len .HostConfig.PortBindings}}' "$CID3")
  [ "$PUB" = 0 ] && ok "no published ports" || bad "unexpected published ports ($PUB)"
else
  bad "container for no-ports service not found"
fi

python3 - "$SOCK" "$JID3" <<'PY'
import socket,sys
s=socket.socket(socket.AF_UNIX,socket.SOCK_STREAM); s.connect(sys.argv[1])
s.sendall(("KILL %s\n"%sys.argv[2]).encode())
print(s.recv(256).decode().strip())
PY
sleep 1
STATE3=$("$BIN/jobqtop" --db "$DB" list | awk -v j="$JID3" '$1==j {print $4; exit}')
[ "$STATE3" != R ] && ok "no-ports service terminated (state=$STATE3)" || bad "no-ports service still running"

echo "== service job from a pasted docker run line (--rm, no command) =="
cat >"$TD/bare-shell.yaml" <<'YAML'
apiVersion: jobque/v1
kind: Job
metadata: { name: bare-shell }
spec:
  class: batch
  service: true
  output: /out/service-bare.log
  steps:
    - name: shell
      pullPolicy: never
      network: none
      run: "docker run -it --rm --entrypoint /bin/sh alpine:latest"
YAML

JID4=$("$BIN/jobqtop" --db "$DB" --allowed-root "$TD/root" submit "$TD/bare-shell.yaml" | awk '{print $2}')
STATE4=""
for i in $(seq 1 100); do
  STATE4=$("$BIN/jobqtop" --db "$DB" list | awk -v j="$JID4" '$1==j {print $4; exit}')
  [ "$STATE4" = R ] && break
  sleep 0.1
done
[ "$STATE4" = R ] && ok "bare-shell service running" || bad "bare-shell service running ($STATE4)"

CID4=""
for i in $(seq 1 100); do
  CID4=$(docker ps -q --filter "label=jobque.job_id=$JID4" | head -1)
  [ -n "$CID4" ] && break
  sleep 0.2
done
if [ -n "$CID4" ]; then
  TTY4=$(docker inspect -f '{{.Config.Tty}}' "$CID4")
  OPEN4=$(docker inspect -f '{{.Config.OpenStdin}}' "$CID4")
  CMD4=$(docker inspect -f '{{json .Config.Cmd}}' "$CID4")
  [ "$TTY4" = true ] && [ "$OPEN4" = true ] && ok "bare shell has TTY and open stdin" || bad "bare shell TTY/open-stdin ($TTY4/$OPEN4)"
  [ "$CMD4" = null ] && ok "no command argv (image entrypoint only)" || bad "unexpected command argv ($CMD4)"
else
  bad "container for bare-shell job not found"
fi

python3 - "$SOCK" "$JID4" <<'PY'
import socket,sys
s=socket.socket(socket.AF_UNIX,socket.SOCK_STREAM); s.connect(sys.argv[1])
s.sendall(("KILL %s\n"%sys.argv[2]).encode())
print(s.recv(256).decode().strip())
PY
sleep 1
STATE4=$("$BIN/jobqtop" --db "$DB" list | awk -v j="$JID4" '$1==j {print $4; exit}')
[ "$STATE4" != R ] && ok "bare-shell service terminated (state=$STATE4)" || bad "bare-shell service still running"

echo "RESULT: $([ $FAIL -eq 0 ] && echo ALL_PASS || echo SOME_FAIL)"
exit $FAIL
