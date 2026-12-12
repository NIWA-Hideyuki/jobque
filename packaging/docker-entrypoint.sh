#!/bin/sh
# Container entrypoint: initialize the DB once, then exec jobqd so signals and
# the container exit code belong to the daemon itself.
set -eu
DB="${JOBQUE_DB:-/var/lib/jobque/jobque.db}"
SOCKET="${JOBQUE_SOCKET:-/var/lib/jobque/jobqd.sock}"
ROOT="${JOBQUE_ROOT:-/srv/jobque}"
CATALOG="${JOBQUE_CATALOG:-/etc/jobque/defs}"
METRICS="${JOBQUE_METRICS:-$(dirname "$DB")/metrics.prom}"

if [ ! -f "$DB" ]; then
  jqinit --db "$DB"
fi

set -- --db "$DB" --socket "$SOCKET" --allowed-root "$ROOT" --catalog-dir "$CATALOG" --metrics "$METRICS" "$@"
if [ -n "${JOBQUE_HTTP:-}" ]; then
  set -- "$@" --http-listen "$JOBQUE_HTTP" --allow-public-api
fi
if [ -n "${JOBQUE_TOKENS:-}" ]; then
  set -- "$@" --api-token-file "$JOBQUE_TOKENS"
fi
if [ -n "${JOBQUE_NOTIFY_WEBHOOK:-}" ]; then
  set -- "$@" --notify-webhook "$JOBQUE_NOTIFY_WEBHOOK"
fi
if [ -n "${JOBQUE_NOTIFY_EMAIL:-}" ]; then
  set -- "$@" --notify-email "$JOBQUE_NOTIFY_EMAIL"
fi
exec jobqd "$@"
