#!/usr/bin/env bash
# E2E: user-added image allowlist (jobqtop image add/remove) gates execution
# without touching daemon flags. Requires docker + a local ubuntu:latest.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN="$ROOT/target/debug"
TD="$(mktemp -d)"
trap 'if [ -n "${JQD_PID:-}" ]; then kill "$JQD_PID" 2>/dev/null || true; fi; rm -rf "$TD"' EXIT
DB="$TD/jobque.db"; SOCK="$TD/jobqd.sock"; CAT="$TD/defs"; ALLOWED="$TD/root"
mkdir -p "$CAT" "$ALLOWED"
"$BIN/jqinit" --db "$DB" >/dev/null

cat > "$TD/img.yaml" <<'YAML'
apiVersion: jobque/v1
kind: Job
metadata: { name: user-image }
spec:
  class: batch
  output: /out/user-image.log
  steps:
    - name: main
      image: ubuntu:latest
      pullPolicy: never
      network: none
      command: [ "/bin/sh", "-c", "echo user-image-ok" ]
YAML

# 1. dry-run rejects the not-yet-allowed image
if "$BIN/jobqtop" --db "$DB" --allowed-root "$ALLOWED" explain --dry-run "$TD/img.yaml" >/dev/null 2>&1; then
  echo "FAIL: dry-run accepted an unallowed image"; exit 1
fi
echo "dry-run rejected before add: ok"

# 2. image add -> list shows it -> dry-run passes
[ "$("$BIN/jobqtop" --db "$DB" image add ubuntu:latest)" = "added: ubuntu:latest" ]
"$BIN/jobqtop" --db "$DB" image list | grep -q "ubuntu:latest"
[ "$("$BIN/jobqtop" --db "$DB" image add ubuntu:latest)" = "already present: ubuntu:latest" ]
"$BIN/jobqtop" --db "$DB" --allowed-root "$ALLOWED" explain --dry-run "$TD/img.yaml" | grep -q "valid: yes"
echo "dry-run accepted after add: ok"

# 3. image remove -> dry-run rejects again
[ "$("$BIN/jobqtop" --db "$DB" image remove ubuntu:latest)" = "removed: ubuntu:latest" ]
[ "$("$BIN/jobqtop" --db "$DB" image remove ubuntu:latest)" = "not present: ubuntu:latest" ]
if "$BIN/jobqtop" --db "$DB" --allowed-root "$ALLOWED" explain --dry-run "$TD/img.yaml" >/dev/null 2>&1; then
  echo "FAIL: dry-run accepted after remove"; exit 1
fi
echo "dry-run rejected after remove: ok"

# 4. re-add, submit and let the daemon execute it (runtime gate reads the DB)
"$BIN/jobqtop" --db "$DB" image add ubuntu:latest >/dev/null
JID=$("$BIN/jobqtop" --db "$DB" submit --allowed-root "$ALLOWED" "$TD/img.yaml" | awk '{print $2}')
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
[ "$STATE" = "A" ]
grep -q user-image-ok "$ALLOWED/out/user-image.log"
echo "USER-IMAGE E2E OK"
