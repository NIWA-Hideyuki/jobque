//! Authoritative shared contract for jobque (Rust port).
//! Every module sees exactly these types. Keep this file authoritative.

use std::collections::BTreeMap;
use std::fmt;

pub const VERSION: &str = "0.17.1";
pub const ID_SUFFIX: &str = ".jobque.local";
pub const DEFAULT_DB: &str = "~/.local/state/jobque/jobque.db";
pub const DEFAULT_SOCK: &str = "~/.local/state/jobque/jobqd.sock";
pub const DEFAULT_CATALOG: &str = "~/.config/jobque/defs/";
pub const DEFAULT_ROOT: &str = "~/srv/jobque";
pub const DEFAULT_METRICS: &str = "~/.local/state/jobque/metrics.prom";
pub const DEFAULT_AUDIT_DAYS: i64 = 90;
pub const IDLE_AGING_SECONDS: i64 = 60;
pub const MAX_AGING: i64 = 5;
/// Lease lifetime. The lease is a worker-liveness token, not a runtime cap:
/// a running job renews it (see `LEASE_REFRESH_SECONDS`) and only a job whose
/// worker stopped renewing (crash, kill -9) is reclaimed after this window.
pub const LEASE_SECONDS: i64 = 120;
/// How often a running job renews its lease. Three missed renewals still fit
/// inside `LEASE_SECONDS`, so a slow DB write does not expire a live job.
pub const LEASE_REFRESH_SECONDS: i64 = 30;

/// Job state codes from spec 4.3.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum JobState {
    Q, H, W, R, S, E, T, C, A,
}
impl JobState {
    pub fn code(self) -> &'static str {
        match self {
            JobState::Q => "Q", JobState::H => "H", JobState::W => "W",
            JobState::R => "R", JobState::S => "S", JobState::E => "E",
            JobState::T => "T", JobState::C => "C", JobState::A => "A",
        }
    }
    pub fn from_code(s: &str) -> Option<Self> {
        match s {
            "Q" => Some(JobState::Q), "H" => Some(JobState::H),
            "W" => Some(JobState::W), "R" => Some(JobState::R),
            "S" => Some(JobState::S), "E" => Some(JobState::E),
            "T" => Some(JobState::T), "C" => Some(JobState::C),
            "A" => Some(JobState::A), _ => None,
        }
    }
    pub fn is_terminal(self) -> bool { matches!(self, JobState::C | JobState::A) }
    pub fn is_active(self) -> bool {
        matches!(self, JobState::Q | JobState::W | JobState::R | JobState::S | JobState::H)
    }
    pub fn is_running(self) -> bool { matches!(self, JobState::R | JobState::S) }
    /// Human readable name (used by the TUI legend and the control CLI).
    pub fn name(self) -> &'static str {
        match self {
            JobState::Q => "Queued", JobState::H => "Held", JobState::W => "Waiting",
            JobState::R => "Running", JobState::S => "Suspended", JobState::E => "Exiting",
            JobState::T => "Retrying", JobState::C => "Completed", JobState::A => "Archived",
        }
    }
}
impl fmt::Display for JobState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str(self.code()) }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Trigger { Manual, Schedule }
impl Trigger {
    pub fn as_str(self) -> &'static str {
        match self { Trigger::Manual => "manual", Trigger::Schedule => "schedule" }
    }
    pub fn from_str(s: &str) -> Option<Self> {
        match s { "manual" => Some(Trigger::Manual), "schedule" => Some(Trigger::Schedule), _ => None }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum PullPolicy { #[default] IfNotPresent, Always, Never }
impl PullPolicy {
    pub fn as_docker(self) -> &'static str {
        match self { PullPolicy::IfNotPresent => "missing", PullPolicy::Always => "always", PullPolicy::Never => "never" }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum NetworkMode { #[default] None, Bridge }
impl NetworkMode {
    pub fn as_docker(self) -> &'static str {
        match self { NetworkMode::None => "none", NetworkMode::Bridge => "bridge" }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Disp { Shr, Old, New, Mod }
impl Disp {
    pub fn as_str(self) -> &'static str {
        match self { Disp::Shr => "SHR", Disp::Old => "OLD", Disp::New => "NEW", Disp::Mod => "MOD" }
    }
    pub fn writable(self) -> bool { matches!(self, Disp::Old | Disp::New | Disp::Mod) }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, Default)]
pub struct Ds {
    pub name: String,
    pub dsn: String,
    pub disp: Option<Disp>,
}

/// A dependency edge. `dependsOn` entries name a definition and gate on the
/// newest job of that definition; `after` entries name an explicit job id.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "lowercase")]
pub enum Dep {
    Def(String),
    Job(String),
}
impl Dep {
    pub fn kind(&self) -> &'static str {
        match self { Dep::Def(_) => "definition", Dep::Job(_) => "job" }
    }
    pub fn value(&self) -> &str {
        match self { Dep::Def(v) | Dep::Job(v) => v }
    }
}

/// A normalized docker port mapping: BIND:HOST:CONTAINER/PROTO.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PortSpec {
    pub bind: String,
    pub host: u16,
    pub container: u16,
    pub protocol: String,
}
impl PortSpec {
    /// Canonical string passed verbatim to `docker -p`.
    pub fn canonical(&self) -> String {
        format!("{}:{}:{}/{}", self.bind, self.host, self.container, self.protocol)
    }
    pub fn endpoint(&self) -> String {
        format!("http://{}:{} -> container {}/{}", self.bind, self.host, self.container, self.protocol)
    }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, Default)]
pub struct Resources {
    pub cpu: i64,
    pub memory: String,
    pub gpu: i64,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, Default)]
pub struct Step {
    pub name: String,
    pub image: String,
    /// Raw `docker run` argument line (options and optional image/command).
    /// Restricted to -i/-t/-v by the parser; see `docker_run`.
    #[serde(default)]
    pub run: Option<String>,
    /// Named-volume mounts (`NAME:CONTAINER[:ro|rw]`). Same validation as
    /// `-v` in `run`, but a first-class field so a definition does not need
    /// a raw docker run line just to attach a volume.
    #[serde(default)]
    pub volumes: Vec<String>,
    pub pull_policy: PullPolicy,
    pub network: NetworkMode,
    pub working_dir: String,
    pub command: Vec<String>,
    pub resources: Resources,
    pub environment: BTreeMap<String, String>,
    /// Environment variable -> file name under the daemon's secrets dir.
    /// Only the reference is stored in the job row; the value is read at
    /// execution time and never written to the DB or audit log.
    #[serde(default)]
    pub secrets: BTreeMap<String, String>,
    pub inputs: Vec<Ds>,
    pub outputs: Vec<Ds>,
    pub ports: Vec<PortSpec>,
    pub condition: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Freq { Daily, Weekly, Monthly }
impl Freq {
    pub fn as_str(self) -> &'static str {
        match self { Freq::Daily => "daily", Freq::Weekly => "weekly", Freq::Monthly => "monthly" }
    }
    pub fn from_str(s: &str) -> Option<Self> {
        match s { "daily" => Some(Freq::Daily), "weekly" => Some(Freq::Weekly), "monthly" => Some(Freq::Monthly), _ => None }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Overlap { Skip, Queue, Allow }
impl Overlap {
    pub fn as_str(self) -> &'static str {
        match self { Overlap::Skip => "skip", Overlap::Queue => "queue", Overlap::Allow => "allow" }
    }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct ScheduleSpec {
    pub enabled: bool,
    pub timezone: String,
    pub freq: Freq,
    pub interval: i64,
    pub time: String,
    pub byweekday: Vec<String>,
    pub bymonthday: Vec<i64>,
    pub start_on: Option<String>,
    pub end_on: Option<String>,
    pub max_runs: Option<i64>,
    pub overlap: Overlap,
    pub catch_up: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ArrayOnFailure { Continue, FailFast }
impl ArrayOnFailure {
    pub fn as_str(self) -> &'static str {
        match self { ArrayOnFailure::Continue => "continue", ArrayOnFailure::FailFast => "fail-fast" }
    }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct ArraySpec {
    pub count: i64,
    pub start: i64,
    pub step: i64,
    pub max_concurrent: Option<i64>,
    pub on_failure: ArrayOnFailure,
    /// When true, a `dependsOn` edge to this array waits for every element of
    /// the newest array submission to archive successfully.  The default
    /// (false) preserves the historic "newest element only" semantics.
    pub barrier: bool,
}

/// Parsed and validated job definition (the `spec` block plus identity).
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, Default)]
pub struct JobSpec {
    pub api_version: String,
    pub kind: String,
    pub name: String,
    pub class: String,
    pub priority: i64,
    pub execution_time: Option<String>,
    pub retry_limit: i64,
    pub timeout_seconds: Option<i64>,
    /// Wall-clock cap for one attempt of the whole job (all steps), excluding
    /// time spent suspended. `None` means unlimited. Distinct from
    /// `timeout_seconds`, which is measured per step.
    pub max_runtime_seconds: Option<i64>,
    /// How long a queued job may wait on a dependency before being finalized
    /// with exit 124. `None`/0 means unlimited.
    pub dependency_timeout_seconds: Option<i64>,
    /// `wait` (default) or `fail`: what to do when a dependency edge is
    /// terminally failed (parent A non-zero, E, barrier failure).
    pub on_dependency_failure: String,
    pub rerunable: bool,
    pub hold: bool,
    pub output: Option<String>,
    pub error: Option<String>,
    pub join: Option<String>,
    pub service: bool,
    pub extends: Option<String>,
    /// Definition-level dependencies (`dependsOn`).
    #[serde(default)]
    pub depends_on: Vec<String>,
    /// Explicit job-id dependencies (`after`).
    #[serde(default)]
    pub after: Vec<String>,
    pub steps: Vec<Step>,
    pub schedule: Option<ScheduleSpec>,
    pub array: Option<ArraySpec>,
}

/// A row in `jobs`.
#[derive(Clone, Debug)]
pub struct Job {
    pub job_id: String,
    pub seq: i64,
    pub job_name: String,
    pub owner: String,
    pub owner_uid: u32,
    pub class: String,
    pub priority: i64,
    pub state: JobState,
    pub execution_time: Option<String>,
    pub lease_expires_at: Option<String>,
    pub timeout_seconds: Option<i64>,
    pub max_runtime_seconds: Option<i64>,
    pub dependency_timeout_seconds: Option<i64>,
    pub on_dependency_failure: String,
    pub suspended_at: Option<String>,
    pub submitted_at: String,
    pub queued_at: String,
    pub updated_at: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub worker_pid: Option<i64>,
    pub container_id: Option<String>,
    pub attempt: i64,
    /// Next step to execute. Steps before this index already completed and
    /// are skipped after a transient failure (checkpoint/resume).
    pub resume_step: i64,
    pub deps: Vec<Dep>,
    pub resources_cpu: i64,
    pub resources_memory: Option<String>,
    pub resources_gpu: i64,
    pub rerunable: bool,
    pub retry_limit: i64,
    pub hold_types: Vec<String>,
    pub exit_status: Option<i64>,
    pub environment: BTreeMap<String, String>,
    pub steps: Vec<Step>,
    pub working_dir: String,
    pub output_path: Option<String>,
    pub error_path: Option<String>,
    pub join_mode: Option<String>,
    pub service: bool,
    pub definition_id: Option<String>,
    pub trigger: Trigger,
    pub schedule_run: Option<i64>,
    pub array_id: Option<String>,
    pub array_index: Option<i64>,
    pub array_count: Option<i64>,
    pub array_barrier: bool,
}

#[derive(Clone, Debug)]
pub struct Queue {
    pub class: String,
    pub max_concurrent: i64,
    pub weight: i64,
    pub description: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct JobDefinition {
    pub def_id: String,
    pub path: String,
    pub source_hash: String,
    pub source: String,
    pub valid: bool,
    pub validation_error: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub last_submitted_at: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Schedule {
    pub def_id: String,
    pub enabled: bool,
    pub status: String,
    pub timezone: String,
    pub freq: Freq,
    pub interval: i64,
    pub time_of_day: String,
    pub byweekday: Vec<String>,
    pub bymonthday: Vec<i64>,
    pub start_on: Option<String>,
    pub end_on: Option<String>,
    pub max_runs: Option<i64>,
    pub overlap: Overlap,
    pub catch_up: bool,
    pub run_count: i64,
    pub fired_count: i64,
    pub next_run_at: String,
    pub last_run_at: Option<String>,
    pub updated_at: String,
}

#[derive(Clone, Debug, Default)]
pub struct AuditRow {
    pub id: i64,
    pub at: String,
    pub actor: String,
    pub action: String,
    pub target_type: String,
    pub target_id: String,
    pub detail: String,
}

#[derive(Clone, Debug, Default)]
pub struct Explain {
    pub job_id: String,
    pub class: String,
    pub state: String,
    pub priority: i64,
    pub queued_at: String,
    pub wait_seconds: i64,
    pub aging: i64,
    pub effective: i64,
    pub weight: i64,
    pub max_concurrent: i64,
    pub running: i64,
    pub reasons: Vec<String>,
    pub schedule_run: Option<i64>,
    pub next_run_at: Option<String>,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct ResourcesUsed { pub cpu: i64, pub mem_bytes: i64, pub gpu: i64 }

/// Validation error with an optional key path / line hint.
#[derive(Clone, Debug)]
pub struct ValidationError {
    pub path: String,
    pub message: String,
}
impl ValidationError {
    pub fn new(path: impl Into<String>, message: impl Into<String>) -> Self {
        Self { path: path.into(), message: message.into() }
    }
}
impl fmt::Display for ValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.path.is_empty() { write!(f, "{}", self.message) }
        else { write!(f, "{}: {}", self.path, self.message) }
    }
}
