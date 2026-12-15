#!/usr/bin/env bash
# E2E with the real Docker runner (requires a local docker daemon + alpine image).
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN="$ROOT/target/debug"
TD="$(mktemp -d)"
trap 'if [ -n "${JQD_PID:-}" ]; then kill "$JQD_PID" 2>/dev/null || true; fi; if [ -n "${VOL:-}" ]; then docker volume rm "$VOL" >/dev/null 2>&1 || true; fi; rm -rf "$TD"' EXIT
DB="$TD/jobque.db"; SOCK="$TD/jobqd.sock"; CAT="$TD/defs"; ALLOWED="$TD/root"
mkdir -p "$CAT" "$ALLOWED"
"$BIN/jqinit" --db "$DB" >/dev/null
cat > "$TD/docker.yaml" <<'YAML'
apiVersion: jobque/v1
kind: Job
metadata: { name: docker-smoke }
spec:
  class: batch
  output: /out/docker.log
  steps:
    - name: main
      image: alpine:latest
      pullPolicy: never
      network: none
      command: ["/bin/sh", "-c", "echo docker-runner-ok"]
YAML
JID=$("$BIN/jobqtop" --db "$DB" submit --allowed-root "$ALLOWED" "$TD/docker.yaml" | awk '{print $2}')
"$BIN/jobqd" --db "$DB" --socket "$SOCK" --allowed-root "$ALLOWED" --catalog-dir "$CAT" \
  --poll-interval 0.2 --metrics "$TD/m.prom" >"$TD/jobqd.log" 2>&1 &
JQD_PID=$!
for i in $(seq 1 50); do [ -S "$SOCK" ] && break; sleep 0.1; done
STATE=""
for i in $(seq 1 150); do
  STATE=$("$BIN/jobqtop" --db "$DB" list | awk -v j="$JID" '$1==j {print $4; exit}')
  [ "$STATE" = "A" ] && break
  sleep 0.2
done
echo "state: $STATE"
cat "$ALLOWED/out/docker.log" 2>/dev/null || true
[ "$STATE" = "A" ]
grep -q docker-runner-ok "$ALLOWED/out/docker.log"

echo "== one-shot job with run: -it (jobqd supplies a pty to the docker CLI) =="
cat > "$TD/docker-it.yaml" <<'YAML'
apiVersion: jobque/v1
kind: Job
metadata: { name: docker-it }
spec:
  class: batch
  output: /out/docker-it.log
  steps:
    - name: main
      image: alpine:latest
      pullPolicy: never
      network: none
      run: "-it"
      command: ["/bin/sh", "-c", "[ -t 0 ] && [ -t 1 ] && echo docker-it-ok && echo uid=$(id -u)"]
YAML
JID2=$("$BIN/jobqtop" --db "$DB" submit --allowed-root "$ALLOWED" "$TD/docker-it.yaml" | awk '{print $2}')
STATE2=""
for i in $(seq 1 150); do
  STATE2=$("$BIN/jobqtop" --db "$DB" list | awk -v j="$JID2" '$1==j {print $4; exit}')
  [ "$STATE2" = "A" ] && break
  sleep 0.2
done
echo "state: $STATE2"
cat "$ALLOWED/out/docker-it.log" 2>/dev/null || true
[ "$STATE2" = "A" ]
grep -q docker-it-ok "$ALLOWED/out/docker-it.log"
# An options-only run line still gets jobque's forced container UID.
grep -q "uid=$(id -u)" "$ALLOWED/out/docker-it.log"

echo "== one-shot job with a complete docker run line (docker's own user/entrypoint) =="
cat > "$TD/docker-raw.yaml" <<'YAML'
apiVersion: jobque/v1
kind: Job
metadata: { name: docker-raw }
spec:
  class: batch
  output: /out/docker-raw.log
  steps:
    - name: main
      pullPolicy: never
      network: none
      run: "--rm alpine:latest /bin/sh -c 'echo raw-uid=$(id -u); echo raw-run-ok'"
YAML
JIDR=$("$BIN/jobqtop" --db "$DB" submit --allowed-root "$ALLOWED" "$TD/docker-raw.yaml" | awk '{print $2}')
STATE_R=""
for i in $(seq 1 150); do
  STATE_R=$("$BIN/jobqtop" --db "$DB" list | awk -v j="$JIDR" '$1==j {print $4; exit}')
  [ "$STATE_R" = "A" ] && break
  sleep 0.2
done
echo "state: $STATE_R"
cat "$ALLOWED/out/docker-raw.log" 2>/dev/null || true
[ "$STATE_R" = "A" ]
grep -q raw-run-ok "$ALLOWED/out/docker-raw.log"
# A complete line uses docker's own image user (alpine is root), exactly like
# `docker run alpine ...`; jobque must not inject --user here.
grep -q "raw-uid=0" "$ALLOWED/out/docker-raw.log"

echo "== detached run line without service: true (promoted to a tracked service) =="
cat > "$TD/docker-detach.yaml" <<'YAML'
apiVersion: jobque/v1
kind: Job
metadata: { name: docker-detach }
spec:
  class: batch
  output: /out/docker-detach.log
  steps:
    - name: main
      pullPolicy: never
      network: none
      run: "-itd alpine:latest sleep 300"
YAML
JIDD=$("$BIN/jobqtop" --db "$DB" submit --allowed-root "$ALLOWED" "$TD/docker-detach.yaml" | awk '{print $2}')
STATE_D=""
for i in $(seq 1 150); do
  STATE_D=$("$BIN/jobqtop" --db "$DB" list | awk -v j="$JIDD" '$1==j {print $4; exit}')
  [ "$STATE_D" = "R" ] && break
  sleep 0.2
done
echo "state: $STATE_D"
[ "$STATE_D" = "R" ]
CID_D=""
for i in $(seq 1 50); do
  CID_D=$(docker ps --no-trunc --filter label=jobque.job_id="$JIDD" --format '{{.ID}}' | head -1)
  [ -n "$CID_D" ] && break
  sleep 0.2
done
echo "container: $CID_D"
[ -n "$CID_D" ]
# The service owns the container: its id is recorded so jobqtop can attach.
CID_ROW=$(python3 - "$DB" "$JIDD" <<'PY'
import sqlite3, sys
con = sqlite3.connect(sys.argv[1])
row = con.execute("select coalesce(container_id,''), service from jobs where job_id=?", (sys.argv[2],)).fetchone()
print(f"{row[0]} {row[1]}")
PY
)
echo "db: $CID_ROW"
[ "${CID_ROW%% *}" = "$CID_D" ]
[ "${CID_ROW##* }" = "1" ]
docker inspect -f 'Tty={{.Config.Tty}} OpenStdin={{.Config.OpenStdin}}' "$CID_D" | grep -q "Tty=true OpenStdin=true"
# A complete docker run line keeps docker's own sandbox: no forced cap-drop.
CAPDROP=$(docker inspect -f '{{json .HostConfig.CapDrop}}' "$CID_D")
echo "capdrop: $CAPDROP"
[ "$CAPDROP" = "null" ] || [ "$CAPDROP" = "[]" ]
python3 - "$SOCK" "$JIDD" <<'PY'
import socket, sys
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.connect(sys.argv[1])
s.sendall(("KILL %s\n" % sys.argv[2]).encode())
print(s.recv(200).decode().strip())
PY
sleep 3
[ "$(docker ps -aq --filter label=jobque.job_id="$JIDD" | wc -l)" = "0" ]

echo "== one-shot job with run: --entrypoint (definition overrides the entrypoint) =="
cat > "$TD/docker-entrypoint.yaml" <<'YAML'
apiVersion: jobque/v1
kind: Job
metadata: { name: docker-entrypoint }
spec:
  class: batch
  output: /out/docker-entrypoint.log
  steps:
    - name: main
      image: alpine:latest
      pullPolicy: never
      network: none
      run: "--entrypoint /bin/sh"
      command: ["-c", "echo entrypoint-ok"]
YAML
JIDE=$("$BIN/jobqtop" --db "$DB" submit --allowed-root "$ALLOWED" "$TD/docker-entrypoint.yaml" | awk '{print $2}')
STATE_E=""
for i in $(seq 1 150); do
  STATE_E=$("$BIN/jobqtop" --db "$DB" list | awk -v j="$JIDE" '$1==j {print $4; exit}')
  [ "$STATE_E" = "A" ] && break
  sleep 0.2
done
echo "state: $STATE_E"
cat "$ALLOWED/out/docker-entrypoint.log" 2>/dev/null || true
[ "$STATE_E" = "A" ]
grep -q entrypoint-ok "$ALLOWED/out/docker-entrypoint.log"

echo "== one-shot job with run: -u (definition selects a non-root container UID) =="
cat > "$TD/docker-user.yaml" <<'YAML'
apiVersion: jobque/v1
kind: Job
metadata: { name: docker-user }
spec:
  class: batch
  output: /out/docker-user.log
  steps:
    - name: main
      image: alpine:latest
      pullPolicy: never
      network: none
      run: "-u 1234:1234"
      command: ["/bin/sh", "-c", "echo uid=$(id -u) gid=$(id -g)"]
YAML
JIDU=$("$BIN/jobqtop" --db "$DB" submit --allowed-root "$ALLOWED" "$TD/docker-user.yaml" | awk '{print $2}')
STATE_U=""
for i in $(seq 1 150); do
  STATE_U=$("$BIN/jobqtop" --db "$DB" list | awk -v j="$JIDU" '$1==j {print $4; exit}')
  [ "$STATE_U" = "A" ] && break
  sleep 0.2
done
echo "state: $STATE_U"
cat "$ALLOWED/out/docker-user.log" 2>/dev/null || true
[ "$STATE_U" = "A" ]
grep -q 'uid=1234 gid=1234' "$ALLOWED/out/docker-user.log"

echo "== one-shot job with a named volume (steps[].volumes) =="
VOL="jobque-e2e-vol-$$"
docker volume create "$VOL" >/dev/null
# Docker creates named volumes root-owned, but the runner uses --user <uid>:<gid>.
docker run --rm --pull never -v "$VOL:/v" alpine:latest chown "$(id -u):$(id -g)" /v
cat > "$TD/docker-volume.yaml" <<YAML
apiVersion: jobque/v1
kind: Job
metadata: { name: docker-volume }
spec:
  class: batch
  output: /out/docker-volume.log
  steps:
    - name: main
      image: alpine:latest
      pullPolicy: never
      network: none
      volumes:
        - $VOL:/data
      command: ["/bin/sh", "-c", "echo volume-ok > /data/probe.txt && cat /data/probe.txt"]
YAML
JID3=$("$BIN/jobqtop" --db "$DB" submit --allowed-root "$ALLOWED" "$TD/docker-volume.yaml" | awk '{print $2}')
STATE3=""
for i in $(seq 1 150); do
  STATE3=$("$BIN/jobqtop" --db "$DB" list | awk -v j="$JID3" '$1==j {print $4; exit}')
  [ "$STATE3" = "A" ] && break
  sleep 0.2
done
echo "state: $STATE3"
cat "$ALLOWED/out/docker-volume.log" 2>/dev/null || true
[ "$STATE3" = "A" ]
grep -q volume-ok "$ALLOWED/out/docker-volume.log"
# The data must survive the container: read the same volume from a new one.
docker run --rm --pull never -v "$VOL:/v:ro" alpine:latest cat /v/probe.txt | grep -q volume-ok
docker volume rm "$VOL" >/dev/null
VOL=""
echo "== one-shot job from a pasted docker run line (--rm, no command) =="
cat > "$TD/docker-run-paste.yaml" <<'YAML'
apiVersion: jobque/v1
kind: Job
metadata: { name: docker-run-paste }
spec:
  class: batch
  output: /out/docker-run-paste.log
  steps:
    - name: main
      pullPolicy: never
      network: none
      run: "docker run --rm --entrypoint /bin/echo alpine:latest"
YAML
JID4=$("$BIN/jobqtop" --db "$DB" submit --allowed-root "$ALLOWED" "$TD/docker-run-paste.yaml" | awk '{print $2}')
STATE4=""
for i in $(seq 1 150); do
  STATE4=$("$BIN/jobqtop" --db "$DB" list | awk -v j="$JID4" '$1==j {print $4; exit}')
  [ "$STATE4" = "A" ] && break
  sleep 0.2
done
echo "state: $STATE4"
EXIT4=$(python3 - "$DB" "$JID4" <<'PY'
import sqlite3, sys
con = sqlite3.connect(sys.argv[1])
row = con.execute("select exit_status from jobs where job_id=?", (sys.argv[2],)).fetchone()
print(row[0] if row else "missing")
PY
)
echo "exit: $EXIT4"
[ "$STATE4" = "A" ]
[ "$EXIT4" = "0" ]
echo "== one-shot job with ordinary docker run options (named volume, -e, --hostname) =="
VOLOPT="jobque-e2e-opt-$$"
docker volume create "$VOLOPT" >/dev/null
# The step runs as the daemon UID; Docker creates the volume root-owned.
docker run --rm --pull never -v "$VOLOPT:/v" alpine:latest chown "$(id -u):$(id -g)" /v
cat > "$TD/docker-options.yaml" <<YAML
apiVersion: jobque/v1
kind: Job
metadata: { name: docker-options }
spec:
  class: batch
  output: /out/docker-options.log
  steps:
    - name: main
      image: alpine:latest
      pullPolicy: never
      network: none
      run: "--env PROBE_ENV=ok --hostname jqoptprobe -v $VOLOPT:/data"
      command: ["/bin/sh", "-c", "echo probe=\$PROBE_ENV host=\$(hostname) && echo opt-mount-ok > /data/probe.txt"]
YAML
JIDO=$("$BIN/jobqtop" --db "$DB" submit --allowed-root "$ALLOWED" "$TD/docker-options.yaml" | awk '{print $2}')
STATE_O=""
for i in $(seq 1 150); do
  STATE_O=$("$BIN/jobqtop" --db "$DB" list | awk -v j="$JIDO" '$1==j {print $4; exit}')
  [ "$STATE_O" = "A" ] && break
  sleep 0.2
done
echo "state: $STATE_O"
cat "$ALLOWED/out/docker-options.log" 2>/dev/null || true
[ "$STATE_O" = "A" ]
grep -q "probe=ok host=jqoptprobe" "$ALLOWED/out/docker-options.log"
docker run --rm --pull never -v "$VOLOPT:/v:ro" alpine:latest cat /v/probe.txt | grep -q opt-mount-ok
docker volume rm "$VOLOPT" >/dev/null
VOLOPT=""

echo "== run options that inject host state are rejected at validation =="
for BAD in "--privileged" "-p 80:80" "-v /etc:/etc" "--network host" "--mount type=bind,src=/etc,dst=/etc" "-u 0:0" "--use-api-socket" "--pid container:jq_1_1_0" "--ipc shareable" "--log-driver syslog" "--label jobque.job_id=1"; do
  cat > "$TD/bad.yaml" <<YAML
apiVersion: jobque/v1
kind: Job
metadata: { name: bad }
spec:
  steps:
    - name: main
      image: alpine:latest
      run: "$BAD"
      command: ["/bin/true"]
YAML
  if "$BIN/jobqtop" --db "$DB" explain --dry-run "$TD/bad.yaml" >/dev/null 2>&1; then
    echo "FAIL: accepted $BAD"
    exit 1
  fi
  echo "rejected: $BAD"
done

echo "== maxRuntimeSeconds stops a running container =="
cat > "$TD/docker-maxrun.yaml" <<'YAML'
apiVersion: jobque/v1
kind: Job
metadata: { name: docker-maxrun }
spec:
  class: batch
  maxRuntimeSeconds: 2
  output: /out/docker-maxrun.log
  steps:
    - name: main
      image: alpine:latest
      pullPolicy: never
      network: none
      command: ["/bin/sh", "-c", "sleep 30"]
YAML
JIDM=$("$BIN/jobqtop" --db "$DB" submit --allowed-root "$ALLOWED" "$TD/docker-maxrun.yaml" | awk '{print $2}')
STATE_M=""
for i in $(seq 1 150); do
  STATE_M=$("$BIN/jobqtop" --db "$DB" list | awk -v j="$JIDM" '$1==j {print $4; exit}')
  [ "$STATE_M" = "A" ] && break
  sleep 0.2
done
echo "state: $STATE_M"
[ "$STATE_M" = "A" ]
"$BIN/jobqtop" --db "$DB" history "$JIDM" | grep -q "max runtime exceeded"
# The container is killed and removed, so it cannot keep running unobserved.
[ "$(docker ps -aq --filter label=jobque.job_id="$JIDM" | wc -l)" = "0" ]

echo "DOCKER E2E OK"
