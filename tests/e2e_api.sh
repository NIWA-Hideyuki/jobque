#!/usr/bin/env bash
# HTTP API, Python SDK, token roles, dsn templates, dependencies, step resume
# and terminal notifications. Local runner only; no Docker daemon required.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN="$ROOT/target/debug"
TD="$(mktemp -d)"
PORT="$(python3 - <<'PY'
import socket
s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1]); s.close()
PY
)"
HOOK_PORT="$(python3 - <<'PY'
import socket
s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1]); s.close()
PY
)"
cleanup() {
  [ -n "${JQD_PID:-}" ] && kill "$JQD_PID" 2>/dev/null || true
  [ -n "${HOOK_PID:-}" ] && kill "$HOOK_PID" 2>/dev/null || true
  wait "${JQD_PID:-}" 2>/dev/null || true
  wait "${HOOK_PID:-}" 2>/dev/null || true
  rm -rf "$TD"
}
trap cleanup EXIT

DB="$TD/state/jobque.db"
SOCK="$TD/state/jobqd.sock"
CAT="$TD/defs"
ALLOWED="$TD/root"
mkdir -p "$CAT" "$ALLOWED" "$TD/state" "$TD/secrets"
chmod 700 "$TD/secrets"
printf 's3cr3t-value\n' > "$TD/secrets/api_token"
chmod 600 "$TD/secrets/api_token"
cat > "$TD/tokens.json" <<'JSON'
[
 {"name":"ci","token":"ci-token-0123456789abcdef","role":"submit","secrets":["api_token"]},
 {"name":"limited","token":"limited-token-0123456789abcdef","role":"submit"},
 {"name":"viewer","token":"view-token-0123456789abcdef","role":"view"},
 {"name":"root","token":"admin-token-0123456789abcdef","role":"admin"}
]
JSON
chmod 600 "$TD/tokens.json"

cat > "$TD/catcher.py" <<'PY'
import http.server, sys
out = sys.argv[1]
class H(http.server.BaseHTTPRequestHandler):
    def do_POST(self):
        n = int(self.headers.get("Content-Length", "0"))
        body = self.rfile.read(n)
        with open(out, "ab") as f:
            f.write(body + b"\n")
        self.send_response(204); self.end_headers()
    def log_message(self, *a): pass
http.server.HTTPServer(("127.0.0.1", int(sys.argv[2])), H).serve_forever()
PY
python3 "$TD/catcher.py" "$TD/hooks.ndjson" "$HOOK_PORT" &
HOOK_PID=$!

"$BIN/jqinit" --db "$DB" >/dev/null
JOBQUE_RUNNER=local "$BIN/jobqd" --db "$DB" --socket "$SOCK" --allowed-root "$ALLOWED" \
  --catalog-dir "$CAT" --allow-local-runner --poll-interval 0.2 --metrics "$TD/metrics.prom" \
  --dep-scan-interval 0.2 --dep-grace-seconds 1 \
  --http-listen "127.0.0.1:$PORT" --api-token-file "$TD/tokens.json" --secrets-dir "$TD/secrets" \
  --notify-webhook "http://127.0.0.1:$HOOK_PORT/hook" --notify-on success,failure,dependency,stuck \
  >"$TD/jobqd.log" 2>&1 &
JQD_PID=$!
BASE="http://127.0.0.1:$PORT"
for _ in $(seq 1 100); do
  curl -fsS "$BASE/healthz" >/dev/null 2>&1 && break
  sleep 0.1
done
curl -fsS "$BASE/healthz" | grep -q '"status":"ok"'

api() { # method path token [body-file]
  local m="$1" p="$2" t="$3" f="${4:-}"
  if [ -n "$f" ]; then
    curl -sS -H "Authorization: Bearer $t" -X "$m" --data-binary @"$f" "$BASE$p"
  else
    curl -sS -H "Authorization: Bearer $t" -X "$m" "$BASE$p"
  fi
}
code() { # method path token [body-file]
  local m="$1" p="$2" t="$3" f="${4:-}"
  if [ -n "$f" ]; then
    curl -s -o /dev/null -w '%{http_code}' -H "Authorization: Bearer $t" -X "$m" --data-binary @"$f" "$BASE$p"
  else
    curl -s -o /dev/null -w '%{http_code}' -H "Authorization: Bearer $t" -X "$m" "$BASE$p"
  fi
}
wait_state() {
  local id="$1" want="$2" i st
  for i in $(seq 1 400); do
    st=$(api GET "/v1/jobs/$id" "view-token-0123456789abcdef" | python3 -c 'import json,sys;print(json.load(sys.stdin)["state"])')
    [ "$st" = "$want" ] && { echo "$st"; return 0; }
    sleep 0.1
  done
  echo "timeout waiting for $id=$want (last $st)" >&2
  return 1
}

echo "== auth and roles =="
[ "$(curl -s -o /dev/null -w '%{http_code}' "$BASE/v1/jobs")" = "401" ]
[ "$(code GET /v1/jobs view-token-0123456789abcdef)" = "200" ]

cat > "$TD/ok.yaml" <<'YAML'
apiVersion: jobque/v1
kind: Job
metadata: { name: api-ok }
spec:
  output: /out/{job_id}.log
  steps:
    - image: alpine
      command: ["/bin/sh", "-c", "echo api-ok"]
YAML
[ "$(code POST /v1/jobs view-token-0123456789abcdef "$TD/ok.yaml")" = "403" ]
[ "$(code POST /v1/jobs ci-token-0123456789abcdef "$TD/ok.yaml")" = "201" ]

echo "== python sdk submit/wait =="
PYTHONPATH="$ROOT/sdk/python" BASE="$BASE" TOKEN="ci-token-0123456789abcdef" python3 - <<'PY'
import os
from jobque_sdk import Client
c = Client(os.environ["BASE"], token=os.environ["TOKEN"])
ids = c.submit_yaml(
    "apiVersion: jobque/v1\nkind: Job\nmetadata: {name: sdk}\n"
    "spec:\n  steps:\n    - image: alpine\n      command: ['/bin/sh','-c','echo sdk']\n"
)
job = c.wait(ids[0], timeout=30)
assert job["state"] == "A" and job["exit_status"] == 0, job
assert any(q["class"] == "batch" for q in c.queues())
assert "jobque_jobs" in c.metrics()
print("sdk ok", ids[0])
PY

echo "== dsn template {index}/{date} =="
cat > "$TD/array.yaml" <<'YAML'
apiVersion: jobque/v1
kind: Job
metadata: { name: array-tmpl }
spec:
  output: /out/{index}-{date}.log
  array: { count: 2, start: 5 }
  steps:
    - image: alpine
      command: ["/bin/sh", "-c", "echo idx=$JOBQUE_ARRAY_INDEX"]
YAML
AR=$(api POST /v1/jobs ci-token-0123456789abcdef "$TD/array.yaml")
A1=$(python3 -c 'import json,sys;print(json.load(sys.stdin)["ids"][0])' <<<"$AR")
A2=$(python3 -c 'import json,sys;print(json.load(sys.stdin)["ids"][1])' <<<"$AR")
wait_state "$A1" A >/dev/null
wait_state "$A2" A >/dev/null
TODAY=$(date -u +%F)
grep -q 'idx=5' "$ALLOWED/out/5-$TODAY.log"
grep -q 'idx=6' "$ALLOWED/out/6-$TODAY.log"

echo "== dependsOn =="
cat > "$TD/a.yaml" <<'YAML'
apiVersion: jobque/v1
kind: Job
metadata: { name: dep-a }
spec:
  output: /out/a.log
  steps:
    - image: alpine
      command: ["/bin/sh", "-c", "echo a; sleep 1"]
YAML
cat > "$TD/b.yaml" <<'YAML'
apiVersion: jobque/v1
kind: Job
metadata: { name: dep-b }
spec:
  dependsOn: [a]
  output: /out/b.log
  steps:
    - image: alpine
      command: ["/bin/sh", "-c", "echo b"]
YAML
"$BIN/jobqtop" --db "$DB" --allowed-root "$ALLOWED" --catalog-dir "$CAT" submit "$TD/b.yaml" --def-id b >/dev/null
BID=$("$BIN/jobqtop" --db "$DB" list | awk '$2=="dep-b" {print $1}' | tail -1)
sleep 1
[ "$("$BIN/jobqtop" --db "$DB" list | awk -v j="$BID" '$1==j {print $4}')" = "Q" ]
"$BIN/jobqtop" --db "$DB" explain "$BID" | grep -q 'waiting for definition a'
"$BIN/jobqtop" --db "$DB" --allowed-root "$ALLOWED" --catalog-dir "$CAT" submit "$TD/a.yaml" --def-id a >/dev/null
wait_state "$BID" A >/dev/null
grep -q '^b$' "$ALLOWED/out/b.log"

echo "== step resume after a transient failure =="
cat > "$TD/resume.yaml" <<'YAML'
apiVersion: jobque/v1
kind: Job
metadata: { name: resume }
spec:
  timeoutSeconds: 1
  retryLimit: 1
  output: /out/resume.log
  steps:
    - name: first
      image: alpine
      command: ["/bin/sh", "-c", "echo run >> first.count; echo step1"]
    - name: second
      image: alpine
      command: ["/bin/sh", "-c", "if [ ! -f flag ]; then touch flag; sleep 2; else cat first.count > \"$JOBQUE_OUTPUT_PATH\"; fi"]
YAML
RR=$(api POST /v1/jobs ci-token-0123456789abcdef "$TD/resume.yaml")
RID=$(python3 -c 'import json,sys;print(json.load(sys.stdin)["ids"][0])' <<<"$RR")
wait_state "$RID" A >/dev/null
api GET "/v1/jobs/$RID" "view-token-0123456789abcdef" | python3 -c '
import json,sys
j=json.load(sys.stdin)
assert j["attempt"] == 2, j
assert j["resume_step"] == 2, j
assert j["exit_status"] == 0, j
'
[ "$(cat "$ALLOWED/out/resume.log")" = "run" ]

echo "== secret file injection =="
cat > "$TD/secret.yaml" <<'YAML'
apiVersion: jobque/v1
kind: Job
metadata: { name: secret }
spec:
  output: /out/secret.log
  steps:
    - image: alpine
      command: ["/bin/sh", "-c", "printf '%s' \"$API_TOKEN\" > \"$JOBQUE_OUTPUT_PATH\""]
      secrets:
        API_TOKEN: api_token
YAML
SR=$(api POST /v1/jobs ci-token-0123456789abcdef "$TD/secret.yaml")
[ "$(code POST /v1/jobs limited-token-0123456789abcdef "$TD/secret.yaml")" = "403" ] \
  && echo "secret not enabled for limited token: 403" \
  || { echo "limited token used a secret without its allowlist" >&2; exit 1; }
SID=$(python3 -c 'import json,sys;print(json.load(sys.stdin)["ids"][0])' <<<"$SR")
wait_state "$SID" A >/dev/null
[ "$(cat "$ALLOWED/out/secret.log")" = "s3cr3t-value" ]
python3 - "$DB" "$SID" <<'PY'
import sqlite3, sys
con = sqlite3.connect(sys.argv[1])
steps = con.execute("SELECT steps,environment FROM jobs WHERE job_id=?", (sys.argv[2],)).fetchone()
blob = (steps[0] or "") + (steps[1] or "")
assert "s3cr3t-value" not in blob, "secret value leaked into the job row"
print("secret value absent from DB")
PY

echo "== terminal notifications =="
cat > "$TD/fail.yaml" <<'YAML'
apiVersion: jobque/v1
kind: Job
metadata: { name: notify-fail }
spec:
  steps:
    - image: alpine
      command: ["/bin/sh", "-c", "echo boom >&2; exit 1"]
YAML
FR=$(api POST /v1/jobs ci-token-0123456789abcdef "$TD/fail.yaml")
FID=$(python3 -c 'import json,sys;print(json.load(sys.stdin)["ids"][0])' <<<"$FR")
wait_state "$FID" A >/dev/null
for _ in $(seq 1 100); do
  grep -q "$FID" "$TD/hooks.ndjson" 2>/dev/null && break
  sleep 0.1
done
python3 - "$TD/hooks.ndjson" "$RID" "$FID" <<'PY'
import json, sys
lines = [json.loads(x) for x in open(sys.argv[1]) if x.strip()]
events = {x["event"] for x in lines}
assert "success" in events, events
assert "failure" in events, events
assert all("text" in x and "job_id" in x for x in lines), lines
ids = {x["job_id"] for x in lines}
assert sys.argv[2] in ids and sys.argv[3] in ids, ids
print("notifications ok", sorted(events))
PY

echo "== dependency notification event =="
cat > "$TD/dep_parent.yaml" <<'YAML'
apiVersion: jobque/v1
kind: Job
metadata: { name: dep-parent-fail }
spec:
  steps:
    - image: alpine
      command: ["/bin/sh", "-c", "exit 1"]
YAML
DP=$(("$BIN/jobqtop" --db "$DB" --allowed-root "$ALLOWED" --catalog-dir "$CAT" \
  submit "$TD/dep_parent.yaml" --def-id dep-parent-fail) | awk '{print $2}')
wait_state "$DP" A >/dev/null
cat > "$TD/dep_child.yaml" <<'YAML'
apiVersion: jobque/v1
kind: Job
metadata: { name: dep-child-fail }
spec:
  dependsOn: [dep-parent-fail]
  onDependencyFailure: fail
  steps:
    - image: alpine
      command: ["/bin/true"]
YAML
DC=$(("$BIN/jobqtop" --db "$DB" --allowed-root "$ALLOWED" --catalog-dir "$CAT" \
  submit "$TD/dep_child.yaml" --def-id dep-child-fail) | awk '{print $2}')
wait_state "$DC" A >/dev/null
python3 - "$DB" "$DC" <<'PY'
import sqlite3, sys
con = sqlite3.connect("file:" + sys.argv[1] + "?mode=ro", uri=True)
exit_status = con.execute("SELECT exit_status FROM jobs WHERE job_id=?", (sys.argv[2],)).fetchone()[0]
assert exit_status == 125, exit_status
PY
for _ in $(seq 1 100); do
  grep -q "$DC" "$TD/hooks.ndjson" 2>/dev/null && break
  sleep 0.1
done
python3 - "$TD/hooks.ndjson" "$DC" <<'PY'
import json, sys
lines = [json.loads(x) for x in open(sys.argv[1]) if x.strip()]
events = {(x.get("event"), x.get("job_id")) for x in lines}
assert ("dependency", sys.argv[2]) in events, events
PY

echo "== cancel a held job =="
cat > "$TD/held.yaml" <<'YAML'
apiVersion: jobque/v1
kind: Job
metadata: { name: held }
spec:
  hold: true
  steps:
    - image: alpine
      command: ["/bin/true"]
YAML
HR=$(api POST /v1/jobs ci-token-0123456789abcdef "$TD/held.yaml")
HID=$(python3 -c 'import json,sys;print(json.load(sys.stdin)["ids"][0])' <<<"$HR")
[ "$(api GET "/v1/jobs/$HID" "view-token-0123456789abcdef" | python3 -c 'import json,sys;print(json.load(sys.stdin)["state"])')" = "H" ]
api POST "/v1/jobs/$HID/cancel" ci-token-0123456789abcdef >/dev/null
[ "$(api GET "/v1/jobs/$HID" "view-token-0123456789abcdef" | python3 -c 'import json,sys;print(json.load(sys.stdin)["state"])')" = "A" ]

echo "E2E API OK"
