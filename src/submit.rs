//! Submission: YAML spec -> `jobs` rows, array expansion, standard env, audit.

use std::collections::BTreeMap;

use crate::db::{upsert_schedule_tx, Db};
use crate::model::*;
use crate::util::{epoch_now, iso_from, iso_now, iso_to, parse_memory};
use crate::model::ID_SUFFIX;

pub type Result<T> = std::result::Result<T, String>;

#[derive(Clone, Copy)]
pub struct SubmitOpts<'a> {
    pub definition_id: Option<&'a str>,
    pub trigger: Trigger,
    pub schedule_run: Option<i64>,
    pub actor: &'a str,
    /// Periodic `overlap: queue`: insert as H with SCHED_OVERLAP hold.
    pub sched_overlap_hold: bool,
    /// Allow `after` to name a job that is already A-failed or E.  The
    /// default rejects it so a typo cannot create a permanent wait.
    pub allow_dead_deps: bool,
}

impl<'a> Default for SubmitOpts<'a> {
    fn default() -> Self {
        Self { definition_id: None, trigger: Trigger::Manual, schedule_run: None, actor: "user", sched_overlap_hold: false, allow_dead_deps: false }
    }
}

/// Build standard `JOBQUE_*` environment variables (they override YAML ones).
pub fn build_environment(spec: &JobSpec, job_id: &str, jobque_def_id: &str, schedule_run: Option<i64>, attempt: i64, array_index: Option<i64>, array_size: Option<i64>) -> BTreeMap<String, String> {
    let mut env: BTreeMap<String, String> = BTreeMap::new();
    for step in &spec.steps {
        for (k, v) in &step.environment { env.insert(k.clone(), v.clone()); }
    }
    env.insert("JOBQUE_JOB_ID".into(), job_id.to_string());
    env.insert("JOBQUE_DEF_ID".into(), jobque_def_id.to_string());
    env.insert("JOBQUE_CLASS".into(), spec.class.clone());
    env.insert("JOBQUE_SCHEDULE_RUN".into(), schedule_run.map(|n| n.to_string()).unwrap_or_default());
    env.insert("JOBQUE_ATTEMPT".into(), attempt.to_string());
    env.insert("JOBQUE_WORKDIR".into(), "/work".into());
    if let Some(i) = array_index { env.insert("JOBQUE_ARRAY_INDEX".into(), i.to_string()); }
    if let Some(n) = array_size { env.insert("JOBQUE_ARRAY_SIZE".into(), n.to_string()); }
    env
}

fn aggregate_resources(spec: &JobSpec) -> (i64, Option<String>, i64) {
    let mut cpu = 0i64; let mut gpu = 0i64; let mut mem: Option<String> = None;
    let mut mem_bytes = 0i64;
    for s in &spec.steps {
        cpu = cpu.max(s.resources.cpu);
        gpu = gpu.max(s.resources.gpu);
        if let Some(b) = parse_memory(&s.resources.memory) {
            if b > mem_bytes { mem_bytes = b; mem = Some(s.resources.memory.clone()); }
        } else if !s.resources.memory.is_empty() && mem.is_none() {
            mem = Some(s.resources.memory.clone());
        }
    }
    (cpu, mem, gpu)
}

/// Determine the initial state from hold / executionTime.
pub fn initial_state(spec: &JobSpec, force_hold: bool) -> (JobState, Vec<String>) {
    if force_hold {
        return (JobState::H, vec!["SCHED_OVERLAP".into()]);
    }
    if spec.hold { return (JobState::H, vec!["USER".into()]); }
    if let Some(t) = &spec.execution_time {
        if let Some(ts) = iso_to(t) {
            if ts > epoch_now() { return (JobState::W, vec![]); }
        }
    }
    (JobState::Q, vec![])
}

/// Insert one definition (expanding an array into N tasks) atomically.
/// Returns the full job ids in submission order.
pub fn submit_spec(db: &Db, spec: &JobSpec, opts: &SubmitOpts<'_>) -> Result<Vec<String>> {
    submit_spec_as(db, spec, opts, &whoami(), unsafe { libc::getuid() })
}

/// Same as `submit_spec`, but with an explicit owner identity. The HTTP API
/// uses the token principal here instead of the daemon's OS user.
pub fn submit_spec_as(
    db: &Db,
    spec: &JobSpec,
    opts: &SubmitOpts<'_>,
    owner: &str,
    owner_uid: u32,
) -> Result<Vec<String>> {
    let owner = owner.to_string();
    let now = iso_now();
    let (rcpu, rmem, rgpu) = aggregate_resources(spec);
    let (base_state, base_holds) = initial_state(spec, opts.sched_overlap_hold);

    let tasks: Vec<(Option<String>, Option<i64>, Option<i64>)> = match &spec.array {
        Some(a) => {
            // A one-second timestamp collided when two arrays were submitted in
            // the same second; include a nanosecond nonce so array groups stay
            // distinct.
            let nonce = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos() % 1_000_000_000)
                .unwrap_or(0);
            let array_id = format!("arr{}-{}", epoch_now(), nonce);
            (0..a.count).map(|k| {
                let idx = a.start + k * a.step;
                (Some(array_id.clone()), Some(idx), Some(a.count))
            }).collect()
        }
        None => vec![(None, None, None)],
    };

    let mut deps: Vec<Dep> = Vec::new();
    for d in &spec.depends_on { deps.push(Dep::Def(d.clone())); }
    for j in &spec.after { deps.push(Dep::Job(j.clone())); }
    if let Some(def) = opts.definition_id.filter(|s| !s.is_empty()) {
        if let Some(cycle) = crate::deps::definition_cycle(db, None, Some(def), spec) {
            return Err(format!("spec.dependsOn: {}", cycle));
        }
    }
    let mut ids = Vec::with_capacity(tasks.len());
    db.tx(|c| {
        crate::deps::validate_after_conn(c, &spec.after, opts.allow_dead_deps)?;
        if let Some(def) = opts.definition_id.filter(|s| !s.is_empty()) {
            let self_dep = spec.depends_on.iter().any(|d| d == def);
            if self_dep && spec.array.is_some() {
                return Err(
                    "spec.dependsOn: an array job cannot depend on its own definition \
                     (its elements would wait on each other)"
                        .into(),
                );
            }
            if self_dep {
                let prior: i64 = c
                    .query_row(
                        "SELECT COUNT(*) FROM jobs WHERE definition_id=?",
                        rusqlite::params![def],
                        |r| r.get(0),
                    )
                    .map_err(|e| e.to_string())?;
                if prior == 0 {
                    return Err(format!(
                        "spec.dependsOn: self-dependency {} has no prior job; submit a \
                         bootstrap run without dependsOn first",
                        def
                    ));
                }
            }
        }
        // Fairness: cap one owner's active jobs (running + queued). The check
        // runs inside the same write transaction as the inserts, and the whole
        // array is rejected atomically when it would exceed the cap.
        let limit: i64 = c
            .query_row(
                "SELECT value FROM meta WHERE key='max_active_per_owner'",
                [],
                |r| r.get::<_, String>(0),
            )
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        if limit > 0 {
            let active: i64 = c
                .query_row(
                    "SELECT COUNT(*) FROM jobs WHERE owner=? AND state IN ('Q','W','T','R','S')",
                    rusqlite::params![&owner],
                    |r| r.get(0),
                )
                .map_err(|e| e.to_string())?;
            if active + tasks.len() as i64 > limit {
                return Err(format!(
                    "owner {} quota: {} active + {} new exceeds max_active_per_owner {}",
                    owner, active, tasks.len(), limit
                ));
            }
        }
        for (array_id, array_index, array_size) in tasks {
            let seq = Db::next_seq(c)?;
            let job_id = format!("{}{}", seq, ID_SUFFIX);
            let def_id = opts.definition_id.unwrap_or("");
            let mut env = build_environment(spec, &job_id, def_id, opts.schedule_run, 1, array_index, array_size);
            if let Some(a) = &spec.array {
                env.insert("JOBQUE_ARRAY_ON_FAILURE".into(), a.on_failure.as_str().to_string());
                if let Some(mc) = a.max_concurrent {
                    if mc > 0 {
                        env.insert("JOBQUE_ARRAY_MAX_CONCURRENT".into(), mc.to_string());
                    }
                }
            }
            let name = if let (Some(_), Some(idx)) = (&array_id, array_index) {
                format!("{}[{}]", spec.name, idx)
            } else { spec.name.clone() };
            let array_count = spec.array.as_ref().map(|a| a.count);
            let array_barrier = spec.array.as_ref().map(|a| a.barrier).unwrap_or(false);
            let on_dependency_failure = if spec.on_dependency_failure.is_empty() {
                "wait".to_string()
            } else {
                spec.on_dependency_failure.clone()
            };
            let job = Job {
                job_id: job_id.clone(), seq, job_name: name, owner: owner.clone(), owner_uid,
                class: spec.class.clone(), priority: spec.priority, state: base_state,
                execution_time: spec.execution_time.clone(), lease_expires_at: None,
                timeout_seconds: spec.timeout_seconds, max_runtime_seconds: spec.max_runtime_seconds,
                dependency_timeout_seconds: spec.dependency_timeout_seconds,
                on_dependency_failure,
                suspended_at: None,
                submitted_at: now.clone(), queued_at: now.clone(), updated_at: now.clone(),
                started_at: None, finished_at: None, worker_pid: None, container_id: None,
                attempt: 1, resume_step: 0, deps: deps.clone(),
                resources_cpu: rcpu, resources_memory: rmem.clone(), resources_gpu: rgpu,
                rerunable: spec.rerunable, retry_limit: spec.retry_limit,
                hold_types: base_holds.clone(), exit_status: None, environment: env,
                steps: spec.steps.clone(), working_dir: "/work".into(),
                output_path: spec.output.clone(), error_path: spec.error.clone(),
                join_mode: spec.join.clone(), service: spec.service,
                definition_id: opts.definition_id.map(|s| s.to_string()), trigger: opts.trigger,
                schedule_run: opts.schedule_run, array_id: array_id.clone(), array_index,
                array_count, array_barrier,
            };
            Db::insert_job_tx(c, &job)?;
            Db::audit_tx(c, opts.actor, "submit", "jobs", &job_id,
                &serde_json::json!({"class": job.class, "trigger": job.trigger.as_str(), "state": job.state.code()}).to_string())?;
            if let Some(def_id) = opts.definition_id {
                c.execute("UPDATE job_definitions SET last_submitted_at=? WHERE def_id=?",
                    rusqlite::params![now, def_id]).map_err(|e| e.to_string())?;
            }
            ids.push(job_id);
        }
        Ok(())
    })?;
    Ok(ids)
}

/// Re-run a job: back to Q, attempt+1, clear container.  A running or
/// suspended job is refused: its worker still owns the attempt, and queuing
/// the same row again would dispatch a second worker (two containers, two
/// writers to the same output path) and let the old worker overwrite the new
/// run's terminal state.  The state check is repeated in the UPDATE so a race
/// between the read and the write cannot slip a running job through.
pub fn rerun_job(db: &Db, job_id: &str, actor: &str) -> Result<()> {
    let job = db
        .get_job(job_id)?
        .ok_or_else(|| format!("no such job: {}", job_id))?;
    if matches!(job.state, JobState::R | JobState::S) {
        return Err(format!(
            "rerun blocked: job {} is {} (running or suspended); cancel it first",
            job_id,
            job.state.code()
        ));
    }
    if let Some(msg) = crate::deps::rerun_block(db, job_id)? {
        return Err(msg);
    }
    db.tx(|c| {
        let now = iso_now();
        let changed = c
            .execute(
                "UPDATE jobs SET state='Q',attempt=attempt+1,resume_step=0,container_id=NULL,\
                 lease_expires_at=NULL,finished_at=NULL,exit_status=NULL,suspended_at=NULL,\
                 worker_pid=NULL,hold_types='[]',queued_at=?,updated_at=? \
                 WHERE job_id=? AND state NOT IN ('R','S')",
                rusqlite::params![now, now, job_id],
            )
            .map_err(|e| e.to_string())?;
        if changed == 0 {
            return Err(format!(
                "rerun blocked: job {} started running while the rerun was requested",
                job_id
            ));
        }
        Db::audit_tx(c, actor, "rerun", "jobs", job_id, "{}")?;
        Ok(())
    })
}

/// Set or clear a USER hold.  Only waiting/held states can be held: holding a
/// running job would leave the worker running while the row says H, and
/// releasing it would put the same row back into Q and dispatch a second
/// worker for the still-running attempt.  Terminal jobs cannot be resurrected
/// by a hold/release cycle either.
pub fn hold_job(db: &Db, job_id: &str, actor: &str, set: bool) -> Result<()> {
    db.tx(|c| {
        let (state, holds): (String, String) = c
            .query_row(
                "SELECT state,COALESCE(hold_types,'[]') FROM jobs WHERE job_id=?",
                [job_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(|e| e.to_string())?;
        let mut v: Vec<String> = serde_json::from_str(&holds).unwrap_or_default();
        if set {
            if !matches!(state.as_str(), "Q" | "W" | "T" | "H") {
                return Err(format!(
                    "hold blocked: job {} is {} (only waiting/held jobs can be held)",
                    job_id, state
                ));
            }
            if !v.iter().any(|x| x == "USER") {
                v.push("USER".into());
            }
            c.execute(
                "UPDATE jobs SET state='H',hold_types=?,updated_at=? WHERE job_id=?",
                rusqlite::params![serde_json::to_string(&v).unwrap(), iso_now(), job_id],
            )
            .map_err(|e| e.to_string())?;
            Db::audit_tx(c, actor, "hold", "jobs", job_id, "{}")?;
        } else {
            if state != "H" {
                return Err(format!(
                    "release blocked: job {} is {} (not held)",
                    job_id, state
                ));
            }
            if !v.iter().any(|x| x == "USER") {
                return Err(format!(
                    "release blocked: job {} has no USER hold",
                    job_id
                ));
            }
            v.retain(|x| x != "USER");
            let new_state = if v.is_empty() { "Q" } else { "H" };
            c.execute(
                "UPDATE jobs SET state=?,hold_types=?,updated_at=? WHERE job_id=?",
                rusqlite::params![new_state, serde_json::to_string(&v).unwrap(), iso_now(), job_id],
            )
            .map_err(|e| e.to_string())?;
            Db::audit_tx(c, actor, "release", "jobs", job_id, "{}")?;
        }
        Ok(())
    })
}

/// Re-run only failed indices of an array (state A/E with non-zero exit status).
/// A NULL exit_status means the job never really failed and must be excluded (M19).
pub fn rerun_failed_indices(db: &Db, array_id: &str, actor: &str) -> Result<i64> {
    db.tx(|c| {
        let now = iso_now();
        let n = c.execute("UPDATE jobs SET state='Q',attempt=attempt+1,resume_step=0,container_id=NULL,queued_at=?,updated_at=? WHERE array_id=? AND state IN ('A','E') AND exit_status<>0",
            rusqlite::params![now, now, array_id]).map_err(|e| e.to_string())? as i64;
        Db::audit_tx(c, actor, "rerun_failed_indices", "jobs", array_id, &serde_json::json!({"changed": n}).to_string())?;
        Ok(n)
    })
}

/// Mark a schedule row as completed if max_runs fired or end_on passed.
pub fn maybe_complete_schedule(c: &rusqlite::Connection, def_id: &str) -> Result<bool> {
    let (fired, max, end_on): (i64, Option<i64>, Option<String>) = c.query_row(
        "SELECT fired_count,max_runs,end_on FROM schedules WHERE def_id=?", [def_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).map_err(|e| e.to_string())?;
    let done = max.map(|m| fired >= m).unwrap_or(false)
        || end_on.as_deref().and_then(|s| iso_to(s)).map(|t| t < epoch_now()).unwrap_or(false);
    if done {
        c.execute("UPDATE schedules SET status='completed',updated_at=? WHERE def_id=?",
            rusqlite::params![iso_now(), def_id]).map_err(|e| e.to_string())?;
    }
    Ok(done)
}

/// Refresh a schedule row's next_run_at inside a transaction.
pub fn bump_schedule(c: &rusqlite::Connection, s: &crate::model::Schedule, next: i64, fired: i64, ran: bool) -> Result<()> {
    let now = iso_now();
    c.execute("UPDATE schedules SET next_run_at=?,fired_count=?,run_count=run_count+?,last_run_at=?,updated_at=? WHERE def_id=?",
        rusqlite::params![iso_from(next), fired, if ran { 1 } else { 0 }, if ran { Some(now.as_str()) } else { s.last_run_at.as_deref() }, now, s.def_id])
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Used by catalog to persist a freshly computed schedule row transactionally.
pub fn put_schedule(c: &rusqlite::Connection, s: &crate::model::Schedule) -> Result<()> {
    upsert_schedule_tx(c, s)
}

pub fn whoami() -> String {
    std::env::var("USER").or_else(|_| std::env::var("LOGNAME")).unwrap_or_else(|_| {
        let uid = unsafe { libc::getuid() };
        format!("uid{}", uid)
    })
}
