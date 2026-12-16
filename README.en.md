# jobque

Japanese README: [README.md](README.md)

A single-host job queue for small research and engineering teams, implemented
in Rust. jobque runs Docker containers as batch jobs or long-lived services,
schedules them by class and priority, and lets you watch and control everything
from an htop-style TUI.

It is deliberately **not** a DAG platform, a Kubernetes replacement, or a
distributed cluster scheduler. It does provide lightweight dependency-edge
orchestration (`dependsOn` / `after`): ordered execution with explicit failure
policies, not dynamic graph generation. The target is one Linux box (a
workstation or a lab server) running jobs for roughly 1–20 people, with an
auditable SQLite store and no external control plane.

## Why jobque

### One host, very little machinery
The control plane is just three binaries (`jqinit`, `jobqd`, `jobqtop`) and
SQLite. Production jobs run in Docker, but there is no external database, Redis
broker, controller, or resident agent to operate. `make install` places the
binaries in `~/.local/bin` and renders a systemd user unit, so a shared server
can be productive quickly. On a machine without Docker, the explicitly enabled
host-local runner lets you test the same definitions.

### Built to recover, not just to run
Jobs move through nine states with leases; transient failures retry with
exponential backoff. On daemon restart jobque stops orphaned containers,
reclaims stale leases, resumes interrupted jobs, and re-enqueues services.
Backups are taken after a WAL checkpoint and include a SHA-256 sidecar for
restore verification. The audit log keeps 90 days or up to one million rows by
default.

### Auditability and secure defaults
jobque records submit, dispatch, retry, completion, kill, and notification
events in `audit_log`; `history` exposes them, and F12 shows state transitions,
log tails and endpoints. `jobqd` refuses to start as root by default. Container
runs assembled by jobque use a non-root user, `--cap-drop ALL`, and
no-new-privileges. The image allowlist, dangerous-docker-option deny list, and
0600/0700 permissions for the DB, socket and token file are enabled by default.
Secrets are stored only as file references: values never enter the DB,
`jobs.steps`, or `audit_log`.

### A TUI that shows what is happening
`jobqtop` is an htop-style TUI with per-class slots, wait time, priority and
state transitions on one screen. F12 shows log tails, endpoints and HTTP
probes; a selected service can be attached full-screen. `explain` reports why a
job is still waiting, and `--readonly` makes the TUI safe to share for
observation. The same operations are available as CLI subcommands.

### CI and team integration
The HTTP API and Python SDK let CI or another system submit, inspect, cancel
and rerun jobs. Bearer tokens carry `view`, `submit` or `admin` roles, so users
with a different UID can work through the API. Terminal notifications go to a
Slack-compatible webhook and/or email, so success and failure are visible
outside the queue.

### Lightweight orchestration with dependency edges
`dependsOn` / `after` let you declare execution order in YAML. A child stays
`Q` and consumes no slot until every edge succeeds. The orchestration scope is
deliberately limited to declared edges: no conditional branches or dynamic
graph generation, but the daemon gives the wait reasons and terminal policies
one consistent treatment.

- Cycles fail all queued members (`A`/125) after the grace period;
  `spec.dependencyTimeoutSeconds` finalizes as `A`/124;
  `spec.onDependencyFailure: fail` turns failed parents or barrier failures
  into `A`/125, and a deleted `after` target is always 125. The default
  `wait` leaves the child queued and only diagnoses it.
- `spec.array.barrier: true` waits for every element; a `service: true` parent
  satisfies the edge while `R`. Use `jobqtop deps`, `explain`, the TUI `Q!`
  marker, audit actions, metrics, and `dependency` / `stuck` notifications to
  see exactly where a workflow is waiting.
- `dependsOn` follows the newest job of a definition; `after` pins a job id.
  jobque never auto-retries the parent.

### Features for a small team
DSN templates (`{index}`, `{date}`, `{attempt}` and more), resume at the failed
step, `steps[].secrets`, and per-owner running/active quotas are built in.
Together with class-weighted WRR, configured quotas stop one person's large
array from occupying the shared server indefinitely. Application-specific
checkpoints remain the job definition's responsibility.

### Distribution and license
Static musl binaries (`make dist`) and a Docker image (`make docker-build`) are
the supported distribution paths. jobque is Apache-2.0 licensed and ships
Japanese and English documentation, including the implementation spec and
operator guide.

### Who it is for, and who it is not for
It fits a research or engineering team of roughly 1–20 people running Docker
jobs on one Linux server, teams that submit from CI while watching operations
in a TUI, and teams that care about audit logs and backups. It is not intended
for multi-node scale-out, complex branching DAGs, replacing Kubernetes,
production use on Windows/macOS hosts, or SQLite on a network filesystem.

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

## Dependency safety in 0.16/0.17

- `after` must name an existing job. A failed/cancelled parent is rejected
  unless `--allow-dead-deps` is passed. Definition-level `dependsOn` cycles,
  an unseeded self-dependency, and an array depending on its own definition
  are rejected at submit time.
- jobqd diagnoses the wait-for graph every `--dep-scan-interval` seconds.
  `jobqtop deps` lists waiting jobs and cycles, and `explain` shows cycle
  members. Audit actions are `dependency_stuck` / `dependency_cycle`; metrics
  are `jobque_dependency_*`.
- An `after` target that disappeared is finalized as `A`/125 after
  `--dep-grace-seconds` (`--no-dep-auto-fail` keeps it diagnostic-only).
- 0.17 fail-all: cycles finalize every queued SCC member as `A`/125 after the
  grace period. `spec.dependencyTimeoutSeconds` finalizes as `A`/124.
  `spec.onDependencyFailure: fail` turns failed parents and barrier failures
  into `A`/125 and propagates through `after`; the default `wait` only
  diagnoses.
- 0.17 barriers and services: `spec.array.barrier: true` waits for every array
  element. A `service: true` parent satisfies the edge while `R`. The TUI
  shows `Q!` / `N stuck`, and notifications support `dependency` / `stuck`.
- Cancellation is `A`/130 with audit action `cancel`; `E` is reserved for
  crash recovery and is requeued on restart.
- Regression: `tests/e2e_deps.sh`, plus `tests/tui_pty.py` for stuck rendering
  and `tests/e2e_api.sh` for dependency notifications.

## Usage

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
max-runtime cap, reclaimed stale lease, network) triggers a retry, execution
starts at the failed step. Non-zero exits are permanent by default, as before;
use `retryLimit` for transient classes only.

A running job renews its lease every 30 seconds (services included), so the
lease never caps a healthy job's runtime; it only reclaims jobs whose worker
died. Bound runtime explicitly with `spec.maxRuntimeSeconds` (whole attempt) or
`spec.timeoutSeconds` (per step); both default to unlimited.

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
