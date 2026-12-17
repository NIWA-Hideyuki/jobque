//! Execution engine: Docker (or local test runner) with lease, timeout,
//! retry, scratch management and startup recovery.

use std::collections::HashSet;
use std::fs::{File, OpenOptions, Permissions};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::db::Db;
use crate::docker_run;
use crate::model::*;
use crate::policy::{ImageProfile, SecurityPolicy};
use crate::util::{
    epoch_now, expand_dsn_template, iso_from, iso_now, iso_to, parse_memory, resolve_logical,
    rotate_log, DsnVars,
};

pub type Result<T> = std::result::Result<T, String>;

const FILE_MODE: u32 = 0o600;
const DIR_MODE: u32 = 0o700;

#[derive(Clone, Debug)]
pub struct RunnerConfig {
    pub allowed_root: String,
    pub poll_ms: u64,
    /// "docker" (production) or "local" (same-host test runner).
    pub runner: String,
    pub docker: String,
    pub audit_days: i64,
    /// Lease lifetime in seconds. A running job renews it every
    /// `lease_refresh_seconds`; only a job whose worker stopped renewing is
    /// reclaimed after this window (crash recovery).
    pub lease_seconds: i64,
    /// Renewal interval for the lease of a running job (all jobs, not only
    /// services). Must be well below `lease_seconds`.
    pub lease_refresh_seconds: i64,
    /// UNSAFE: opt in to the local runner, which executes submitted commands
    /// directly on the host without any container boundary. Defaults to false;
    /// jobqd sets it from an explicit `--allow-local-runner` flag. The env var
    /// is only honoured when exactly "1" and is intended for isolated tests.
    pub allow_local: bool,
    pub policy: Arc<SecurityPolicy>,
    /// Terminal-state notification channels (empty = disabled).
    pub notify_webhook: Option<String>,
    pub notify_email: Option<String>,
    /// Events that trigger a notification: "success" and/or "failure".
    pub notify_on: Vec<String>,
    /// Directory holding secret files. `steps[].secrets` values are file names
    /// under this directory, read at execution time. None disables secrets.
    pub secrets_dir: Option<String>,
}
impl RunnerConfig {
    pub fn new(allowed_root: &str) -> Self {
        Self {
            allowed_root: allowed_root.to_string(),
            poll_ms: 300,
            runner: std::env::var("JOBQUE_RUNNER").unwrap_or_else(|_| "docker".into()),
            docker: std::env::var("JOBQUE_DOCKER").unwrap_or_else(|_| "docker".into()),
            audit_days: DEFAULT_AUDIT_DAYS,
            lease_seconds: LEASE_SECONDS,
            lease_refresh_seconds: LEASE_REFRESH_SECONDS,
            allow_local: std::env::var("JOBQUE_ALLOW_LOCAL_RUNNER")
                .map(|v| v == "1")
                .unwrap_or(false),
            policy: Arc::new(SecurityPolicy::default()),
            notify_webhook: None,
            notify_email: None,
            notify_on: vec!["failure".into()],
            secrets_dir: None,
        }
    }

    pub fn with_policy(mut self, policy: Arc<SecurityPolicy>) -> Self {
        self.policy = policy;
        self
    }
}

/// Wall clock that stops while a job is suspended (F9). Per-step timeouts and
/// the job-wide runtime cap use `elapsed()`, so a suspension neither consumes
/// nor extends their budget.
#[derive(Debug)]
struct ActiveClock {
    since: Instant,
    active: Duration,
    paused_at: Option<Instant>,
}

impl ActiveClock {
    fn new() -> Self {
        Self { since: Instant::now(), active: Duration::ZERO, paused_at: None }
    }
    fn pause(&mut self) {
        if self.paused_at.is_none() {
            self.active += self.since.elapsed();
            self.paused_at = Some(Instant::now());
        }
    }
    fn resume(&mut self) {
        if self.paused_at.take().is_some() {
            self.since = Instant::now();
        }
    }
    fn elapsed(&self) -> Duration {
        match self.paused_at {
            Some(_) => self.active,
            None => self.active + self.since.elapsed(),
        }
    }
}

/// Container to pause for F9. A service keeps the id captured from
/// `docker run -d`; a foreground (non-service) run has no captured id, so use
/// the unique `jq_<seq>_<attempt>_<step>` name jobque gave `docker run`.
fn pause_target<'a>(child_id: &'a str, container_name: &'a str) -> &'a str {
    if child_id.is_empty() { container_name } else { child_id }
}

fn scratch_root(cfg: &RunnerConfig) -> PathBuf {
    PathBuf::from(&cfg.allowed_root)
        .join(".jobque")
        .join("scratch")
}
fn scratch_dir(cfg: &RunnerConfig, job_id: &str, _attempt: i64) -> PathBuf {
    // One work directory per job. A transient retry resumes at the failed step
    // and must keep the files earlier steps produced (checkpoint/resume); the
    // attempt number only survives in the container name and env var.
    scratch_root(cfg).join(job_id).join("work")
}

pub fn remove_scratch(cfg: &RunnerConfig, job_id: &str, attempt: Option<i64>) {
    let target = match attempt {
        Some(a) => scratch_dir(cfg, job_id, a),
        None => scratch_root(cfg).join(job_id),
    };
    let _ = std::fs::remove_dir_all(target);
}

/// Create a directory tree with restrictive 0700 permissions. Unlike
/// `create_dir_all`, the mode is applied to every created component.
pub fn create_dirs_secure(path: &Path) -> Result<()> {
    let mut b = std::fs::DirBuilder::new();
    b.recursive(true).mode(DIR_MODE);
    b.create(path)
        .map_err(|e| format!("mkdir {}: {}", path.display(), e))
}

fn canonical_root(cfg: &RunnerConfig) -> Result<PathBuf> {
    let p = Path::new(&cfg.allowed_root);
    if !p.exists() {
        create_dirs_secure(p)?;
    }
    std::fs::canonicalize(p).map_err(|e| format!("allowed_root {}: {}", cfg.allowed_root, e))
}

fn nearest_existing(path: &Path) -> Result<PathBuf> {
    let mut cur = path.to_path_buf();
    loop {
        if std::fs::symlink_metadata(&cur).is_ok() {
            return Ok(cur);
        }
        if !cur.pop() {
            return Err(format!("no existing ancestor for {}", path.display()));
        }
    }
}

/// Reject a path when any existing component is a symlink, or when its
/// canonical location escapes `root`. Called again at execution time for
/// every dsn/output/error path, after YAML-level lexical checks.
fn check_path_safety(path: &Path, root: &Path) -> Result<()> {
    let mut cur = PathBuf::new();
    for comp in path.components() {
        cur.push(comp.as_os_str());
        match std::fs::symlink_metadata(&cur) {
            Ok(md) if md.file_type().is_symlink() => {
                return Err(format!("symlink component in path: {}", cur.display()))
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            Err(e) => return Err(format!("stat {}: {}", cur.display(), e)),
        }
    }
    let ancestor = nearest_existing(path)?;
    let canon_ancestor = std::fs::canonicalize(&ancestor)
        .map_err(|e| format!("canonicalize {}: {}", ancestor.display(), e))?;
    if !canon_ancestor.starts_with(root) {
        return Err(format!("path {} escapes allowed root", path.display()));
    }
    if std::fs::symlink_metadata(path).is_ok() {
        let canon = std::fs::canonicalize(path)
            .map_err(|e| format!("canonicalize {}: {}", path.display(), e))?;
        if !canon.starts_with(root) {
            return Err(format!("path {} escapes allowed root", path.display()));
        }
    }
    Ok(())
}

/// Open a log file with O_NOFOLLOW and mode 0600 (both on creation and on the
/// fd itself, in case an older log had group/world readable permissions).
fn open_log(path: &str) -> Result<File> {
    let p = PathBuf::from(path);
    if let Some(parent) = p.parent() {
        create_dirs_secure(parent)?;
    }
    let _ = rotate_log(path, 100 * 1024 * 1024, DEFAULT_AUDIT_DAYS);
    let f = OpenOptions::new()
        .create(true)
        .append(true)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(FILE_MODE)
        .open(&p)
        .map_err(|e| format!("open {}: {}", path, e))?;
    f.set_permissions(Permissions::from_mode(FILE_MODE))
        .map_err(|e| format!("chmod {}: {}", path, e))?;
    Ok(f)
}

/// Open a pseudo-terminal pair `(master, slave)`.
///
/// `docker run -it` without `-d` refuses to start when the docker CLI's own
/// stdin is not a terminal ("the input device is not a TTY"), even though a
/// queued job has no interactive input. The runner gives the CLI the slave as
/// stdin so the check passes. The master is kept open (and never written) for
/// the run, which is exactly what `-i` means for the container: stdin stays
/// open. A default 80x24 window keeps programs from seeing a 0x0 console.
fn open_pty() -> std::io::Result<(File, File)> {
    use std::ffi::CStr;
    use std::os::fd::FromRawFd;

    unsafe {
        let fd = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY);
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // Takes ownership: every error path below closes the descriptor.
        let master = File::from_raw_fd(fd);
        if libc::grantpt(fd) != 0 || libc::unlockpt(fd) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut name = [0 as libc::c_char; 128];
        if libc::ptsname_r(fd, name.as_mut_ptr(), name.len()) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let path = CStr::from_ptr(name.as_ptr()).to_string_lossy().to_string();
        let slave = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOCTTY)
            .open(&path)?;
        let ws = libc::winsize {
            ws_row: 24,
            ws_col: 80,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        libc::ioctl(fd, libc::TIOCSWINSZ, &ws);
        Ok((master, slave))
    }
}

/// Resolve a logical dsn into a real path and create its parent / empty file.
/// Canonical containment and per-component symlink checks are enforced here,
/// at execution time, not just when the YAML was parsed.
fn prepare_dsn(cfg: &RunnerConfig, logical: &str, write: bool) -> Result<PathBuf> {
    // Default logs live inside our own scratch namespace; that path is
    // generated internally and must bypass the user-facing .jobque guard.
    let scratch = scratch_root(cfg);
    let real = if Path::new(logical).starts_with(&scratch) {
        PathBuf::from(logical)
    } else {
        resolve_logical(&cfg.allowed_root, logical)
            .map_err(|e| format!("dsn {}: {}", logical, e))?
    };
    let root = canonical_root(cfg)?;
    check_path_safety(&real, &root)?;
    if let Some(parent) = real.parent() {
        create_dirs_secure(parent)?;
        check_path_safety(&real, &root)?;
    }
    if write {
        // O_NOFOLLOW makes an existing symlink at the final path an error;
        // O_EXCL-style creation with mode 0600 is enforced by the kernel.
        let f = OpenOptions::new()
            .write(true)
            .create(true)
            .custom_flags(libc::O_NOFOLLOW)
            .mode(FILE_MODE)
            .open(&real)
            .map_err(|e| format!("create {}: {}", real.display(), e))?;
        f.set_permissions(Permissions::from_mode(FILE_MODE))
            .map_err(|e| format!("chmod {}: {}", real.display(), e))?;
    }
    Ok(real)
}

/// Prepare this attempt's scratch directory with mode 0700 and verification.
/// Read one secret file. The reference is re-validated at execution time (the
/// DB row is not trusted), the file must be a regular 0600-capable file with no
/// symlink, and the value never reaches an audit row.
fn load_secret(cfg: &RunnerConfig, reference: &str) -> Result<String> {
    use std::io::Read;
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::fs::OpenOptionsExt;

    crate::yaml::validate_secret_ref(reference)?;
    let dir = cfg
        .secrets_dir
        .as_deref()
        .filter(|d| !d.is_empty())
        .ok_or_else(|| "secrets are not configured (jobqd --secrets-dir)".to_string())?;
    let dir = PathBuf::from(dir);
    let meta = std::fs::symlink_metadata(&dir)
        .map_err(|e| format!("secrets dir {}: {}", dir.display(), e))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(format!("secrets dir {} must be a real directory", dir.display()));
    }
    if meta.mode() & 0o077 != 0 {
        return Err(format!("secrets dir {} must be 0700", dir.display()));
    }
    let path = dir.join(reference);
    let fmeta = std::fs::symlink_metadata(&path)
        .map_err(|e| format!("secret {}: {}", reference, e))?;
    if fmeta.file_type().is_symlink() || !fmeta.is_file() {
        return Err(format!("secret {} must be a regular file", reference));
    }
    if fmeta.mode() & 0o077 != 0 {
        return Err(format!(
            "secret {} must not be group/world readable (chmod 600)",
            reference
        ));
    }
    if fmeta.len() > 64 * 1024 {
        return Err(format!("secret {} is too large (max 64 KiB)", reference));
    }
    let mut f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)
        .map_err(|e| format!("secret {}: {}", reference, e))?;
    let mut value = String::new();
    f.read_to_string(&mut value)
        .map_err(|e| format!("secret {}: not UTF-8: {}", reference, e))?;
    while value.ends_with('\n') || value.ends_with('\r') {
        value.pop();
    }
    if value.contains('\0') {
        return Err(format!("secret {} contains NUL", reference));
    }
    Ok(value)
}

fn prepare_scratch(cfg: &RunnerConfig, job_id: &str, attempt: i64) -> Result<PathBuf> {
    let sd = scratch_dir(cfg, job_id, attempt);
    let root = canonical_root(cfg)?;
    check_path_safety(&sd, &root)?;
    create_dirs_secure(&sd)?;
    check_path_safety(&sd, &root)?;
    Ok(sd)
}

fn state(db: &Db, id: &str) -> Result<JobState> {
    Ok(db.get_job(id)?.map(|j| j.state).unwrap_or(JobState::A))
}

fn set_fields(db: &Db, id: &str, fields: &[(&str, String)]) {
    let _ = db.set_fields(id, fields);
}

fn audit(db: &Db, action: &str, id: &str, detail: &str) {
    let _ = db.audit("worker", action, "jobs", id, detail);
}

/// Stop and force-remove a container by its deterministic name or real id.
/// Must run on every failure path, not only for service jobs.
fn force_remove_container(cfg: &RunnerConfig, id: &str) {
    if cfg.runner != "docker" || id.is_empty() {
        return;
    }
    let _ = Command::new(&cfg.docker)
        .args(["stop", "-t", "5", id])
        .output();
    let _ = Command::new(&cfg.docker).args(["rm", "-f", id]).output();
}

fn cleanup_container(cfg: &RunnerConfig, child_id: &str, name: &str) {
    if cfg.runner != "docker" {
        return;
    }
    if !child_id.is_empty() {
        force_remove_container(cfg, child_id);
    }
    if !name.is_empty() && name != child_id {
        force_remove_container(cfg, name);
    }
}

/// Cancel a job through one shared path used by the UDS control channel and
/// the HTTP API. A terminal job is refused; a running container is stopped
/// before the state moves to E.
pub fn kill_job(db: &Db, cfg: &RunnerConfig, id: &str, actor: &str) -> Result<()> {
    let job = db
        .get_job(id)?
        .ok_or_else(|| format!("no such job: {}", id))?;
    if job.state.is_terminal() {
        return Err(format!("job {} is already {}", id, job.state));
    }
    if let Some(cid) = job.container_id.as_deref().filter(|c| !c.is_empty()) {
        let _ = container_stop(cfg, cid);
    }
    set_fields(
        db,
        id,
        &[
            ("state", "A".into()),
            ("exit_status", "130".into()),
            ("finished_at", iso_now()),
            ("container_id", "".into()),
            ("lease_expires_at", "".into()),
            ("suspended_at", "".into()),
        ],
    );
    // The container is already stopped, so no step can still be writing here.
    remove_scratch(cfg, id, None);
    audit(db, "cancel", id, &serde_json::json!({"actor": actor}).to_string());
    Ok(())
}

pub fn container_stop(cfg: &RunnerConfig, id: &str) -> Result<()> {
    if id.is_empty() {
        return Ok(());
    }
    if cfg.runner == "docker" {
        let o = Command::new(&cfg.docker)
            .args(["stop", "-t", "5", id])
            .output()
            .map_err(|e| e.to_string())?;
        if !o.status.success() {
            let _ = Command::new(&cfg.docker).args(["rm", "-f", id]).output();
        }
    }
    Ok(())
}

pub fn container_pause(cfg: &RunnerConfig, id: &str) -> Result<()> {
    if cfg.runner == "docker" && !id.is_empty() {
        let o = Command::new(&cfg.docker)
            .args(["pause", id])
            .output()
            .map_err(|e| e.to_string())?;
        if !o.status.success() {
            return Err(String::from_utf8_lossy(&o.stderr).trim().to_string());
        }
    }
    Ok(())
}

pub fn container_unpause(cfg: &RunnerConfig, id: &str) -> Result<()> {
    if cfg.runner == "docker" && !id.is_empty() {
        let o = Command::new(&cfg.docker)
            .args(["unpause", id])
            .output()
            .map_err(|e| e.to_string())?;
        if !o.status.success() {
            return Err(String::from_utf8_lossy(&o.stderr).trim().to_string());
        }
    }
    Ok(())
}

pub fn container_exists(cfg: &RunnerConfig, id: &str) -> bool {
    if id.is_empty() {
        return false;
    }
    if cfg.runner == "docker" {
        Command::new(&cfg.docker)
            .args(["inspect", id])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    } else {
        false
    }
}

/// Failure classification follows the C worker: only genuinely transient
/// conditions are retried. A non-zero step exit or a docker-run failure is
/// PERMANENT and goes straight to E then A.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Ok,
    Permanent,
    Transient,
}

/// Map an error message to an outcome. Unknown errors are permanent; only
/// timeout, lease expiry, service exit and network/lock transients retry.
pub fn classify(reason: &str) -> Outcome {
    let s = reason.to_ascii_lowercase();
    let transient = [
        "timeout",
        "timed out",
        "lease expired",
        "stale lease",
        "service container exited",
        "network is unreachable",
        "no such host",
        "connection refused",
        "database is locked",
        "temporarily unavailable",
        "ehostunreach",
        "connection reset",
        "broken pipe",
    ];
    if transient.iter().any(|p| s.contains(p)) {
        Outcome::Transient
    } else {
        Outcome::Permanent
    }
}

/// Finalize an array task: on `fail-fast`, hold active siblings with a USER
/// hold and write the `array_failfast` audit record.
fn array_failfast(db: &Db, job: &Job) {
    let Some(aid) = job.array_id.as_deref() else {
        return;
    };
    if aid.is_empty() {
        return;
    }
    if job
        .environment
        .get("JOBQUE_ARRAY_ON_FAILURE")
        .map(String::as_str)
        != Some("fail-fast")
    {
        return;
    }
    let now = iso_now();
    let _ = db.hold_array_siblings(aid, &now);
    let _ = db.audit(
        "worker",
        "array_failfast",
        "jobs",
        aid,
        &serde_json::json!({"array_id": aid, "reason": "fail-fast"}).to_string(),
    );
}

/// Handle a failed attempt: E -> T (backoff) or A (final).
/// Every terminal transition drops this attempt's scratch; a final archive
/// drops all scratch for the job.
fn fail(
    db: &Db,
    cfg: &RunnerConfig,
    job: &Job,
    outcome: Outcome,
    reason: &str,
    exit_status: i64,
    step_index: usize,
) -> Result<()> {
    let now = iso_now();
    let retries_left = job.retry_limit - (job.attempt - 1);
    set_fields(
        db,
        &job.job_id,
        &[
            ("state", "E".into()),
            ("exit_status", exit_status.to_string()),
            ("finished_at", now.clone()),
            ("lease_expires_at", "".into()),
            ("container_id", "".into()),
            ("suspended_at", "".into()),
        ],
    );
    audit(
        db,
        "fail",
        &job.job_id,
        &serde_json::json!({"reason": reason, "attempt": job.attempt}).to_string(),
    );
    if outcome == Outcome::Transient && retries_left > 0 {
        let backoff = 1i64 << (job.attempt - 1).clamp(0, 10);
        let retry_at = iso_from(epoch_now() + backoff);
        set_fields(
            db,
            &job.job_id,
            &[
                ("state", "T".into()),
                ("execution_time", retry_at),
                ("started_at", "".into()),
                ("attempt", (job.attempt + 1).to_string()),
                ("resume_step", step_index.to_string()),
            ],
        );
        audit(
            db,
            "retry",
            &job.job_id,
            &serde_json::json!({"backoff": backoff, "remaining": retries_left - 1}).to_string(),
        );
    } else {
        set_fields(db, &job.job_id, &[("state", "A".into())]);
        remove_scratch(cfg, &job.job_id, None);
        audit(
            db,
            "fail_final",
            &job.job_id,
            &serde_json::json!({"reason": reason, "step": step_index}).to_string(),
        );
        let mut terminal = job.clone();
        terminal.state = JobState::A;
        terminal.exit_status = Some(exit_status);
        terminal.finished_at = Some(now);
        let _ = crate::notify::dispatch(db, cfg, &terminal, false, reason);
        array_failfast(db, job);
    }
    Ok(())
}

fn succeed(db: &Db, cfg: &RunnerConfig, job: &Job) {
    let now = iso_now();
    remove_scratch(cfg, &job.job_id, Some(job.attempt));
    // Complete and archive in one transaction.  The old C -> A pair could be
    // interrupted between the two writes; a restart then left C behind, and
    // recover_on_start did not know what to do with it, so dependents waited
    // forever.  A single UPDATE is also what the notify/audit rows describe.
    let _ = db.tx(|c| {
        c.execute(
            "UPDATE jobs SET state='A',exit_status=0,finished_at=?,lease_expires_at=NULL,\
             container_id=NULL,updated_at=? WHERE job_id=?",
            rusqlite::params![now, now, job.job_id],
        )
        .map_err(|e| e.to_string())?;
        Db::audit_tx(c, "worker", "complete", "jobs", &job.job_id, "{}")?;
        Db::audit_tx(c, "worker", "archive", "jobs", &job.job_id, "{}")?;
        Ok(())
    });
    remove_scratch(cfg, &job.job_id, None);
    let mut terminal = job.clone();
    terminal.state = JobState::A;
    terminal.exit_status = Some(0);
    terminal.finished_at = Some(now);
    let _ = crate::notify::dispatch(db, cfg, &terminal, true, "");
}

/// Docker arguments for the container entrypoint.
///
/// The operator's per-image profile is a compatibility default. A definition's
/// own `--entrypoint` is passed through in the raw run line, after this
/// argument, and wins because docker keeps the last occurrence of a flag. The
/// rest of the profile (user, capabilities, no-new-privileges, env) still
/// applies unless the definition overrides the same flag.
fn entrypoint_args(profile: Option<&ImageProfile>) -> Vec<String> {
    profile
        .and_then(|p| p.entrypoint.clone())
        .map(|entrypoint| vec!["--entrypoint".to_string(), entrypoint])
        .unwrap_or_default()
}

/// The image profile applies only when jobque owns the invocation. A
/// definition that wrote a complete docker run line (options + image) keeps
/// docker's own entrypoint/user/env; applying a profile entrypoint would
/// reinterpret the definition's command as a subcommand of the image CLI.
fn profile_for_step<'a>(
    policy: &'a crate::policy::SecurityPolicy,
    image: &str,
    definition_owns_identity: bool,
) -> Option<&'a ImageProfile> {
    if definition_owns_identity {
        None
    } else {
        policy.profile_for(image)
    }
}

/// Docker security flags for one step. Without an image profile this is
/// jobque's hardened default; a profile may opt out. A definition's raw
/// `--user` / `--cap-drop` / `--security-opt` is passed through after these
/// arguments and wins for the same flag (docker last-one-wins; list flags such
/// as `--cap-drop` accumulate). `force_user` is `None` for a definition that
/// wrote a complete docker run line: then the image's own user applies and
/// jobque does not add `--user` (docker run parity).
fn docker_security_args(
    profile: Option<&ImageProfile>,
    force_user: Option<(u32, u32)>,
) -> Vec<String> {
    let mut a = Vec::new();
    if profile.map(|p| p.cap_drop).unwrap_or(true) {
        a.push("--cap-drop".into());
        a.push("ALL".into());
    }
    if profile.map(|p| p.no_new_privileges).unwrap_or(true) {
        a.push("--security-opt".into());
        a.push("no-new-privileges".into());
    }
    if let Some((uid, gid)) = force_user {
        let user = profile
            .and_then(|p| p.user.clone())
            .unwrap_or_else(|| format!("{}:{}", uid, gid));
        a.push("--user".into());
        a.push(user);
    }
    a
}

/// Execute a job (all steps serially) and persist the terminal state.
///
/// Any error that escapes the worker is finalized here: `run_job_inner` has
/// already recorded the failure for most paths, but setup failures (e.g. a
/// scratch path that cannot be created) used to return early and leave the row
/// R with no worker.  That stranded the job (and its class slot) until the
/// next daemon restart.  The wrapper converts such an orphan attempt into a
/// normal permanent/transient failure instead.
pub fn run_job(db: &Db, job_id: &str, cfg: &RunnerConfig) -> Result<()> {
    let result = run_job_inner(db, job_id, cfg);
    if let Err(e) = &result {
        if let Ok(Some(job)) = db.get_job(job_id) {
            if job.state == JobState::R {
                if cfg.runner == "docker" {
                    stop_recovered_container(cfg, &job);
                }
                let reason = format!("runner error: {}", e);
                let outcome = classify(&reason);
                let _ = fail(
                    db,
                    cfg,
                    &job,
                    outcome,
                    &reason,
                    -1,
                    job.resume_step.max(0) as usize,
                );
            }
        }
    }
    result
}

fn run_job_inner(db: &Db, job_id: &str, cfg: &RunnerConfig) -> Result<()> {
    // The local runner has no isolation boundary: refuse unless an operator
    // explicitly opted in when starting the daemon.
    if cfg.runner == "local" && !cfg.allow_local {
        return Err("local runner disabled: it runs submitted commands on the host (UNSAFE); require explicit --allow-local-runner opt-in".into());
    }
    let mut job = db
        .get_job(job_id)?
        .ok_or_else(|| format!("no job {}", job_id))?;
    if job.state != JobState::R {
        return Ok(());
    }
    let sd = prepare_scratch(cfg, job_id, job.attempt)?;
    // Final image policy gate: the base allowlist from daemon flags plus the
    // user-added entries stored in the DB (`jobqtop image add`). Entries are
    // re-read per job so additions take effect without a daemon restart.
    let extra = if cfg.policy.user_images_allowed {
        db.list_allowed_images().unwrap_or_default()
    } else {
        Vec::new()
    };
    if let Err(e) = cfg.policy.validate_steps(&job.steps, &extra) {
        return fail(db, cfg, &job, Outcome::Permanent, &e, 1, 0);
    }
    let uid = cfg.policy.container_uid;
    let gid = cfg.policy.container_gid;
    let join = job.join_mode.as_deref() == Some("oe");
    // DSN templates are expanded per attempt. {date}/{datetime} are evaluated
    // now, so a retry after midnight writes into the new day's directory.
    let vars = DsnVars {
        job_id: &job.job_id,
        seq: job.seq,
        name: &job.job_name,
        owner: &job.owner,
        attempt: job.attempt,
        array_index: job.array_index,
    };
    let out_path = job
        .output_path
        .as_deref()
        .map(|p| expand_dsn_template(p, &vars))
        .unwrap_or_else(|| sd.join("stdout.log").to_string_lossy().to_string());
    let err_path = if join {
        out_path.clone()
    } else {
        job.error_path
            .as_deref()
            .map(|p| expand_dsn_template(p, &vars))
            .unwrap_or_else(|| sd.join("stderr.log").to_string_lossy().to_string())
    };
    let out_real = match prepare_dsn(cfg, &out_path, true) {
        Ok(p) => p,
        Err(e) => {
            let reason = format!("output path {}: {}", out_path, e);
            return fail(db, cfg, &job, Outcome::Permanent, &reason, 1, 0);
        }
    };
    let err_real = if join {
        out_real.clone()
    } else {
        match prepare_dsn(cfg, &err_path, true) {
            Ok(p) => p,
            Err(e) => {
                let reason = format!("error path {}: {}", err_path, e);
                return fail(db, cfg, &job, Outcome::Permanent, &reason, 1, 0);
            }
        }
    };

    // Checkpoint/resume: steps before resume_step already completed in an
    // earlier attempt and must not run again. A stale index (e.g. the definition
    // shrank) falls back to a full run rather than skipping everything.
    let start_step = if job.resume_step > 0 && (job.resume_step as usize) < job.steps.len() {
        job.resume_step as usize
    } else {
        0
    };
    // The runtime cap is measured per attempt, over the whole job (all steps),
    // and starts when execution starts -- queue time does not count.
    let mut job_clock = ActiveClock::new();
    for (si, step) in job.steps.clone().iter().enumerate().skip(start_step) {
        let workdir = if step.working_dir.is_empty() {
            "/work".to_string()
        } else {
            step.working_dir.clone()
        };
        // Deterministic name: unlike a captured `docker run -d` id it exists
        // for ordinary jobs too, so every failure path can stop/rm the container.
        let container_name = if cfg.runner == "docker" {
            format!("jq_{}_{}_{}", job.seq, job.attempt, si)
        } else {
            String::new()
        };
        let mut mounts: Vec<(PathBuf, String, bool)> = Vec::new();
        for d in step.inputs.iter().chain(step.outputs.iter()) {
            let write = d.disp.map(|x| x.writable()).unwrap_or(false);
            let logical = expand_dsn_template(&d.dsn, &vars);
            let real = match prepare_dsn(cfg, &logical, write) {
                Ok(p) => p,
                Err(e) => {
                    let reason = format!("step {} dsn {}: {}", step.name, logical, e);
                    return fail(db, cfg, &job, Outcome::Permanent, &reason, 1, si);
                }
            };
            mounts.push((real, logical, !write));
        }
        let mut env = job.environment.clone();
        // The row is the source of truth for the attempt and workdir; the
        // environment captured at submission says attempt=1 and /work, which
        // would mislead a retried job or a step with a custom working_dir.
        env.insert("JOBQUE_ATTEMPT".into(), job.attempt.to_string());
        env.insert("JOBQUE_WORKDIR".into(), workdir.clone());
        for (key, reference) in &step.secrets {
            if key.is_empty()
                || key.to_ascii_uppercase().starts_with("JOBQUE_")
                || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            {
                return fail(
                    db, cfg, &job, Outcome::Permanent,
                    &format!("step {}: invalid secret env key {}", step.name, key), 1, si,
                );
            }
            let value = match load_secret(cfg, reference) {
                Ok(v) => v,
                Err(e) => {
                    return fail(
                        db, cfg, &job, Outcome::Permanent,
                        &format!("step {} secret {}: {}", step.name, key, e), 1, si,
                    )
                }
            };
            env.insert(key.clone(), value);
        }
        let argv: Vec<String>;
        let mut command: Command;
        // A non-detached job that asks for both -i and -t needs a pty on the
        // docker CLI's stdin; see open_pty().
        let mut needs_pty = false;
        // Raw `docker run` options from the definition, emitted verbatim just
        // before the image.
        let mut run_options: Vec<String> = Vec::new();
        // A run line that names the image is a complete `docker run`
        // invocation: the definition owns the entrypoint and the container
        // user, exactly as docker interprets the line. jobque still adds its
        // tracking flags, mounts, labels and hardened cap/security defaults.
        let mut definition_owns_identity = false;
        if cfg.runner == "docker" {
            let mut a = vec!["run".to_string()];
            // The definition's raw docker run line is passed through as
            // written and placed last, immediately before the image. Docker
            // Docker keeps the last occurrence of a repeated flag, so an option
            // the definition spells out wins over jobque's default for the same
            // flag (network, pull, resources, --user, --entrypoint, -w, ...).
            // Only --rm, --name and the tracking labels are re-asserted after
            // it, because jobque's cleanup and attach tracking depend on its
            // own container name and on the jobque.* labels.
            if let Some(run) = &step.run {
                let parsed = docker_run::parse(run)
                    .map_err(|e| format!("step {}: invalid run: {}", step.name, e))?;
                needs_pty = parsed.interactive && parsed.tty && !job.service;
                definition_owns_identity = parsed.image.is_some();
                run_options = parsed.options;
            }
            for volume in &step.volumes {
                // Re-validate at execution: the DB row is not a trusted
                // source once it has been written.
                let volume = docker_run::parse_volume(volume)
                    .map_err(|e| format!("step {}: invalid volumes entry: {}", step.name, e))?;
                a.push("-v".into());
                a.push(volume);
            }
            if job.service {
                a.push("-d".into());
            }
            a.extend([
                "--rm".into(),
                "--name".into(),
                container_name.clone(),
                "--network".into(),
                step.network.as_docker().into(),
                "--pull".into(),
                step.pull_policy.as_docker().into(),
            ]);
            // Image profile: keep jobque's hardened defaults unless the
            // operator explicitly approved an exception for this image, or
            // the definition wrote a complete docker run line. In that case
            // the line is a plain `docker run`: no profile entrypoint/user/
            // env and none of jobque's sandbox flags (--cap-drop,
            // --security-opt, --user). This matters for images whose own
            // entrypoint needs the capabilities docker gives by default (the
            // hermes s6 bootstrap chowns /opt/data, which fails under
            // --cap-drop ALL). jobque still adds its tracking flags, labels,
            // mounts, network/pull and resource limits.
            let profile = profile_for_step(
                &cfg.policy,
                &step.image,
                definition_owns_identity,
            );
            a.extend(entrypoint_args(profile));
            if !definition_owns_identity {
                a.extend(docker_security_args(profile, Some((uid, gid))));
            }
            a.extend(["-v".into(), format!("{}:{}", sd.display(), workdir)]);
            // Mandatory resource limits, with conservative defaults and
            // overrides from the step's `resources` block.
            let cpus = if step.resources.cpu > 0 {
                step.resources.cpu
            } else {
                1
            };
            let mem_bytes = parse_memory(&step.resources.memory).unwrap_or(0);
            let mem_mb = if mem_bytes > 0 {
                (mem_bytes / (1024 * 1024)).max(1)
            } else {
                512
            };
            let mem = format!("{}m", mem_mb);
            a.extend([
                "--cpus".into(),
                cpus.to_string(),
                "--memory".into(),
                mem.clone(),
                "--memory-swap".into(),
                mem,
                "--pids-limit".into(),
                "256".into(),
                "--storage-opt".into(),
                "size=512m".into(),
                "--label".into(),
                format!("jobque.job_id={}", job.job_id),
                "--label".into(),
                format!("jobque.attempt={}", job.attempt),
            ]);
            for (real, logical, ro) in &mounts {
                a.push("-v".into());
                a.push(format!(
                    "{}:{}:{}",
                    real.display(),
                    logical,
                    if *ro { "ro" } else { "rw" }
                ));
            }
            a.push("-v".into());
            a.push(format!("{}:{}:rw", out_real.display(), out_path));
            if !join {
                a.push("-v".into());
                a.push(format!("{}:{}:rw", err_real.display(), err_path));
            }
            for (k, _v) in &env {
                // Bare `-e KEY`: docker copies the value from this CLI's own
                // environment, which we set below with Command::env.  Passing
                // `-e KEY=VALUE` would put step secrets in argv, where another
                // local user can read them from /proc/<pid>/cmdline.
                a.push("-e".into());
                a.push(k.clone());
            }
            let mut docker_env = env.clone();
            if let Some(p) = profile {
                for (k, v) in &p.env {
                    if !docker_env.contains_key(k) {
                        docker_env.insert(k.clone(), v.clone());
                    }
                }
            }
            for k in docker_env.keys() {
                if !env.contains_key(k) {
                    a.push("-e".into());
                    a.push(k.clone());
                }
            }
            for p in &step.ports {
                a.push("-p".into());
                a.push(p.canonical());
            }
            a.push("-w".into());
            a.push(workdir.clone());
            // Definition options last so their explicit values win over
            // jobque's defaults, then the flags jobque must control: the
            // container name and the tracking labels (a definition cannot
            // spoof jobque.job_id/jobque.attempt even if a future option path
            // slips past the validator).
            a.extend(run_options);
            a.extend([
                "--rm".into(),
                "--name".into(),
                container_name.clone(),
                "--label".into(),
                format!("jobque.job_id={}", job.job_id),
                "--label".into(),
                format!("jobque.attempt={}", job.attempt),
            ]);
            a.push(step.image.clone());
            a.extend(step.command.clone());
            argv = a.clone();
            command = Command::new(&cfg.docker);
            command.args(&a);
            command.envs(docker_env.iter());
        } else if step.run.is_some() || !step.volumes.is_empty() {
            // The local runner has no container: named volumes and -i/-t have
            // no meaning here, and silently ignoring them would change what
            // the job does.
            return Err(format!(
                "step {}: the run and volumes fields are only supported by the docker runner (JOBQUE_RUNNER=docker)",
                step.name
            ));
        } else {
            // Local test runner: execute the command directly in the scratch dir.
            env.insert(
                "JOBQUE_OUTPUT_PATH".into(),
                out_real.to_string_lossy().to_string(),
            );
            env.insert(
                "JOBQUE_ERROR_PATH".into(),
                err_real.to_string_lossy().to_string(),
            );
            let mut it = step.command.iter();
            let prog = it
                .next()
                .cloned()
                .ok_or_else(|| "empty command".to_string())?;
            argv = vec![prog.clone()];
            command = Command::new(prog);
            command.args(it);
            command.current_dir(&sd);
            command.envs(&env);
        }
        let _ = argv; // available for diagnostics
        if cfg.runner == "docker" && job.service {
            command.stdout(Stdio::piped()); // capture `docker run -d` container id
        } else {
            command.stdout(Stdio::from(open_log(&out_real.to_string_lossy())?));
        }
        if join {
            // stderr reuses the same file handle by opening a second append fd.
            command.stderr(Stdio::from(open_log(&out_real.to_string_lossy())?));
        } else {
            command.stderr(Stdio::from(open_log(&err_real.to_string_lossy())?));
        }
        // The docker CLI rejects `docker run -it` unless its own stdin is a
        // terminal, so a queued (non-service) job with both flags gets a pty.
        // `_pty_master` stays open until this step finishes: no writer means
        // the container's stdin is open but idle, which is what -i requests.
        let mut _pty_master: Option<File> = None;
        if needs_pty {
            match open_pty() {
                Ok((master, slave)) => {
                    command.stdin(Stdio::from(slave));
                    _pty_master = Some(master);
                }
                Err(e) => {
                    cleanup_container(cfg, "", &container_name);
                    return fail(
                        db,
                        cfg,
                        &job,
                        Outcome::Permanent,
                        &format!("step {}: pty for -it: {}", step.name, e),
                        1,
                        si,
                    );
                }
            }
        }

        let mut child = Some(match command.spawn() {
            Ok(c) => c,
            Err(e) => {
                cleanup_container(cfg, "", &container_name);
                let reason = format!("spawn step {}: {}", si, e);
                return fail(db, cfg, &job, Outcome::Permanent, &reason, -1, si);
            }
        });
        let mut child_id = String::new();
        if cfg.runner == "docker" && job.service {
            // `docker run -d` blocks through an image pull and container start;
            // that can take minutes.  The lease was armed by dequeue, and the
            // wait below is outside the refresh loop, so extend it for the
            // startup phase and reset it once the container id is known.
            let startup_lease = iso_from(epoch_now() + cfg.lease_seconds.max(600));
            set_fields(db, job_id, &[("lease_expires_at", startup_lease.clone())]);
            job.lease_expires_at = Some(startup_lease);
            let out = child
                .take()
                .unwrap()
                .wait_with_output()
                .map_err(|e| e.to_string())?;
            child_id = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !out.status.success() {
                let err = String::from_utf8_lossy(&out.stderr).to_string();
                cleanup_container(cfg, "", &container_name);
                return fail(
                    db,
                    cfg,
                    &job,
                    Outcome::Permanent,
                    &format!("docker run failed: {}", err.trim()),
                    -1,
                    si,
                );
            }
            set_fields(db, job_id, &[("container_id", child_id.clone())]);
            let lease = iso_from(epoch_now() + cfg.lease_seconds);
            set_fields(db, job_id, &[("lease_expires_at", lease.clone())]);
            job.lease_expires_at = Some(lease);
        }

        let mut step_clock = ActiveClock::new();
        let mut last_lease = Instant::now();
        let mut paused = false;
        let success: bool = loop {
            std::thread::sleep(Duration::from_millis(cfg.poll_ms.max(10)));
            let st = state(db, job_id).unwrap_or(JobState::A);
            if st == JobState::S && !paused {
                let _ = container_pause(cfg, pause_target(&child_id, &container_name));
                paused = true;
                job_clock.pause();
                step_clock.pause();
            } else if st != JobState::S && paused {
                let _ = container_unpause(cfg, pause_target(&child_id, &container_name));
                paused = false;
                job_clock.resume();
                step_clock.resume();
                // A suspension is not worker death: hand the lease a full
                // lifetime again instead of expiring on the first poll after
                // a resume that outlived the old deadline.
                let lease = iso_from(epoch_now() + cfg.lease_seconds);
                set_fields(db, job_id, &[("lease_expires_at", lease.clone())]);
                job.lease_expires_at = Some(lease);
                last_lease = Instant::now();
            }
            if matches!(st, JobState::A | JobState::C | JobState::E | JobState::T) {
                cleanup_container(cfg, &child_id, &container_name);
                if let Some(c) = child.as_mut() {
                    let _ = c.kill();
                }
                return Ok(());
            }
            if let Some(max_rt) = job.max_runtime_seconds {
                if !paused && max_rt > 0 && job_clock.elapsed().as_secs() as i64 >= max_rt {
                    cleanup_container(cfg, &child_id, &container_name);
                    if let Some(c) = child.as_mut() {
                        let _ = c.kill();
                    }
                    return fail(
                        db,
                        cfg,
                        &job,
                        Outcome::Transient,
                        "max runtime exceeded",
                        -1,
                        si,
                    );
                }
            }
            if let Some(timeout) = job.timeout_seconds {
                if !paused && timeout > 0 && step_clock.elapsed().as_secs() as i64 >= timeout {
                    cleanup_container(cfg, &child_id, &container_name);
                    if let Some(c) = child.as_mut() {
                        let _ = c.kill();
                    }
                    return fail(db, cfg, &job, Outcome::Transient, "timeout exceeded", -1, si);
                }
            }
            if !paused {
                if let Some(lease) = job.lease_expires_at.as_deref().and_then(iso_to) {
                    if epoch_now() > lease {
                        cleanup_container(cfg, &child_id, &container_name);
                        if let Some(c) = child.as_mut() {
                            let _ = c.kill();
                        }
                        return fail(db, cfg, &job, Outcome::Transient, "lease expired", -1, si);
                    }
                }
            }
            // Every running job renews its own lease. The lease proves that a
            // worker is alive (crash recovery); it is not a runtime cap. The
            // runtime limits are `maxRuntimeSeconds` (whole job) and
            // `timeoutSeconds` (each step).
            if !paused
                && last_lease.elapsed().as_secs() >= cfg.lease_refresh_seconds.max(1) as u64
            {
                let lease = iso_from(epoch_now() + cfg.lease_seconds);
                set_fields(db, job_id, &[("lease_expires_at", lease.clone())]);
                // The loop below checks job.lease_expires_at, so the in-memory
                // lease must advance with the refreshed DB row or the refresh
                // would have no effect and the lease would still expire.
                job.lease_expires_at = Some(lease);
                last_lease = Instant::now();
            }
            // A service that exits (even with status 0) is no longer serving:
            // restart it through the normal transient retry path
            if let Some(c) = child.as_mut() {
                match c.try_wait() {
                    Ok(Some(s)) => {
                        if job.service {
                            cleanup_container(cfg, &child_id, &container_name);
                            return fail(
                                db,
                                cfg,
                                &job,
                                Outcome::Transient,
                                "service container exited unexpectedly",
                                -1,
                                si,
                            );
                        }
                        break s.success();
                    }
                    Ok(None) => {}
                    Err(e) => {
                        let r = format!("wait: {}", e);
                        cleanup_container(cfg, &child_id, &container_name);
                        return fail(db, cfg, &job, classify(&r), &r, -1, si);
                    }
                }
            } else if job.service && !child_id.is_empty() && !container_exists(cfg, &child_id) {
                cleanup_container(cfg, &child_id, &container_name);
                return fail(
                    db,
                    cfg,
                    &job,
                    Outcome::Transient,
                    "service container exited unexpectedly",
                    -1,
                    si,
                );
            }
        };
        if !success {
            let detail = std::fs::read_to_string(&err_real)
                .unwrap_or_default()
                .lines()
                .rev()
                .take(5)
                .collect::<Vec<_>>()
                .join(" ");
            // Non-zero step exit is PERMANENT regardless of stderr contents.
            let reason = if detail.is_empty() {
                "non-zero exit".to_string()
            } else {
                detail
            };
            cleanup_container(cfg, &child_id, &container_name);
            return fail(db, cfg, &job, Outcome::Permanent, &reason, 1, si);
        }
        // Checkpoint: only after the step truly succeeded may a retry skip it.
        set_fields(db, job_id, &[("resume_step", (si + 1).to_string())]);
    }
    succeed(db, cfg, &job);
    Ok(())
}

/// Stop the container of an R/S job that was orphaned by a daemon restart.
/// A service carries its real container id; a foreground run does not, so its
/// deterministic name (`jq_<seq>_<attempt>_<step>`) is used with the step the
/// worker was on (`resume_step` is the current step until that step succeeds).
fn stop_recovered_container(cfg: &RunnerConfig, j: &Job) {
    if cfg.runner != "docker" {
        return;
    }
    let id = j.container_id.as_deref().unwrap_or("");
    if !id.is_empty() {
        let _ = container_stop(cfg, id);
    }
    let name = format!(
        "jq_{}_{}_{}",
        j.seq,
        j.attempt,
        j.resume_step.max(0)
    );
    if !id.is_empty() && name == id {
        return;
    }
    let _ = container_stop(cfg, &name);
}

/// Startup recovery: orphan containers, suspended jobs and stale leases.
pub fn recover_on_start(db: &Db, cfg: &RunnerConfig) -> Result<()> {
    let mut jobs = db.list_jobs(None, None)?;
    let rs: Vec<&Job> = jobs
        .iter()
        .filter(|j| matches!(j.state, JobState::R | JobState::S))
        .collect();
    let rs_ids: HashSet<String> = rs.iter().map(|j| j.job_id.clone()).collect();

    // 1. Stop orphan containers: ours by label, but not tied to an R/S job.
    if cfg.runner == "docker" {
        if let Ok(out) = Command::new(&cfg.docker)
            .args(["ps", "-aq", "--filter", "label=jobque.job_id"])
            .output()
        {
            let text = String::from_utf8_lossy(&out.stdout);
            for cid in text.lines().map(str::trim).filter(|s| !s.is_empty()) {
                let label = Command::new(&cfg.docker)
                    .args([
                        "inspect",
                        "--format",
                        "{{index .Config.Labels \"jobque.job_id\"}}",
                        "--",
                        cid,
                    ])
                    .output()
                    .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                    .unwrap_or_default();
                if !rs_ids.contains(&label) {
                    let _ = container_stop(cfg, cid);
                }
            }
        }
    }

    // 2. No worker thread survives a daemon restart, so every R/S row is
    //    orphaned even when its lease has not expired yet.  Stop its container
    //    and requeue it with a fresh attempt (which also isolates the
    //    deterministic container name) without consuming retry_limit.  The
    //    old code only recovered expired leases and left a freshly restarted
    //    job R forever, occupying a class slot.  resume_step is preserved so a
    //    checkpointed job restarts at the failed step.
    for j in &rs {
        if cfg.runner == "local" {
            // A local runner child is reparented to init when jobqd dies and
            // there is no recorded child pid/group to stop safely.  Retrying
            // it would run the same command twice against the same output;
            // archive the orphan instead.  (docker jobs have a deterministic
            // container name and are stopped and requeued below.)
            db.set_fields(
                &j.job_id,
                &[
                    ("state", "A".into()),
                    ("exit_status", "-1".into()),
                    ("finished_at", iso_now()),
                    ("lease_expires_at", "".into()),
                    ("container_id", "".into()),
                    ("suspended_at", "".into()),
                ],
            )?;
            audit(
                db,
                "fail",
                &j.job_id,
                &serde_json::json!({
                    "reason": "daemon restart: local runner child cannot be stopped after restart; archived to avoid duplicate execution",
                    "attempt": j.attempt,
                })
                .to_string(),
            );
            continue;
        }
        stop_recovered_container(cfg, j);
        let qat = iso_now();
        db.set_fields(
            &j.job_id,
            &[
                ("state", "Q".into()),
                ("attempt", (j.attempt + 1).to_string()),
                ("queued_at", qat),
                ("container_id", "".into()),
                ("lease_expires_at", "".into()),
                ("suspended_at", "".into()),
                ("finished_at", "".into()),
                ("started_at", "".into()),
            ],
        )?;
        audit(
            db,
            "transition",
            &j.job_id,
            &serde_json::json!({
                "from": j.state.code(),
                "to": "Q",
                "reason": "daemon restart: no worker survived; container stopped",
            })
            .to_string(),
        );
    }

    // Refresh the snapshot: step 4/5 must see the requeued Q rows (otherwise
    // step 5 deletes the scratch of a checkpointed job that was just moved
    // from R to Q).
    if !rs.is_empty() {
        jobs = db.list_jobs(None, None)?;
    }

    // 3. Retry states left by a previous process go back to Q.  A C row left
    //    by a crash between complete and archive is a successful job: finish
    //    it.  An E left by the pre-0.16 kill path (audit action `kill`) is a
    //    cancellation, not a crash: finalize it as A/130 so an upgrade cannot
    //    resurrect it.
    for j in &jobs {
        if j.state == JobState::C {
            db.set_fields(
                &j.job_id,
                &[
                    ("state", "A".into()),
                    ("lease_expires_at", "".into()),
                    ("container_id", "".into()),
                ],
            )?;
            audit(
                db,
                "archive",
                &j.job_id,
                "{\"actor\":\"recovery\",\"from\":\"C\"}",
            );
            continue;
        }
        if matches!(j.state, JobState::E | JobState::T) {
            if j.state == JobState::E {
                let cancelled = db
                    .audit_rows(Some("jobs"), Some(&j.job_id), None)
                    .unwrap_or_default()
                    .iter()
                    .any(|r| r.action == "kill" || r.action == "cancel");
                if cancelled {
                    db.set_fields(
                        &j.job_id,
                        &[
                            ("state", "A".into()),
                            ("exit_status", "130".into()),
                            ("lease_expires_at", "".into()),
                            ("container_id", "".into()),
                            ("suspended_at", "".into()),
                        ],
                    )?;
                    audit(
                        db,
                        "cancel",
                        &j.job_id,
                        "{\"actor\":\"recovery\",\"legacy\":\"E\"}",
                    );
                    continue;
                }
            }
            db.set_fields(
                &j.job_id,
                &[("state", "Q".into()), ("queued_at", iso_now())],
            )?;
        }
    }

    // 4. Orphan scratch: keep only jobs that can still resume.  A job that was
    //    just requeued from R is Q now and is kept when it had completed at
    //    least one step.
    if let Ok(rd) = std::fs::read_dir(scratch_root(cfg)) {
        for e in rd.flatten() {
            let id = e.file_name().to_string_lossy().to_string();
            let keep = jobs.iter().any(|j| {
                j.job_id == id
                    && j.resume_step > 0
                    && matches!(
                        j.state,
                        JobState::Q | JobState::W | JobState::T | JobState::E | JobState::S
                    )
            });
            if !keep {
                remove_scratch(cfg, &id, None);
            }
        }
    }
    Ok(())
}

/// Pause/resume support used by the UDS handler.
pub fn set_suspended(db: &Db, cfg: &RunnerConfig, job_id: &str, suspend: bool) -> Result<()> {
    let j = db.get_job(job_id)?.ok_or_else(|| "no job".to_string())?;
    let id = j.container_id.clone().unwrap_or_default();
    if suspend {
        container_pause(cfg, &id)?;
        db.set_fields(
            job_id,
            &[("state", "S".into()), ("suspended_at", iso_now())],
        )?;
    } else {
        container_unpause(cfg, &id)?;
        let delay = j
            .suspended_at
            .as_deref()
            .and_then(iso_to)
            .map(|t| (epoch_now() - t).max(0))
            .unwrap_or(0);
        let mut f: Vec<(&str, String)> = vec![("state", "R".into()), ("suspended_at", "".into())];
        if let Some(v) = j
            .lease_expires_at
            .as_deref()
            .and_then(iso_to)
            .map(|t| iso_from(t + delay))
        {
            f.push(("lease_expires_at", v));
        }
        db.set_fields(job_id, &f)?;
    }
    db.audit(
        "user",
        if suspend { "suspend" } else { "resume" },
        "jobs",
        job_id,
        "{}",
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn active_clock_stops_while_paused() {
        let mut c = ActiveClock::new();
        std::thread::sleep(Duration::from_millis(60));
        let before = c.elapsed();
        assert!(before >= Duration::from_millis(40), "elapsed must grow: {before:?}");
        c.pause();
        std::thread::sleep(Duration::from_millis(80));
        let frozen = c.elapsed();
        assert!(frozen <= before + Duration::from_millis(20), "pause must freeze: {before:?} -> {frozen:?}");
        c.resume();
        std::thread::sleep(Duration::from_millis(60));
        assert!(c.elapsed() >= frozen + Duration::from_millis(40), "resume must continue");
        // A second pause/resume cycle accumulates instead of resetting.
        let mark = c.elapsed();
        c.pause();
        std::thread::sleep(Duration::from_millis(40));
        c.resume();
        assert!(c.elapsed() >= mark, "cycles must not rewind");
    }

    #[test]
    fn pause_target_prefers_the_captured_container_id() {
        assert_eq!(pause_target("abc123", "jq_7_1_0"), "abc123");
        // A foreground (non-service) run has no captured id: the unique
        // tracking name is what docker knows the container by.
        assert_eq!(pause_target("", "jq_7_1_0"), "jq_7_1_0");
    }


    fn temp_root(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let p = std::env::temp_dir().join(format!(
            "jobque-exec-{}-{}-{}",
            tag,
            std::process::id(),
            nanos
        ));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn pty_pair_gives_both_ends_a_terminal() {
        use std::os::fd::AsRawFd;
        let (master, slave) = open_pty().expect("open pty");
        unsafe {
            assert_eq!(libc::isatty(master.as_raw_fd()), 1, "master must be a tty");
            assert_eq!(libc::isatty(slave.as_raw_fd()), 1, "slave must be a tty");
        }
        let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::ioctl(slave.as_raw_fd(), libc::TIOCGWINSZ, &mut ws) };
        assert_eq!(rc, 0, "window size must be queryable");
        assert_eq!((ws.ws_row, ws.ws_col), (24, 80));
    }

    #[test]
    fn execution_time_dsn_checks_and_modes() {
        let root = temp_root("root");
        let outside = temp_root("outside");
        let mut cfg = RunnerConfig::new(&root.to_string_lossy());
        cfg.allowed_root = root.to_string_lossy().to_string();
        let link = root.join("escape");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        // A symlink component under the allowed root is refused even when the
        // lexical path is inside the root.
        let bad = prepare_dsn(&cfg, "escape/secret", true);
        assert!(
            bad.is_err(),
            "symlink component must be rejected at execution time"
        );

        let real = prepare_dsn(&cfg, "data/out.log", true).unwrap();
        assert_eq!(
            std::fs::metadata(&real).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let sd = prepare_scratch(&cfg, "test-job", 1).unwrap();
        assert_eq!(
            std::fs::metadata(&sd).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let log = sd.join("stdout.log");
        let f = open_log(&log.to_string_lossy()).unwrap();
        drop(f);
        assert_eq!(
            std::fs::metadata(&log).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn secret_files_are_read_and_symlinks_rejected() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let root = temp_root("secret-root");
        let dir = root.join("secrets");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let f = dir.join("token");
        std::fs::write(&f, "value\n").unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o600)).unwrap();
        let mut cfg = RunnerConfig::new(&root.to_string_lossy());
        cfg.secrets_dir = Some(dir.to_string_lossy().to_string());
        assert_eq!(load_secret(&cfg, "token").unwrap(), "value");
        assert!(load_secret(&cfg, "missing").is_err());
        assert!(load_secret(&cfg, "../token").is_err());
        let link = dir.join("link");
        symlink(&f, &link).unwrap();
        assert!(load_secret(&cfg, "link").is_err());
        // A group/world-readable secret file is refused.
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(load_secret(&cfg, "token").is_err());
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o600)).unwrap();
        // A world-readable secrets directory is refused.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(load_secret(&cfg, "token").is_err());
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod security_args_tests {
    use super::*;
    use crate::policy::ImageProfile;

    fn names(v: &[String]) -> Vec<&str> {
        v.iter().map(String::as_str).collect()
    }

    #[test]
    fn default_args_keep_hardening() {
        let a = docker_security_args(None, Some((1000, 1000)));
        assert_eq!(
            names(&a),
            [
                "--cap-drop",
                "ALL",
                "--security-opt",
                "no-new-privileges",
                "--user",
                "1000:1000"
            ]
        );
    }

    #[test]
    fn raw_run_line_gets_hardened_caps_without_a_forced_user() {
        // A definition that wrote a complete docker run line keeps docker's
        // own container user (the image default); jobque still drops caps and
        // sets no-new-privileges.
        let a = docker_security_args(None, None);
        assert_eq!(names(&a), ["--cap-drop", "ALL", "--security-opt", "no-new-privileges"]);
    }

    #[test]
    fn raw_run_line_skips_the_image_profile() {
        use crate::policy::SecurityPolicy;
        let policy = SecurityPolicy::default();
        let image = "nousresearch/hermes-agent:latest";
        // Options-only run lines keep the operator profile (hermes CLI shim).
        let prof = profile_for_step(&policy, image, false).expect("profile applies");
        assert_eq!(prof.entrypoint.as_deref(), Some("/opt/hermes/bin/hermes"));
        // A complete docker run line uses the image's own entrypoint/user, as
        // a plain `docker run` does.
        assert!(profile_for_step(&policy, image, true).is_none());
    }

    #[test]
    fn profile_can_opt_out_and_set_user() {
        let p = ImageProfile {
            user: Some("10000:10000".into()),
            cap_drop: false,
            no_new_privileges: false,
            ..ImageProfile::default()
        };
        let a = docker_security_args(Some(&p), Some((1000, 1000)));
        assert_eq!(names(&a), ["--user", "10000:10000"]);
    }

    #[test]
    fn profile_can_set_user_while_keeping_hardening() {
        let p = ImageProfile {
            user: Some("10000:10000".into()),
            ..ImageProfile::default()
        };
        let a = docker_security_args(Some(&p), Some((1000, 1000)));
        assert_eq!(
            names(&a),
            [
                "--cap-drop",
                "ALL",
                "--security-opt",
                "no-new-privileges",
                "--user",
                "10000:10000"
            ]
        );
    }

    #[test]
    fn profile_user_and_hardened_defaults() {
        let profile = ImageProfile {
            user: Some("10000:10000".into()),
            ..ImageProfile::default()
        };
        assert_eq!(names(&docker_security_args(Some(&profile), Some((1000, 1000)))), ["--cap-drop", "ALL", "--security-opt", "no-new-privileges", "--user", "10000:10000"]);
        assert_eq!(
            names(&docker_security_args(None, Some((1234, 5678)))),
            ["--cap-drop", "ALL", "--security-opt", "no-new-privileges", "--user", "1234:5678"]
        );
    }

    #[test]
    fn profile_entrypoint_is_only_a_default() {
        let profile = ImageProfile {
            entrypoint: Some("/opt/hermes/bin/hermes".into()),
            ..ImageProfile::default()
        };
        // A definition's own --entrypoint is passed through in the raw run
        // line after this argument, so docker's last-one-wins gives it the
        // final say (proved end to end in tests/e2e_docker.sh).
        assert_eq!(
            entrypoint_args(Some(&profile)),
            vec![
                "--entrypoint".to_string(),
                "/opt/hermes/bin/hermes".to_string()
            ]
        );
        assert!(entrypoint_args(None).is_empty());
    }
}
