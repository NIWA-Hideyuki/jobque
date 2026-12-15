//! Scheduler: weighted round robin across classes, aging, resource fills, dequeue.

use rusqlite::{params, Connection, OptionalExtension};
use crate::db::{Db, Result};
use crate::model::*;
use crate::util::{epoch_now, iso_from, iso_now, iso_to, parse_memory};

#[derive(Debug)]
pub struct Scheduler {
    pub cursor: usize,
    pub credit: i64,
    pub credit_cls: String,
    pub persist: bool,
    /// 0 = unlimited. Bounds one owner's running jobs so a single large array
    /// cannot occupy every class slot.
    pub max_running_per_owner: i64,
}
impl Default for Scheduler {
    fn default() -> Self {
        Self {
            cursor: 0, credit: 0, credit_cls: String::new(), persist: false,
            max_running_per_owner: 0,
        }
    }
}

pub fn aging(wait_seconds: i64) -> i64 { (wait_seconds / IDLE_AGING_SECONDS).clamp(0, MAX_AGING) }

pub fn effective_priority(j: &Job) -> i64 {
    let wait = iso_to(&j.queued_at).map(|t| (epoch_now() - t).max(0)).unwrap_or(0);
    j.priority + aging(wait)
}

pub fn running_resources(c: &Connection) -> Result<ResourcesUsed> {
    let mut st = c.prepare("SELECT resources_cpu,resources_memory,resources_gpu FROM jobs WHERE state IN ('R','S')").map_err(|e| e.to_string())?;
    let rows = st.query_map([], |r| {
        let mem: Option<String> = r.get(1)?;
        Ok((r.get::<_, i64>(0)?, mem.and_then(|m| parse_memory(&m)).unwrap_or(0), r.get::<_, i64>(2)?))
    }).map_err(|e| e.to_string())?;
    let mut out = ResourcesUsed::default();
    for r in rows.flatten() { out.cpu += r.0; out.mem_bytes += r.1; out.gpu += r.2; }
    Ok(out)
}

fn queues(c: &Connection) -> Result<Vec<Queue>> {
    let mut st = c.prepare("SELECT class,max_concurrent,weight,description FROM queues ORDER BY rowid").map_err(|e| e.to_string())?;
    let rows = st.query_map([], |r| Ok(Queue { class: r.get(0)?, max_concurrent: r.get(1)?, weight: r.get(2)?, description: r.get(3)? })).map_err(|e| e.to_string())?;
    rows.collect::<std::result::Result<Vec<_>, _>>().map_err(|e| e.to_string())
}

fn queued_jobs(c: &Connection) -> Result<Vec<Job>> {
    // Compare parsed timestamps, not text: execution_time may carry an
    // offset (+09:00) and a past offset must be due like a Z timestamp.
    let now = epoch_now();
    let mut st = c.prepare("SELECT * FROM jobs WHERE state='Q' ORDER BY seq").map_err(|e| e.to_string())?;
    let rows = st.query_map([], map_job_row).map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for row in rows {
        let j = row.map_err(|e| e.to_string())?;
        let due = match j.execution_time.as_deref() {
            None => true,
            Some(s) => matches!(iso_to(s), Some(ts) if ts <= now),
        };
        if due { out.push(j); }
    }
    Ok(out)
}

fn map_job_row(r: &rusqlite::Row<'_>) -> std::result::Result<Job, rusqlite::Error> {
    let state: String = r.get("state")?;
    let trigger: String = r.get("trigger")?;
    let hold: Option<String> = r.get("hold_types")?;
    Ok(Job {
        job_id: r.get("job_id")?, seq: r.get("seq")?, job_name: r.get("job_name")?,
        owner: r.get("owner")?, owner_uid: r.get::<_, i64>("owner_uid")? as u32, class: r.get("class")?,
        priority: r.get("priority")?, state: JobState::from_code(&state).unwrap_or(JobState::Q),
        execution_time: r.get("execution_time")?, lease_expires_at: r.get("lease_expires_at")?,
        timeout_seconds: r.get("timeout_seconds")?,
        max_runtime_seconds: r.get("max_runtime_seconds")?, suspended_at: r.get("suspended_at")?,
        submitted_at: r.get("submitted_at")?, queued_at: r.get("queued_at")?, updated_at: r.get("updated_at")?,
        started_at: r.get("started_at")?, finished_at: r.get("finished_at")?, worker_pid: r.get("worker_pid")?,
        container_id: r.get("container_id")?, attempt: r.get("attempt")?, resources_cpu: r.get("resources_cpu")?,
        resume_step: r.get("resume_step")?,
        deps: serde_json::from_str(&r.get::<_, String>("deps").unwrap_or_else(|_| "[]".into())).unwrap_or_default(),
        resources_memory: r.get("resources_memory")?, resources_gpu: r.get("resources_gpu")?,
        rerunable: r.get::<_, i64>("rerunable")? != 0, retry_limit: r.get("retry_limit")?,
        hold_types: serde_json::from_str(&hold.unwrap_or_else(|| "[]".into())).unwrap_or_default(),
        exit_status: r.get("exit_status")?, environment: serde_json::from_str(&r.get::<_, String>("environment")?).unwrap_or_default(),
        steps: serde_json::from_str(&r.get::<_, String>("steps")?).unwrap_or_default(),
        working_dir: r.get("working_dir")?, output_path: r.get("output_path")?,
        error_path: r.get("error_path")?, join_mode: r.get("join_mode")?,
        service: r.get::<_, i64>("service")? != 0, definition_id: r.get("definition_id")?,
        trigger: Trigger::from_str(&trigger).unwrap_or(Trigger::Manual), schedule_run: r.get("schedule_run")?,
        array_id: r.get("array_id")?, array_index: r.get("array_index")?,
    })
}

fn sorted_for_class(jobs: &[Job], cls: &str) -> Vec<Job> {
    let mut v: Vec<Job> = jobs.iter().filter(|j| j.class == cls && j.hold_types.is_empty()).cloned().collect();
    v.sort_by(|a, b| {
        effective_priority(b).cmp(&effective_priority(a))
            .then_with(|| a.queued_at.cmp(&b.queued_at))
            .then_with(|| a.seq.cmp(&b.seq))
    });
    v
}

/// Per-owner fairness gate. The running count excludes the candidate (it is
/// still Q), so `max_running_per_owner=N` lets N jobs run and blocks the rest.
pub fn owner_quota_block(c: &Connection, j: &Job, sched: &Scheduler) -> Result<Option<String>> {
    if sched.max_running_per_owner > 0 {
        let n: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM jobs WHERE owner=? AND state IN ('R','S')",
                params![j.owner],
                |r| r.get(0),
            )
            .map_err(|e| e.to_string())?;
        if n >= sched.max_running_per_owner {
            return Ok(Some(format!(
                "owner {} at max_running_per_owner {}/{}",
                j.owner, n, sched.max_running_per_owner
            )));
        }
    }
    Ok(None)
}

/// Per-array concurrency gate. `maxConcurrent` is carried in each task's
/// environment by the submitter; count the array's running/suspended tasks and
/// hold the candidate back while the array is at its cap.
pub fn array_quota_block(c: &Connection, j: &Job) -> Result<Option<String>> {
    let array_id = match j.array_id.as_deref().filter(|s| !s.is_empty()) {
        Some(id) => id,
        None => return Ok(None),
    };
    let limit = match j
        .environment
        .get("JOBQUE_ARRAY_MAX_CONCURRENT")
        .and_then(|v| v.parse::<i64>().ok())
        .filter(|n| *n > 0)
    {
        Some(n) => n,
        None => return Ok(None),
    };
    let n: i64 = c
        .query_row(
            "SELECT COUNT(*) FROM jobs WHERE array_id=? AND state IN ('R','S')",
            params![array_id],
            |r| r.get(0),
        )
        .map_err(|e| e.to_string())?;
    if n >= limit {
        return Ok(Some(format!(
            "array {} at maxConcurrent {}/{}",
            array_id, n, limit
        )));
    }
    Ok(None)
}

/// Check every dependency edge. Returns `Some(reason)` when the job must wait.
/// `dependsOn` is satisfied by the newest job of that definition reaching
/// archive with exit_status 0; `after` names an explicit job id.
pub fn dependency_block(c: &Connection, j: &Job) -> Result<Option<String>> {
    for dep in &j.deps {
        match dep {
            Dep::Def(def_id) => {
                let row: Option<(String, Option<i64>, String)> = c
                    .query_row(
                        "SELECT job_id,exit_status,state FROM jobs WHERE definition_id=? AND job_id<>? ORDER BY seq DESC LIMIT 1",
                        params![def_id, j.job_id],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .optional()
                    .map_err(|e| e.to_string())?;
                match row {
                    None => return Ok(Some(format!("waiting for definition {}: no prior job", def_id))),
                    Some((id, status, state)) => {
                        if state != "A" || status != Some(0) {
                            return Ok(Some(format!(
                                "waiting for definition {}: newest job {} is {}{}",
                                def_id,
                                id,
                                state,
                                status.map(|s| format!(" exit={}", s)).unwrap_or_default()
                            )));
                        }
                    }
                }
            }
            Dep::Job(job_id) => {
                let row: Option<(String, Option<i64>)> = c
                    .query_row(
                        "SELECT state,exit_status FROM jobs WHERE job_id=?",
                        params![job_id],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()
                    .map_err(|e| e.to_string())?;
                match row {
                    None => return Ok(Some(format!("waiting for job {}: not found", job_id))),
                    Some((state, status)) => {
                        if state != "A" || status != Some(0) {
                            return Ok(Some(format!(
                                "waiting for job {}: state {}{}",
                                job_id,
                                state,
                                status.map(|s| format!(" exit={}", s)).unwrap_or_default()
                            )));
                        }
                    }
                }
            }
        }
    }
    Ok(None)
}

fn fits(j: &Job, used: &ResourcesUsed, _total: &ResourcesUsed) -> bool {
    let mem = j.resources_memory.as_deref().and_then(parse_memory).unwrap_or(0);
    // Single-node fills mode: bound CPU/GPU by conservative node capacity.
    // Memory is tracked but not a hard cap in the default configuration.
    used.cpu + j.resources_cpu <= 64 && used.gpu + j.resources_gpu <= 16
        && (mem == 0 || used.mem_bytes + mem <= (1i64 << 40))
}

/// Select and dispatch one job inside BEGIN IMMEDIATE.
pub fn dequeue_one(db: &Db, sched: &mut Scheduler) -> Result<Option<Job>> {
    db.tx(|c| {
        let qs = queues(c)?;
        if qs.is_empty() { return Ok(None); }
        let jobs = queued_jobs(c)?;
        let used = running_resources(c)?;
        let total = ResourcesUsed { cpu: used.cpu, mem_bytes: used.mem_bytes, gpu: used.gpu };

        if sched.cursor >= qs.len() { sched.cursor = 0; }
        let mut guard = 0usize;
        loop {
            guard += 1;
            if guard > 1000 { break; }
            if sched.credit <= 0 {
                let mut found = None;
                for k in 0..qs.len() {
                    let i = (sched.cursor + k) % qs.len();
                    let cand = sorted_for_class(&jobs, &qs[i].class);
                    if !cand.is_empty() { found = Some(i); break; }
                }
                match found {
                    Some(i) => { sched.cursor = i; sched.credit = qs[i].weight.max(1); sched.credit_cls = qs[i].class.clone(); }
                    None => break,
                }
            }
            let qi = sched.cursor;
            let q = &qs[qi];
            let running: i64 = c.query_row("SELECT COUNT(*) FROM jobs WHERE class=? AND state IN ('R','S')", params![q.class], |r| r.get(0)).map_err(|e| e.to_string())?;
            if running >= q.max_concurrent {
                sched.credit = 0; sched.cursor = (sched.cursor + 1) % qs.len(); continue;
            }
            let cand = sorted_for_class(&jobs, &q.class);
            let mut picked = None;
            for j in cand {
                if dependency_block(c, &j)?.is_some() { continue; }
                if owner_quota_block(c, &j, sched)?.is_some() { continue; }
                if array_quota_block(c, &j)?.is_some() { continue; }
                if fits(&j, &used, &total) { picked = Some(j); break; }
            }
            let Some(job) = picked else {
                sched.credit = 0; sched.cursor = (sched.cursor + 1) % qs.len(); continue;
            };
            sched.credit -= 1;
            let now = iso_now();
            let lease = iso_from(epoch_now() + crate::model::LEASE_SECONDS);
            c.execute("UPDATE jobs SET state='R',started_at=?,lease_expires_at=?,worker_pid=?,updated_at=? WHERE job_id=?",
                params![now, lease, std::process::id() as i64, now, job.job_id]).map_err(|e| e.to_string())?;
            Db::audit_tx(c, "scheduler", "dispatch", "jobs", &job.job_id, &serde_json::json!({"class": job.class}).to_string())?;
            return Ok(Some(job));
        }
        Ok(None)
    })
}

pub fn explain(db: &Db, job_id: &str) -> Result<Explain> {
    explain_with(db, job_id, None)
}

/// Explain why a job was not dispatched. When `sched` is None the WRR state
/// is read from `meta` (written by jobqd when `--persist-cursor` is on),
/// falling back to cursor 0 as C's process-global default does.
pub fn explain_with(db: &Db, job_id: &str, sched: Option<&Scheduler>) -> Result<Explain> {
    let j = db.get_job(job_id)?.ok_or_else(|| format!("no such job: {}", job_id))?;
    let q = db.list_queues()?.into_iter().find(|q| q.class == j.class)
        .ok_or_else(|| format!("no such class: {}", j.class))?;
    let wait = iso_to(&j.queued_at).map(|t| (epoch_now() - t).max(0)).unwrap_or(0);
    let ag = aging(wait);
    let running: i64 = {
        let conn = db.reader();
        conn.query_row("SELECT COUNT(*) FROM jobs WHERE class=? AND state IN ('R','S')", params![j.class], |r| r.get(0)).unwrap_or(0)
    };
    let mut reasons: Vec<String> = Vec::new();
    if j.state != JobState::Q { reasons.push(format!("state is {} (not Q)", j.state)); }
    if !j.hold_types.is_empty() { reasons.push(format!("held: {}", j.hold_types.join(","))); }
    if running >= q.max_concurrent { reasons.push(format!("class at max_concurrent {}/{}", running, q.max_concurrent)); }
    if let Some(t) = &j.execution_time {
        if iso_to(t).map(|x| x > epoch_now()).unwrap_or(false) { reasons.push("execution_time not reached".into()); }
    }
    let used = {
        let conn = db.reader();
        running_resources(&conn).unwrap_or_default()
    };
    if !fits(&j, &used, &used) { reasons.push("insufficient resources".into()); }
    {
        let conn = db.reader();
        if let Some(r) = dependency_block(&conn, &j).unwrap_or(None) {
            reasons.push(r);
        }
        if let Some(r) = array_quota_block(&conn, &j).unwrap_or(None) {
            reasons.push(r);
        }
    }

    // A queued peer in the same class with a higher effective priority wins.
    {
        let conn = db.reader();
        let jobs = queued_jobs(&conn).unwrap_or_default();
        let cand = sorted_for_class(&jobs, &j.class);
        if let Some(best) = cand.first().filter(|x| x.job_id != j.job_id) {
            reasons.push(format!("higher effective priority job {} in class {}", best.job_id, j.class));
        }
    }

    // WRR cursor points at another class. Read persisted state before taking
    // the reader lock (meta_get locks the same connection).
    let (cursor, credit, credit_cls) = match sched {
        Some(s) => (s.cursor, s.credit, s.credit_cls.clone()),
        None => {
            let c = db.meta_get("wrr_cursor").and_then(|v| v.parse::<usize>().ok()).unwrap_or(0);
            let cr = db.meta_get("wrr_credit").and_then(|v| v.parse::<i64>().ok()).unwrap_or(0);
            let cc = db.meta_get("wrr_credit_cls").unwrap_or_default();
            (c, cr, cc)
        }
    };
    {
        let conn = db.reader();
        let qs = queues(&conn).unwrap_or_default();
        if !qs.is_empty() {
            let classes: Vec<String> = qs.iter().map(|x| x.class.clone()).collect();
            let cursor_cls = if credit > 0 && !credit_cls.is_empty() {
                credit_cls
            } else {
                classes.get(cursor).cloned().unwrap_or_else(|| classes[0].clone())
            };
            if !cursor_cls.is_empty() && cursor_cls != j.class {
                reasons.push(format!("WRR cursor points to class {}", cursor_cls));
            }
        }
    }

    let next_run = db.get_schedule(&j.definition_id.clone().unwrap_or_default()).ok().flatten().map(|s| s.next_run_at);
    Ok(Explain {
        job_id: j.job_id, class: j.class, state: j.state.code().into(), priority: j.priority,
        queued_at: j.queued_at, wait_seconds: wait, aging: ag, effective: j.priority + ag,
        weight: q.weight, max_concurrent: q.max_concurrent, running, reasons,
        schedule_run: j.schedule_run, next_run_at: next_run,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::submit::{self, SubmitOpts};

    fn temp_db() -> (Db, String) {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let p = format!(
            "/tmp/jobque_sched_test_{}_{}.db",
            std::process::id(),
            nanos
        );
        let db = Db::open(&p, 5000).expect("open test db");
        db.init_schema().expect("init schema");
        (db, p)
    }

    #[test]
    fn array_max_concurrent_limits_dispatch() {
        let (db, p) = temp_db();
        let text = r#"
apiVersion: jobque/v1
kind: Job
metadata: { name: array-cap }
spec:
  class: batch
  steps:
    - name: main
      image: alpine
      command: ["/bin/true"]
  array:
    count: 2
    start: 1
    step: 1
    maxConcurrent: 1
    onFailure: continue
"#;
        let spec = crate::yaml::parse_definition(text, None, None).expect("valid spec");
        let opts = SubmitOpts {
            definition_id: None,
            trigger: Trigger::Manual,
            schedule_run: None,
            actor: "tester",
            sched_overlap_hold: false,
        };
        let ids = submit::submit_spec(&db, &spec, &opts).expect("submit array");
        assert_eq!(ids.len(), 2);

        let mut sched = Scheduler::default();
        let first = dequeue_one(&db, &mut sched)
            .expect("first dequeue")
            .expect("first task");
        assert!(
            dequeue_one(&db, &mut sched).expect("second dequeue").is_none(),
            "maxConcurrent: 1 must hold the second task back"
        );

        // Archive the first task; the second may now dispatch.
        db.set_fields(&first.job_id, &[("state", "A".into())])
            .expect("archive first");
        let second = dequeue_one(&db, &mut sched)
            .expect("third dequeue")
            .expect("second task");
        assert_ne!(first.job_id, second.job_id);

        drop(db);
        let _ = std::fs::remove_file(&p);
        let _ = std::fs::remove_file(format!("{}-wal", p));
        let _ = std::fs::remove_file(format!("{}-shm", p));
    }
}

