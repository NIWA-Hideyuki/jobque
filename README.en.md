# jobque

A single-host job queue for small research and engineering teams. jobque runs
Docker containers as batch jobs or long-lived services, schedules them by class
and priority, and lets you watch and control everything from an htop-style TUI.

It is deliberately **not** a DAG platform, a Kubernetes replacement, or a
distributed cluster scheduler. The target is one Linux box (a workstation or a
lab server) running jobs for roughly 1–20 people, with an auditable SQLite
store and no external control plane.

## What is in 0.14

- **HTTP API + Python SDK** — submit, inspect, cancel and rerun jobs from CI or
  another system. Bearer tokens with `view` / `submit` / `admin` roles.
- **Terminal notifications** — one webhook (Slack-compatible JSON) and/or email
  per success or failure, with the exit status and failure reason.
- **Job dependencies** — `dependsOn: [definition]` waits for the newest run of
  that definition to succeed; `after: [job-id]` waits for an explicit job.
- **DSN templates** — `{index}`, `{date}`, `{datetime}`, `{attempt}`,
  `{job_id}`, `{seq}`, `{name}` and `{owner}` in `output`, `error`,
  `inputs[].dsn` and `outputs[].dsn`.
- **Checkpoint/resume** — a transient retry resumes at the failed step and
  keeps the earlier steps' files instead of restarting from step 1.
- **Per-owner quotas** — `--max-running-per-owner` and
  `--max-active-per-owner` keep one person's array from occupying every slot
  or flooding the queue.
- **Secret files** — `steps[].secrets` maps an env var to a file name under
  `--secrets-dir`; only the reference is stored in the job row.
- **Static distribution** — musl release tarballs, a Dockerfile and a GitHub
  Actions release workflow.

The core is still the same small design: SQLite + a Unix socket + three
binaries (`jqinit`, `jobqd`, `jobqtop`). Docker is the default executor; the
host-local runner exists only for tests and requires an explicit opt-in.

## Build and install

Requirements: Rust 1.85+, a C compiler (bundled SQLite), Docker for production
jobs.

```sh
cargo build --release
make install      # ~/.local/bin, systemd --user unit, DB init, directories

systemctl --user daemon-reload
systemctl --user enable --now jobqd
jobqtop           # TUI; `jobqtop list|submit|explain|history|backup|...` for CLI
```

`make install` renders `systemd/jobqd.service` with your paths. Do not install
the placeholder unit by hand.

## Quick start

```sh
jqinit --db ~/.local/state/jobque/jobque.db

jobqd --db ~/.local/state/jobque/jobque.db \
      --socket ~/.local/state/jobque/jobqd.sock \
      --allowed-root ~/srv/jobque \
      --catalog-dir ~/.config/jobque/defs \
      --allowed-image alpine:3.20 \
      --http-listen 127.0.0.1:8765 \
      --api-token-file ~/.config/jobque/tokens.json
```

```yaml
apiVersion: jobque/v1
kind: Job
metadata:
  name: nightly-report
spec:
  class: batch
  output: /out/{date}/{job_id}.log
  dependsOn: [extract]
  steps:
    - name: report
      image: alpine:3.20
      command: ["/bin/sh", "-c", "echo report for $(date -u +%F)"]
```

```sh
jobqtop --allowed-root ~/srv/jobque submit report.yaml
jobqtop --allowed-root ~/srv/jobque   # watch it in the TUI
```

### DSNs and templates

A DSN is a logical path under `--allowed-root`, not a database URL. `/data/in`
maps to `<allowed-root>/data/in` on the host and to `/data/in` inside the
container. `.jobque` is reserved for jobque's scratch area (the job-id suffix
`.jobque.local` is allowed).

Templates are expanded per attempt, so a retry after midnight goes to the new
`{date}` directory:

| Placeholder | Value |
| --- | --- |
| `{index}` | array index (`0` for a non-array job) |
| `{date}` | UTC `YYYY-MM-DD` |
| `{datetime}` | UTC `YYYYMMDDTHHMMSSZ` |
| `{attempt}` | attempt number starting at 1 |
| `{job_id}` | full id, e.g. `42.jobque.local` |
| `{seq}` | numeric job sequence |
| `{name}` | job name (`arr[3]` for array tasks) |
| `{owner}` | submitter name |

Unknown placeholders are rejected at submission time.

### Dependencies

```yaml
spec:
  dependsOn: [extract, validate]   # newest job of each definition must be A/exit 0
  after: ["17.jobque.local"]       # explicit job id
```

A dependent job stays in `Q` until every edge is satisfied. `jobqtop explain`
prints the blocking dependency. A failed parent does not auto-start the child;
fix or rerun the parent (or cancel the child).

### Checkpoint/resume

Steps run serially. After each successful step jobque records the next step
index and keeps the job's work directory. If a *transient* failure (timeout,
lease expiry, network) triggers a retry, execution starts at the failed step.
Non-zero exits are permanent by default, as before; use `retryLimit` for
transient classes only.

## HTTP API

Start with `--http-listen` and a token file. The API binds loopback unless
`--allow-public-api` is given; terminate TLS in a reverse proxy if it must be
reachable from another host.

Token file (mode 0600, regular file, no symlink):

```json
[
  {"name": "ci", "token": "long-random-token", "role": "submit"},
  {"name": "dashboard", "token": "another-random-token", "role": "view"}
]
```

Roles:

- `view` — read jobs, audit, queues, definitions, metrics.
- `submit` — view + submit, rerun and cancel **own** jobs.
- `admin` — everything.

Endpoints:

| Method | Path | Purpose |
| --- | --- | --- |
| GET | `/healthz` | unauthenticated liveness/version |
| GET | `/metrics` | Prometheus exposition text |
| GET | `/v1/jobs?state=Q,R&class=batch&owner=ci&limit=100` | list |
| GET | `/v1/jobs/{id}` | one job |
| POST | `/v1/jobs` | submit YAML (or `{"yaml": "..."}`) |
| GET | `/v1/jobs/{id}/audit` | audit rows |
| POST | `/v1/jobs/{id}/cancel` | cancel |
| POST | `/v1/jobs/{id}/rerun` | rerun |
| GET | `/v1/queues` | class limits and weights |
| GET | `/v1/definitions` | catalog definitions |

```sh
curl -H "Authorization: Bearer $TOKEN" \
     -X POST --data-binary @job.yaml \
     http://127.0.0.1:8765/v1/jobs
# {"ids":["42.jobque.local"]}

curl -H "Authorization: Bearer $TOKEN" \
     http://127.0.0.1:8765/v1/jobs/42.jobque.local
```

The API never exposes a shell: YAML still passes the same parser and security
policy as the CLI, and the catalog/dsn/allowlist rules are unchanged.

### Python SDK

```sh
cd sdk/python && python3 -m pip install -e .
```

```python
from jobque_sdk import Client

jq = Client("http://127.0.0.1:8765", token=token)
ids = jq.submit_file("job.yaml")
job = jq.wait(ids[0], timeout=3600)
print(job["state"], job["exit_status"])
```

The SDK is pure standard library (`urllib`) and supports submit, list, get,
audit, cancel, rerun, wait, queues, definitions and metrics.

## Notifications

```sh
jobqd ... \
  --notify-webhook https://hooks.slack.com/services/... \
  --notify-email ops@example.com \
  --notify-on success,failure
```

The webhook receives a JSON body with a Slack `text` field plus structured
fields (`job_id`, `name`, `owner`, `class`, `state`, `exit_status`, `attempt`,
`reason`, `duration_seconds`). Email uses `sendmail -t`; the address is rejected
if it contains a header separator. Delivery is best effort, bounded by a
5-second webhook timeout, and recorded in `audit_log` as `notify`; a failed
delivery never changes the job's terminal state.

Per-job event selection is not exposed in YAML: destinations are operator
configuration, so an untrusted definition cannot make the daemon POST to an
arbitrary internal URL.

## Secrets

```sh
install -d -m 700 ~/.config/jobque/secrets
printf '%s' "$API_TOKEN" > ~/.config/jobque/secrets/api_token
chmod 600 ~/.config/jobque/secrets/api_token
jobqd ... --secrets-dir ~/.config/jobque/secrets
```

```yaml
steps:
  - image: alpine:3.20
    command: ["/bin/sh", "-c", "printenv API_TOKEN"]
    secrets:
      API_TOKEN: api_token
```

The daemon reads the file at execution time (regular file, no symlink, no
group/world permissions, 0700 directory) and injects it into the
container/local environment. The job row
stores only `{"API_TOKEN": "api_token"}`; the value is absent from `jobs.steps`,
`jobs.environment` and `audit_log`. An external agent can populate the
directory from Vault/SOPS; jobque itself does not talk to a secret manager.
A missing or malformed secret fails the step before the container starts.

## Fairness and quotas

```sh
jobqd ... --max-running-per-owner 4 --max-active-per-owner 200
```

`max-running-per-owner` is enforced by the scheduler (a candidate waits while
that owner already has N jobs in `R`/`S`). `max-active-per-owner` is enforced
atomically at submission and counts `Q`/`W`/`T`/`R`/`S`; an array that would
cross the cap is rejected as a whole. Both are 0 (unlimited) by default. This
is a quota, not weighted fair share: every owner gets the same cap.

## Security model

- jobqd refuses to run as root without `--allow-root`; the local runner needs
  `--allow-local-runner` (tests only).
- Docker jobs get `--cap-drop ALL`, `--security-opt no-new-privileges` and a
  non-root `--user` unless a complete `run` line or an operator-approved image
  profile says otherwise.
- Docker-run injection is denied at validation: privileges, host namespaces,
  host mounts/files, port publication outside `ports`, host log sinks, root
  containers, `--use-api-socket`, `--pid/--ipc container:`, and jobque label
  spoofing.
- Catalog definitions are trusted input; the DB, socket and token file are
  0600/0700. API tokens are compared in constant time and the token file is
  re-read per request (rotation does not need a restart).
- HTTP jobs are owned by the token principal; `view` cannot submit, and
  `submit` cannot cancel another principal's job (admin can).

See `docs/security_review.md` (Japanese) for the threat model and evidence.

## Distribution

```sh
make build-musl   # needs musl-gcc (musl-tools) and the rust musl target
make dist         # dist/jobque-0.14.0-x86_64-unknown-linux-musl.tar.gz + sha256
make docker-build # jobque:0.14.0
```

The Docker image expects the host Docker socket when it must launch sibling
containers:

```sh
docker run --rm -p 127.0.0.1:8765:8765 \
  -v /var/run/docker.sock:/var/run/docker.sock \
  --group-add "$(stat -c %g /var/run/docker.sock)" \
  -v jobque-state:/var/lib/jobque \
  -v /srv/jobque:/srv/jobque \
  -v "$PWD/defs:/etc/jobque/defs:ro" \
  -v "$PWD/tokens.json:/etc/jobque/tokens.json:ro" \
  ghcr.io/OWNER/jobque:latest
```

The mounted token file must be readable by container UID 10001 and mode 0600
(the daemon rejects group/world-readable token files):

```sh
chown 10001:10001 tokens.json && chmod 600 tokens.json
```

The runtime image already contains `docker-cli`, `curl` and CA certificates. When
the containerized daemon launches jobs, jobque passes host bind paths to the
host Docker API, so the artifact root **must be mounted at the same absolute
path** inside the container (`/srv/jobque:/srv/jobque` above), not only as a
named volume. If you do not need job execution inside the container, run the
daemon directly on the host instead.

## Documentation

- `docs/実装仕様.md` — authoritative behavior spec (Japanese).
- `docs/jobque使用手引書.md` — operator guide (Japanese).
- `docs/job設定方法説明書.md` — Job YAML guide (Japanese).
- `docs/security_review.md` — security decisions and test evidence (Japanese).
- `sdk/python/README.md` — Python SDK usage.

## Status / non-goals

Per-owner quotas and file-based secret injection are implemented. Still on the
roadmap (P1/P2): weighted fair share, direct Vault/SOPS integration, a
read-only web UI, artifact lineage, Postgres + remote workers, executor
plugins (K8s/Slurm) and OTel export. The core keeps SQLite and one host on
purpose; WAL on a network filesystem is not supported.

## License

Apache-2.0. See `LICENSE` and `NOTICE`.
