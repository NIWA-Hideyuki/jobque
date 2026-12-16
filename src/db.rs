//! SQLite store: schema, transactions, and all typed accessors.
//! The DB is the local bus between jobqtop, jobqd and the control CLI.

use std::collections::BTreeMap;
use std::sync::Mutex;

use rusqlite::{params, Connection, OptionalExtension, Row};

use crate::model::*;
use crate::util::{iso_now, home_expand};

pub type Result<T> = std::result::Result<T, String>;

const SCHEMA: &[&str] = &[
"CREATE TABLE IF NOT EXISTS jobs ( job_id TEXT PRIMARY KEY, seq INTEGER NOT NULL UNIQUE, job_name TEXT NOT NULL, owner TEXT NOT NULL, owner_uid INTEGER NOT NULL, class TEXT NOT NULL, priority INTEGER NOT NULL DEFAULT 0, state TEXT NOT NULL, execution_time TEXT, lease_expires_at TEXT, timeout_seconds INTEGER, max_runtime_seconds INTEGER, suspended_at TEXT, submitted_at TEXT NOT NULL, queued_at TEXT NOT NULL, updated_at TEXT NOT NULL, started_at TEXT, finished_at TEXT, worker_pid INTEGER, container_id TEXT, attempt INTEGER NOT NULL DEFAULT 1, resume_step INTEGER NOT NULL DEFAULT 0, deps TEXT NOT NULL DEFAULT '[]', resources_cpu INTEGER NOT NULL DEFAULT 0, resources_memory TEXT, resources_gpu INTEGER NOT NULL DEFAULT 0, rerunable INTEGER NOT NULL DEFAULT 1, retry_limit INTEGER NOT NULL DEFAULT 0, hold_types TEXT, exit_status INTEGER, environment TEXT NOT NULL DEFAULT '{}', steps TEXT NOT NULL, working_dir TEXT NOT NULL DEFAULT '/work', output_path TEXT, error_path TEXT, join_mode TEXT, service INTEGER NOT NULL DEFAULT 0, definition_id TEXT, trigger TEXT NOT NULL CHECK(trigger IN ('manual','schedule')), schedule_run INTEGER, array_id TEXT, array_index INTEGER, dependency_timeout_seconds INTEGER, on_dependency_failure TEXT NOT NULL DEFAULT 'wait', array_count INTEGER, array_barrier INTEGER NOT NULL DEFAULT 0)",
"CREATE INDEX IF NOT EXISTS idx_jobs_state_class ON jobs(state,class)",
"CREATE INDEX IF NOT EXISTS idx_jobs_def_state ON jobs(definition_id,state)",
"CREATE TABLE IF NOT EXISTS queues ( class TEXT PRIMARY KEY, max_concurrent INTEGER NOT NULL, weight INTEGER NOT NULL DEFAULT 1, description TEXT )",
"CREATE TABLE IF NOT EXISTS audit_log ( id INTEGER PRIMARY KEY AUTOINCREMENT, at TEXT NOT NULL, actor TEXT NOT NULL, action TEXT NOT NULL, target_type TEXT NOT NULL, target_id TEXT NOT NULL, detail TEXT )",
"CREATE TABLE IF NOT EXISTS job_definitions ( def_id TEXT PRIMARY KEY, path TEXT NOT NULL, source_hash TEXT NOT NULL, source TEXT NOT NULL, valid INTEGER NOT NULL, validation_error TEXT, created_at TEXT NOT NULL, updated_at TEXT NOT NULL, last_submitted_at TEXT )",
"CREATE TABLE IF NOT EXISTS schedules ( def_id TEXT PRIMARY KEY REFERENCES job_definitions(def_id) ON DELETE CASCADE, enabled INTEGER NOT NULL DEFAULT 1, status TEXT NOT NULL DEFAULT 'active', timezone TEXT NOT NULL, freq TEXT NOT NULL, interval INTEGER NOT NULL DEFAULT 1, time_of_day TEXT NOT NULL, byweekday TEXT, bymonthday TEXT, start_on TEXT, end_on TEXT, max_runs INTEGER, overlap TEXT NOT NULL DEFAULT 'skip', catch_up INTEGER NOT NULL DEFAULT 0, run_count INTEGER NOT NULL DEFAULT 0, fired_count INTEGER NOT NULL DEFAULT 0, next_run_at TEXT NOT NULL, last_run_at TEXT, updated_at TEXT NOT NULL )",
"CREATE INDEX IF NOT EXISTS idx_sched_due ON schedules(enabled,status,next_run_at)",
"CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)",
"CREATE TABLE IF NOT EXISTS scheduler_state (key TEXT PRIMARY KEY, value TEXT NOT NULL)",
"CREATE TABLE IF NOT EXISTS definition_revisions ( def_id TEXT NOT NULL, source_hash TEXT NOT NULL, source TEXT NOT NULL, valid INTEGER NOT NULL, validation_error TEXT, at TEXT NOT NULL, UNIQUE(def_id, source_hash) )",
"CREATE INDEX IF NOT EXISTS idx_rev_def ON definition_revisions(def_id, at)",
"CREATE TABLE IF NOT EXISTS allowed_images ( image TEXT PRIMARY KEY, added_by TEXT NOT NULL, added_at TEXT NOT NULL )",
"CREATE VIEW IF NOT EXISTS v_job_timeline AS SELECT a.at, a.actor, a.action, a.target_type, a.target_id, a.detail, j.job_id, j.class, j.state FROM audit_log a JOIN jobs j ON a.target_type='jobs' AND a.target_id=j.job_id",
"CREATE VIEW IF NOT EXISTS v_class_utilization AS SELECT q.class, q.max_concurrent, q.weight, (SELECT COUNT(*) FROM jobs j WHERE j.class=q.class AND j.state IN ('R','S')) AS running, (SELECT COUNT(*) FROM jobs j WHERE j.class=q.class AND j.state IN ('Q','W')) AS queued FROM queues q",
"CREATE VIEW IF NOT EXISTS v_wait_time AS SELECT job_id, class, queued_at, priority, state, CAST((julianday('now')-julianday(queued_at))*86400 AS INTEGER) AS wait_seconds, priority + MIN(5, MAX(0, CAST((julianday('now')-julianday(queued_at))*86400/60 AS INTEGER))) AS effective_priority FROM jobs WHERE state IN ('Q','W','T')",
];

const DEFAULT_CLASSES: &[(&str, i64, i64, &str)] = &[
    ("batch", 4, 1, "default class"),
    ("urgent", 2, 3, "urgent jobs"),
    ("low", 2, 1, "low priority jobs"),
    ("gpu", 1, 1, "GPU jobs"),
];

/// Keep the newest N source revisions per definition; older unique revisions
/// are pruned so repeated edits cannot grow `definition_revisions` forever.
const MAX_DEFINITION_REVISIONS: i64 = 20;

/// Field names permitted in `set_fields` (prevents SQL injection).
const JOB_FIELDS: &[&str] = &[
    "state", "execution_time", "lease_expires_at", "timeout_seconds", "max_runtime_seconds", "suspended_at",
    "submitted_at", "queued_at", "updated_at", "started_at", "finished_at", "worker_pid",
    "container_id", "attempt", "resume_step", "deps", "resources_cpu", "resources_memory", "resources_gpu",
    "rerunable", "retry_limit", "hold_types", "exit_status", "environment", "steps",
    "working_dir", "output_path", "error_path", "join_mode", "service", "definition_id", "trigger", "schedule_run", "array_id", "array_index",
    "dependency_timeout_seconds", "on_dependency_failure", "array_count", "array_barrier",
    "priority", "owner_uid", "owner", "class", "job_name",
];

pub struct Db {
    pub path: String,
    conn: Mutex<Connection>,
}

impl Db {
    pub fn open(path: &str, busy_timeout_ms: i64) -> Result<Db> {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};

        let p = home_expand(path);
        let pp = std::path::Path::new(&p);
        let parent = pp.parent().filter(|x| !x.as_os_str().is_empty())
            .unwrap_or_else(|| std::path::Path::new("."));
        // New directories are private (0700); umask can only narrow them.
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder.create(parent).map_err(|e| format!("mkdir {}: {}", parent.display(), e))?;

        // Refuse a symlink or a special file at the DB path.  The actual
        // creation uses O_NOFOLLOW so the check cannot be raced, and the
        // permission fix applies to that fd, never to a path (no chmod on
        // an existing symlink).
        match std::fs::symlink_metadata(pp) {
            Ok(m) if m.file_type().is_symlink() => return Err(format!("refusing symlink DB path: {}", p)),
            Ok(m) if !m.is_file() => return Err(format!("not a regular file: {}", p)),
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("stat {}: {}", p, e)),
        }
        let mut opts = std::fs::OpenOptions::new();
        opts.read(true).write(true).create(true).mode(0o600)
            .custom_flags(libc::O_NOFOLLOW);
        let f = opts.open(pp).map_err(|e| format!("create {}: {}", p, e))?;
        if !f.metadata().map_err(|e| e.to_string())?.is_file() {
            return Err(format!("not a regular file: {}", p));
        }
        if unsafe { libc::fchmod(f.as_raw_fd(), 0o600) } != 0 {
            return Err(format!("fchmod {}: {}", p, std::io::Error::last_os_error()));
        }
        drop(f);

        let conn = Connection::open(&p).map_err(|e| format!("open {}: {}", p, e))?;
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON; PRAGMA synchronous=NORMAL;")
            .map_err(|e| format!("pragma: {}", e))?;
        conn.busy_timeout(std::time::Duration::from_millis(busy_timeout_ms.max(0) as u64))
            .map_err(|e| format!("busy_timeout: {}", e))?;
        Ok(Db { path: p, conn: Mutex::new(conn) })
    }

    pub fn init_schema(&self) -> Result<()> {
        {
            let c = self.conn.lock().unwrap();
            for s in SCHEMA { c.execute_batch(s).map_err(|e| format!("schema: {}", e))?; }
            // Idempotent forward migration: the C version stored these values
            // inside steps/environment; the Rust port gives them real columns.
            let mut st = c.prepare("PRAGMA table_info(jobs)").map_err(|e| e.to_string())?;
            let rows = st.query_map([], |r| r.get::<_, String>(1)).map_err(|e| e.to_string())?;
            let cols: std::collections::HashSet<String> = rows.flatten().collect();
            drop(st);
            for (col, ddl) in [("output_path", "TEXT"), ("error_path", "TEXT"),
                               ("join_mode", "TEXT"), ("service", "INTEGER NOT NULL DEFAULT 0"),
                               ("resume_step", "INTEGER NOT NULL DEFAULT 0"),
                               ("deps", "TEXT NOT NULL DEFAULT '[]'"),
                               ("max_runtime_seconds", "INTEGER"),
                               ("dependency_timeout_seconds", "INTEGER"),
                               ("on_dependency_failure", "TEXT NOT NULL DEFAULT 'wait'"),
                               ("array_count", "INTEGER"),
                               ("array_barrier", "INTEGER NOT NULL DEFAULT 0")] {
                if !cols.contains(col) {
                    c.execute_batch(&format!("ALTER TABLE jobs ADD COLUMN {} {}", col, ddl))
                        .map_err(|e| format!("migrate {}: {}", col, e))?;
                }
            }
        }
        self.init_classes()
    }

    pub fn init_classes(&self) -> Result<()> {
        self.tx(|c| {
            for (name, max, w, desc) in DEFAULT_CLASSES {
                c.execute("INSERT OR IGNORE INTO queues(class,max_concurrent,weight,description) VALUES(?,?,?,?)",
                    params![name, max, w, desc]).map_err(|e| e.to_string())?;
            }
            Ok(())
        })
    }

    pub fn exec(&self, sql: &str) -> Result<()> {
        let c = self.conn.lock().unwrap();
        c.execute_batch(sql).map_err(|e| e.to_string())
    }

    /// Run a closure inside a single write transaction (BEGIN IMMEDIATE ... COMMIT).
    pub fn tx<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let c = self.conn.lock().unwrap();
        c.execute_batch("BEGIN IMMEDIATE").map_err(|e| format!("begin: {}", e))?;
        match f(&c) {
            Ok(v) => {
                c.execute_batch("COMMIT").map_err(|e| format!("commit: {}", e))?;
                Ok(v)
            }
            Err(e) => {
                let _ = c.execute_batch("ROLLBACK");
                Err(e)
            }
        }
    }

    /// Lock the connection for read-only queries (no transaction).
    pub fn reader(&self) -> std::sync::MutexGuard<'_, Connection> { self.conn.lock().unwrap() }

    pub fn class_exists(&self, cls: &str) -> bool {
        if cls.is_empty() { return false; }
        let c = self.conn.lock().unwrap();
        c.query_row("SELECT 1 FROM queues WHERE class=?", params![cls], |_| Ok(()))
            .optional().ok().flatten().is_some()
    }

    pub fn list_queues(&self) -> Result<Vec<Queue>> {
        let c = self.conn.lock().unwrap();
        let mut st = c.prepare("SELECT class,max_concurrent,weight,description FROM queues ORDER BY rowid").map_err(|e| e.to_string())?;
        let rows = st.query_map([], |r| Ok(Queue {
            class: r.get(0)?, max_concurrent: r.get(1)?, weight: r.get(2)?, description: r.get(3)?,
        })).map_err(|e| e.to_string())?;
        rows.collect::<std::result::Result<Vec<_>, _>>().map_err(|e| e.to_string())
    }

    pub fn set_queue(&self, q: &Queue) -> Result<()> {
        self.tx(|c| {
            c.execute("INSERT INTO queues(class,max_concurrent,weight,description) VALUES(?,?,?,?) ON CONFLICT(class) DO UPDATE SET max_concurrent=excluded.max_concurrent, weight=excluded.weight, description=excluded.description",
                params![q.class, q.max_concurrent, q.weight, q.description]).map_err(|e| e.to_string())?;
            Ok(())
        })
    }

    pub fn delete_queue(&self, cls: &str) -> Result<()> {
        self.tx(|c| {
            c.execute("DELETE FROM queues WHERE class=?", params![cls]).map_err(|e| e.to_string())?;
            Ok(())
        })
    }

    // ---- jobs ----

    fn map_job(r: &Row<'_>) -> std::result::Result<Job, rusqlite::Error> {
        let state: String = r.get("state")?;
        let trigger: String = r.get("trigger")?;
        let hold: Option<String> = r.get("hold_types")?;
        let env: String = r.get("environment")?;
        let steps: String = r.get("steps")?;
        Ok(Job {
            job_id: r.get("job_id")?, seq: r.get("seq")?, job_name: r.get("job_name")?,
            owner: r.get("owner")?, owner_uid: r.get::<_, i64>("owner_uid")? as u32,
            class: r.get("class")?, priority: r.get("priority")?,
            state: JobState::from_code(&state).unwrap_or(JobState::Q),
            execution_time: r.get("execution_time")?, lease_expires_at: r.get("lease_expires_at")?,
            timeout_seconds: r.get("timeout_seconds")?,
            max_runtime_seconds: r.get("max_runtime_seconds")?,
            dependency_timeout_seconds: r.get("dependency_timeout_seconds")?,
            on_dependency_failure: r
                .get::<_, Option<String>>("on_dependency_failure")?
                .unwrap_or_else(|| "wait".into()),
            suspended_at: r.get("suspended_at")?,
            submitted_at: r.get("submitted_at")?, queued_at: r.get("queued_at")?,
            updated_at: r.get("updated_at")?, started_at: r.get("started_at")?,
            finished_at: r.get("finished_at")?, worker_pid: r.get("worker_pid")?,
            container_id: r.get("container_id")?, attempt: r.get("attempt")?,
            resume_step: r.get("resume_step")?,
            deps: serde_json::from_str(&r.get::<_, String>("deps").unwrap_or_else(|_| "[]".into())).unwrap_or_default(),
            resources_cpu: r.get("resources_cpu")?, resources_memory: r.get("resources_memory")?,
            resources_gpu: r.get("resources_gpu")?, rerunable: r.get::<_, i64>("rerunable")? != 0,
            retry_limit: r.get("retry_limit")?,
            hold_types: serde_json::from_str(&hold.unwrap_or_else(|| "[]".into())).unwrap_or_default(),
            exit_status: r.get("exit_status")?,
            environment: serde_json::from_str(&env).unwrap_or_default(),
            steps: serde_json::from_str(&steps).unwrap_or_default(),
            working_dir: r.get("working_dir")?, output_path: r.get("output_path")?,
            error_path: r.get("error_path")?, join_mode: r.get("join_mode")?,
            service: r.get::<_, i64>("service")? != 0, definition_id: r.get("definition_id")?,
            trigger: Trigger::from_str(&trigger).unwrap_or(Trigger::Manual),
            schedule_run: r.get("schedule_run")?, array_id: r.get("array_id")?,
            array_index: r.get("array_index")?,
            array_count: r.get("array_count")?,
            array_barrier: r.get::<_, i64>("array_barrier")? != 0,
        })
    }

    const JOB_COLS: &'static str = "job_id,seq,job_name,owner,owner_uid,class,priority,state,execution_time,lease_expires_at,timeout_seconds,max_runtime_seconds,dependency_timeout_seconds,on_dependency_failure,suspended_at,submitted_at,queued_at,updated_at,started_at,finished_at,worker_pid,container_id,attempt,resume_step,deps,resources_cpu,resources_memory,resources_gpu,rerunable,retry_limit,hold_types,exit_status,environment,steps,working_dir,output_path,error_path,join_mode,service,definition_id,trigger,schedule_run,array_id,array_index,array_count,array_barrier";

    pub fn get_job(&self, id: &str) -> Result<Option<Job>> {
        let c = self.conn.lock().unwrap();
        let sql = format!("SELECT {} FROM jobs WHERE job_id=?", Self::JOB_COLS);
        c.query_row(&sql, params![id], Self::map_job).optional().map_err(|e| e.to_string())
    }

    pub fn list_jobs(&self, states: Option<&[JobState]>, class: Option<&str>) -> Result<Vec<Job>> {
        let c = self.conn.lock().unwrap();
        let mut sql = format!("SELECT {} FROM jobs WHERE 1=1", Self::JOB_COLS);
        let mut vals: Vec<String> = Vec::new();
        if let Some(states) = states {
            if !states.is_empty() {
                sql.push_str(" AND state IN (");
                sql.push_str(&vec!["?"; states.len()].join(","));
                sql.push(')');
                for s in states { vals.push(s.code().to_string()); }
            }
        }
        if let Some(cls) = class { sql.push_str(" AND class=?"); vals.push(cls.to_string()); }
        sql.push_str(" ORDER BY seq ASC");
        let mut st = c.prepare(&sql).map_err(|e| e.to_string())?;
        let refs: Vec<&dyn rusqlite::ToSql> = vals.iter().map(|s| s as &dyn rusqlite::ToSql).collect();
        let rows = st.query_map(refs.as_slice(), Self::map_job).map_err(|e| e.to_string())?;
        rows.collect::<std::result::Result<Vec<_>, _>>().map_err(|e| e.to_string())
    }

    pub fn next_seq(c: &Connection) -> Result<i64> {
        c.query_row("SELECT COALESCE(MAX(seq),0)+1 FROM jobs", [], |r| r.get::<_, i64>(0)).map_err(|e| e.to_string())
    }

    pub fn insert_job(&self, j: &Job) -> Result<()> {
        self.tx(|c| Self::insert_job_tx(c, j))
    }

    pub fn insert_job_tx(c: &Connection, j: &Job) -> Result<()> {
        c.execute("INSERT INTO jobs (job_id,seq,job_name,owner,owner_uid,class,priority,state,execution_time,lease_expires_at,timeout_seconds,max_runtime_seconds,suspended_at,submitted_at,queued_at,updated_at,started_at,finished_at,worker_pid,container_id,attempt,resume_step,deps,resources_cpu,resources_memory,resources_gpu,rerunable,retry_limit,hold_types,exit_status,environment,steps,working_dir,output_path,error_path,join_mode,service,definition_id,trigger,schedule_run,array_id,array_index,dependency_timeout_seconds,on_dependency_failure,array_count,array_barrier) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25,?26,?27,?28,?29,?30,?31,?32,?33,?34,?35,?36,?37,?38,?39,?40,?41,?42,?43,?44,?45,?46)",
            params![
                j.job_id, j.seq, j.job_name, j.owner, j.owner_uid as i64, j.class, j.priority,
                j.state.code(), j.execution_time, j.lease_expires_at, j.timeout_seconds, j.max_runtime_seconds, j.suspended_at,
                j.submitted_at, j.queued_at, j.updated_at, j.started_at, j.finished_at, j.worker_pid,
                j.container_id, j.attempt, j.resume_step,
                serde_json::to_string(&j.deps).unwrap_or_else(|_| "[]".into()),
                j.resources_cpu, j.resources_memory, j.resources_gpu,
                j.rerunable as i64, j.retry_limit,
                serde_json::to_string(&j.hold_types).unwrap_or_else(|_| "[]".into()),
                j.exit_status, serde_json::to_string(&j.environment).unwrap_or_else(|_| "{}".into()),
                serde_json::to_string(&j.steps).unwrap_or_else(|_| "[]".into()),
                j.working_dir, j.output_path, j.error_path, j.join_mode, j.service as i64, j.definition_id, j.trigger.as_str(), j.schedule_run, j.array_id, j.array_index,
                j.dependency_timeout_seconds, j.on_dependency_failure, j.array_count, j.array_barrier as i64,
            ]).map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn delete_job(&self, id: &str) -> Result<()> {
        self.tx(|c| { c.execute("DELETE FROM jobs WHERE job_id=?", params![id]).map_err(|e| e.to_string())?; Ok(()) })
    }

    /// Whitelisted dynamic field updates; always bumps updated_at.
    pub fn set_fields(&self, id: &str, fields: &[(&str, String)]) -> Result<()> {
        for (f, _) in fields {
            if !JOB_FIELDS.contains(f) { return Err(format!("unknown job field: {}", f)); }
        }
        self.tx(|c| Self::set_fields_tx(c, id, fields))
    }

    pub fn set_fields_tx(c: &Connection, id: &str, fields: &[(&str, String)]) -> Result<()> {
        if fields.is_empty() { return Ok(()); }
        let mut sets: Vec<String> = fields.iter().map(|(f, _)| format!("{}=?", f)).collect();
        sets.push("updated_at=?".into());
        let sql = format!("UPDATE jobs SET {} WHERE job_id=?", sets.join(","));
        let mut vals: Vec<&dyn rusqlite::ToSql> = Vec::new();
        for (_, v) in fields { vals.push(v); }
        let now = iso_now();
        vals.push(&now);
        let id_owned = id.to_string();
        vals.push(&id_owned);
        c.execute(&sql, vals.as_slice()).map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn set_job_state(&self, id: &str, state: JobState) -> Result<()> {
        self.set_fields(id, &[("state", state.code().to_string())])
    }

    /// Array fail-fast: hold all still-active siblings of an array with a USER hold.
    pub fn hold_array_siblings(&self, array_id: &str, at: &str) -> Result<i64> {
        self.tx(|c| {
            let n = c.execute(
                "UPDATE jobs SET state='H',hold_types='[\"USER\"]',updated_at=? \
                 WHERE array_id=? AND state IN ('Q','W','T')",
                params![at, array_id]).map_err(|e| e.to_string())?;
            Ok(n as i64)
        })
    }

    // ---- audit ----

    pub fn audit(&self, actor: &str, action: &str, target_type: &str, target_id: &str, detail: &str) -> Result<()> {
        self.tx(|c| {
            c.execute("INSERT INTO audit_log(at,actor,action,target_type,target_id,detail) VALUES(?,?,?,?,?,?)",
                params![iso_now(), actor, action, target_type, target_id, detail]).map_err(|e| e.to_string())?;
            Ok(())
        })
    }

    // ---- user-added image allowlist (jobqtop image add/remove) ----

    /// Allowlist entries added by the user at runtime. Always normalized
    /// (`alpine` is stored as `alpine:latest`).
    pub fn list_allowed_images(&self) -> Result<Vec<String>> {
        let c = self.conn.lock().unwrap();
        let mut st = c
            .prepare("SELECT image FROM allowed_images ORDER BY image")
            .map_err(|e| e.to_string())?;
        let rows = st
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(|e| e.to_string())?;
        let mut v = Vec::new();
        for r in rows {
            v.push(r.map_err(|e| e.to_string())?);
        }
        Ok(v)
    }

    /// Add a normalized image reference. Returns true when it was newly
    /// inserted (false if it was already present). Audited on insert.
    pub fn add_allowed_image(&self, image: &str, actor: &str) -> Result<bool> {
        self.tx(|c| {
            let n = c
                .execute(
                    "INSERT OR IGNORE INTO allowed_images(image,added_by,added_at) VALUES(?,?,?)",
                    params![image, actor, iso_now()],
                )
                .map_err(|e| e.to_string())?;
            if n > 0 {
                Self::audit_tx(c, actor, "image_add", "allowed_images", image, "")?;
            }
            Ok(n > 0)
        })
    }

    /// Remove a normalized image reference. Returns true when it was present.
    /// Audited on delete.
    pub fn remove_allowed_image(&self, image: &str, actor: &str) -> Result<bool> {
        self.tx(|c| {
            let n = c
                .execute("DELETE FROM allowed_images WHERE image=?", [image])
                .map_err(|e| e.to_string())?;
            if n > 0 {
                Self::audit_tx(c, actor, "image_remove", "allowed_images", image, "")?;
            }
            Ok(n > 0)
        })
    }

    pub fn audit_tx(c: &Connection, actor: &str, action: &str, tt: &str, tid: &str, detail: &str) -> Result<()> {
        c.execute("INSERT INTO audit_log(at,actor,action,target_type,target_id,detail) VALUES(?,?,?,?,?,?)",
            params![iso_now(), actor, action, tt, tid, detail]).map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn audit_rows(&self, target_type: Option<&str>, target_id: Option<&str>, def_id: Option<&str>) -> Result<Vec<AuditRow>> {
        let c = self.conn.lock().unwrap();
        let mut sql = "SELECT id,at,actor,action,target_type,target_id,detail FROM audit_log WHERE 1=1".to_string();
        let mut vals: Vec<String> = Vec::new();
        if let Some(v) = target_type { sql.push_str(" AND target_type=?"); vals.push(v.into()); }
        if let Some(v) = target_id { sql.push_str(" AND target_id=?"); vals.push(v.into()); }
        if let Some(d) = def_id {
            // Escape LIKE metacharacters so a definition id cannot widen the
            // filter into an unrelated audit trail.
            let escaped = d.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_");
            sql.push_str(r" AND (target_id=? OR target_id IN (SELECT job_id FROM jobs WHERE definition_id=?) OR target_id IN (SELECT def_id FROM schedules WHERE def_id=?) OR detail LIKE ? ESCAPE '\')");
            vals.push(d.into()); vals.push(d.into()); vals.push(d.into());
            vals.push(format!("%{}%", escaped));
        }
        sql.push_str(" ORDER BY at ASC, id ASC LIMIT 1000");
        let mut st = c.prepare(&sql).map_err(|e| e.to_string())?;
        let refs: Vec<&dyn rusqlite::ToSql> = vals.iter().map(|s| s as &dyn rusqlite::ToSql).collect();
        let rows = st.query_map(refs.as_slice(), |r| Ok(AuditRow {
            id: r.get(0)?, at: r.get(1)?, actor: r.get(2)?, action: r.get(3)?,
            target_type: r.get(4)?, target_id: r.get(5)?, detail: r.get(6)?,
        })).map_err(|e| e.to_string())?;
        rows.collect::<std::result::Result<Vec<_>, _>>().map_err(|e| e.to_string())
    }

    pub fn audit_retention(&self, days: i64) -> Result<()> {
        self.tx(|c| {
            if days > 0 {
                let cut = crate::util::iso_from(crate::util::epoch_now() - days * 86400);
                c.execute("DELETE FROM audit_log WHERE at < ?", params![cut]).map_err(|e| e.to_string())?;
            }
            // Hard cap: keep the newest 1,000,000 rows regardless of age.
            // With fewer rows the OFFSET subquery is NULL and nothing is deleted.
            c.execute("DELETE FROM audit_log WHERE id < (SELECT id FROM audit_log ORDER BY id DESC LIMIT 1 OFFSET 1000000)", [])
                .map_err(|e| e.to_string())?;
            Ok(())
        })
    }

    // ---- meta ----

    pub fn meta_set(&self, key: &str, value: &str) -> Result<()> {
        self.tx(|c| { c.execute("INSERT INTO meta(key,value) VALUES(?,?) ON CONFLICT(key) DO UPDATE SET value=excluded.value", params![key, value]).map_err(|e| e.to_string())?; Ok(()) })
    }
    pub fn meta_get(&self, key: &str) -> Option<String> {
        let c = self.conn.lock().unwrap();
        c.query_row("SELECT value FROM meta WHERE key=?", params![key], |r| r.get::<_, String>(0)).optional().ok().flatten()
    }

    // ---- definitions ----

    pub fn get_definition(&self, def_id: &str) -> Result<Option<JobDefinition>> {
        let c = self.conn.lock().unwrap();
        c.query_row("SELECT def_id,path,source_hash,source,valid,validation_error,created_at,updated_at,last_submitted_at FROM job_definitions WHERE def_id=?",
            params![def_id], |r| Ok(JobDefinition {
                def_id: r.get(0)?, path: r.get(1)?, source_hash: r.get(2)?, source: r.get(3)?,
                valid: r.get::<_, i64>(4)? != 0, validation_error: r.get(5)?, created_at: r.get(6)?,
                updated_at: r.get(7)?, last_submitted_at: r.get(8)?,
            })).optional().map_err(|e| e.to_string())
    }

    pub fn list_definitions(&self) -> Result<Vec<JobDefinition>> {
        let c = self.conn.lock().unwrap();
        let mut st = c.prepare("SELECT def_id,path,source_hash,source,valid,validation_error,created_at,updated_at,last_submitted_at FROM job_definitions ORDER BY def_id").map_err(|e| e.to_string())?;
        let rows = st.query_map([], |r| Ok(JobDefinition {
            def_id: r.get(0)?, path: r.get(1)?, source_hash: r.get(2)?, source: r.get(3)?,
            valid: r.get::<_, i64>(4)? != 0, validation_error: r.get(5)?, created_at: r.get(6)?,
            updated_at: r.get(7)?, last_submitted_at: r.get(8)?,
        })).map_err(|e| e.to_string())?;
        rows.collect::<std::result::Result<Vec<_>, _>>().map_err(|e| e.to_string())
    }

    pub fn upsert_definition(&self, d: &JobDefinition) -> Result<()> {
        self.tx(|c| {
            c.execute("INSERT INTO job_definitions(def_id,path,source_hash,source,valid,validation_error,created_at,updated_at,last_submitted_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9) ON CONFLICT(def_id) DO UPDATE SET path=excluded.path,source_hash=excluded.source_hash,source=excluded.source,valid=excluded.valid,validation_error=excluded.validation_error,updated_at=excluded.updated_at",
                params![d.def_id,d.path,d.source_hash,d.source,d.valid as i64,d.validation_error,d.created_at,d.updated_at,d.last_submitted_at]).map_err(|e| e.to_string())?;
            Ok(())
        })
    }

    pub fn delete_definition(&self, def_id: &str) -> Result<()> {
        self.tx(|c| {
            c.execute("DELETE FROM schedules WHERE def_id=?", params![def_id]).map_err(|e| e.to_string())?;
            c.execute("DELETE FROM job_definitions WHERE def_id=?", params![def_id]).map_err(|e| e.to_string())?;
            Ok(())
        })
    }

    pub fn set_definition_submitted(&self, def_id: &str, at: &str) -> Result<()> {
        self.tx(|c| { c.execute("UPDATE job_definitions SET last_submitted_at=? WHERE def_id=?", params![at, def_id]).map_err(|e| e.to_string())?; Ok(()) })
    }

    pub fn insert_revision(&self, def_id: &str, hash: &str, source: &str, valid: bool, err: Option<&str>) -> Result<()> {
        self.tx(|c| {
            c.execute("INSERT OR IGNORE INTO definition_revisions(def_id,source_hash,source,valid,validation_error,at) VALUES(?,?,?,?,?,?)",
                params![def_id, hash, source, valid as i64, err, iso_now()]).map_err(|e| e.to_string())?;
            c.execute(
                "DELETE FROM definition_revisions WHERE def_id=? AND rowid NOT IN (SELECT rowid FROM definition_revisions WHERE def_id=? ORDER BY at DESC, rowid DESC LIMIT ?)",
                params![def_id, def_id, MAX_DEFINITION_REVISIONS],
            ).map_err(|e| e.to_string())?;
            Ok(())
        })
    }

    // ---- schedules ----

    pub fn get_schedule(&self, def_id: &str) -> Result<Option<Schedule>> {
        let c = self.conn.lock().unwrap();
        c.query_row("SELECT def_id,enabled,status,timezone,freq,interval,time_of_day,byweekday,bymonthday,start_on,end_on,max_runs,overlap,catch_up,run_count,fired_count,next_run_at,last_run_at,updated_at FROM schedules WHERE def_id=?",
            params![def_id], map_schedule).optional().map_err(|e| e.to_string())
    }

    pub fn list_schedules(&self) -> Result<Vec<Schedule>> {
        let c = self.conn.lock().unwrap();
        let mut st = c.prepare("SELECT def_id,enabled,status,timezone,freq,interval,time_of_day,byweekday,bymonthday,start_on,end_on,max_runs,overlap,catch_up,run_count,fired_count,next_run_at,last_run_at,updated_at FROM schedules ORDER BY def_id").map_err(|e| e.to_string())?;
        let rows = st.query_map([], map_schedule).map_err(|e| e.to_string())?;
        rows.collect::<std::result::Result<Vec<_>, _>>().map_err(|e| e.to_string())
    }

    pub fn due_schedules(&self, now: &str) -> Result<Vec<Schedule>> {
        let c = self.conn.lock().unwrap();
        let mut st = c.prepare("SELECT def_id,enabled,status,timezone,freq,interval,time_of_day,byweekday,bymonthday,start_on,end_on,max_runs,overlap,catch_up,run_count,fired_count,next_run_at,last_run_at,updated_at FROM schedules WHERE enabled=1 AND status='active' AND next_run_at<=? ORDER BY next_run_at").map_err(|e| e.to_string())?;
        let rows = st.query_map(params![now], map_schedule).map_err(|e| e.to_string())?;
        rows.collect::<std::result::Result<Vec<_>, _>>().map_err(|e| e.to_string())
    }

    pub fn upsert_schedule(&self, s: &Schedule) -> Result<()> {
        self.tx(|c| upsert_schedule_tx(c, s))
    }

    pub fn delete_schedule(&self, def_id: &str) -> Result<()> {
        self.tx(|c| { c.execute("DELETE FROM schedules WHERE def_id=?", params![def_id]).map_err(|e| e.to_string())?; Ok(()) })
    }

    pub fn count(&self, table: &str) -> i64 {
        if !["jobs", "queues", "job_definitions"].contains(&table) { return -1; }
        let c = self.conn.lock().unwrap();
        c.query_row(&format!("SELECT COUNT(*) FROM {}", table), [], |r| r.get::<_, i64>(0)).unwrap_or(-1)
    }

    /// Atomic backup: WAL checkpoint, copy into a temporary file, fsync,
    /// chmod 0600, fchown to the source uid/gid, then rename into place.
    pub fn backup(&self, path: &str) -> Result<()> {
        use std::fs::{File, OpenOptions};
        use std::io::{Read, Write};
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        use std::os::unix::io::AsRawFd;
        use std::time::{SystemTime, UNIX_EPOCH};
        {
            let c = self.conn.lock().unwrap();
            c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)").map_err(|e| e.to_string())?;
        }
        let p = home_expand(path);
        let parent = std::path::Path::new(&p).parent()
            .map(|x| x.to_path_buf()).unwrap_or_else(|| std::path::PathBuf::from("."));
        std::fs::create_dir_all(&parent).map_err(|e| e.to_string())?;
        let src_meta = std::fs::metadata(&self.path).map_err(|e| e.to_string())?;
        let (uid, gid) = (src_meta.uid(), src_meta.gid());
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos()).unwrap_or(0);
        let tmp = parent.join(format!(".jqbak.{}.{}", std::process::id(), stamp));
        let result = (|| -> Result<()> {
            let mut src = File::open(&self.path).map_err(|e| e.to_string())?;
            // Mode is set at creation (before any bytes are written); no
            // window exists in which the backup is world-readable.
            let mut dst = OpenOptions::new().write(true).create_new(true)
                .mode(0o600).open(&tmp).map_err(|e| e.to_string())?;
            let mut buf = [0u8; 65536];
            loop {
                let n = src.read(&mut buf).map_err(|e| e.to_string())?;
                if n == 0 { break; }
                dst.write_all(&buf[..n]).map_err(|e| e.to_string())?;
            }
            dst.flush().map_err(|e| e.to_string())?;
            dst.sync_all().map_err(|e| e.to_string())?;
            if unsafe { libc::fchmod(dst.as_raw_fd(), 0o600) } != 0 {
                return Err(format!("fchmod: {}", std::io::Error::last_os_error()));
            }
            if unsafe { libc::fchown(dst.as_raw_fd(), uid, gid) } != 0 {
                return Err(format!("fchown: {}", std::io::Error::last_os_error()));
            }
            drop(dst);
            std::fs::rename(&tmp, &p).map_err(|e| e.to_string())?;
            Ok(())
        })();
        if result.is_err() { let _ = std::fs::remove_file(&tmp); }
        result
    }
}

fn map_schedule(r: &Row<'_>) -> std::result::Result<Schedule, rusqlite::Error> {
    let freq: String = r.get("freq")?;
    let overlap: String = r.get("overlap")?;
    let bw: Option<String> = r.get("byweekday")?;
    let bm: Option<String> = r.get("bymonthday")?;
    Ok(Schedule {
        def_id: r.get("def_id")?, enabled: r.get::<_, i64>("enabled")? != 0,
        status: r.get("status")?, timezone: r.get("timezone")?,
        freq: Freq::from_str(&freq).unwrap_or(Freq::Daily), interval: r.get("interval")?,
        time_of_day: r.get("time_of_day")?,
        byweekday: serde_json::from_str(&bw.unwrap_or_else(|| "[]".into())).unwrap_or_default(),
        bymonthday: serde_json::from_str(&bm.unwrap_or_else(|| "[]".into())).unwrap_or_default(),
        start_on: r.get("start_on")?, end_on: r.get("end_on")?, max_runs: r.get("max_runs")?,
        overlap: match overlap.as_str() { "queue" => Overlap::Queue, "allow" => Overlap::Allow, _ => Overlap::Skip },
        catch_up: r.get::<_, i64>("catch_up")? != 0, run_count: r.get("run_count")?,
        fired_count: r.get("fired_count")?, next_run_at: r.get("next_run_at")?,
        last_run_at: r.get("last_run_at")?, updated_at: r.get("updated_at")?,
    })
}

pub fn upsert_schedule_tx(c: &Connection, s: &Schedule) -> Result<()> {
    c.execute("INSERT INTO schedules(def_id,enabled,status,timezone,freq,interval,time_of_day,byweekday,bymonthday,start_on,end_on,max_runs,overlap,catch_up,run_count,fired_count,next_run_at,last_run_at,updated_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19) ON CONFLICT(def_id) DO UPDATE SET enabled=excluded.enabled,status=excluded.status,timezone=excluded.timezone,freq=excluded.freq,interval=excluded.interval,time_of_day=excluded.time_of_day,byweekday=excluded.byweekday,bymonthday=excluded.bymonthday,start_on=excluded.start_on,end_on=excluded.end_on,max_runs=excluded.max_runs,overlap=excluded.overlap,catch_up=excluded.catch_up,run_count=excluded.run_count,fired_count=excluded.fired_count,next_run_at=excluded.next_run_at,last_run_at=excluded.last_run_at,updated_at=excluded.updated_at",
        params![s.def_id,s.enabled as i64,s.status,s.timezone,s.freq.as_str(),s.interval,s.time_of_day,
            serde_json::to_string(&s.byweekday).unwrap(), serde_json::to_string(&s.bymonthday).unwrap(),
            s.start_on,s.end_on,s.max_runs,s.overlap.as_str(),s.catch_up as i64,s.run_count,s.fired_count,
            s.next_run_at,s.last_run_at,s.updated_at]).map_err(|e| e.to_string())?;
    Ok(())
}

/// Parse a job's steps JSON into typed steps (helper for binaries).
pub fn job_steps(j: &Job) -> Vec<Step> { j.steps.clone() }

/// Build a BTreeMap from a JSON object string.
pub fn json_map(s: &str) -> BTreeMap<String, String> { serde_json::from_str(s).unwrap_or_default() }

#[cfg(test)]
mod tests {
    use super::*;

    fn test_db() -> (Db, String) {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let p = format!(
            "/tmp/jobque_db_test_{}_{}.db",
            std::process::id(),
            nanos
        );
        let _ = std::fs::remove_file(&p);
        let db = Db::open(&p, 5000).expect("open test db");
        db.init_schema().expect("init schema");
        (db, p)
    }

    #[test]
    fn definition_revisions_are_capped() {
        let (db, p) = test_db();
        for i in 0..(MAX_DEFINITION_REVISIONS + 5) {
            db.insert_revision(
                "prod-job",
                &format!("hash{}", i),
                "apiVersion: jobque/v1",
                true,
                None,
            )
            .expect("insert revision");
        }
        let n: i64 = db
            .reader()
            .query_row(
                "SELECT COUNT(*) FROM definition_revisions WHERE def_id='prod-job'",
                [],
                |r| r.get(0),
            )
            .expect("count revisions");
        assert_eq!(n, MAX_DEFINITION_REVISIONS);
        drop(db);
        let _ = std::fs::remove_file(&p);
        let _ = std::fs::remove_file(format!("{}-wal", p));
        let _ = std::fs::remove_file(format!("{}-shm", p));
    }

    #[test]
    fn user_image_add_remove_is_idempotent_and_audited() {
        let (db, p) = test_db();
        // absent at first
        assert!(!db.list_allowed_images().unwrap().iter().any(|s| s == "ubuntu:22.04"));
        // add -> true, second add -> false (dedupe)
        assert!(db.add_allowed_image("ubuntu:22.04", "tester").unwrap());
        assert!(!db.add_allowed_image("ubuntu:22.04", "tester").unwrap());
        assert_eq!(db.list_allowed_images().unwrap(), vec!["ubuntu:22.04".to_string()]);
        // remove -> true, second remove -> false
        assert!(db.remove_allowed_image("ubuntu:22.04", "tester").unwrap());
        assert!(!db.remove_allowed_image("ubuntu:22.04", "tester").unwrap());
        assert!(db.list_allowed_images().unwrap().is_empty());
        // one add and one remove audit row
        {
            let c = db.conn.lock().unwrap();
            let adds: i64 = c
                .query_row(
                    "SELECT COUNT(*) FROM audit_log WHERE action='image_add' AND target_type='allowed_images' AND target_id='ubuntu:22.04'",
                    [],
                    |r| r.get(0),
                )
                .expect("audit read");
            let removes: i64 = c
                .query_row(
                    "SELECT COUNT(*) FROM audit_log WHERE action='image_remove' AND target_type='allowed_images' AND target_id='ubuntu:22.04'",
                    [],
                    |r| r.get(0),
                )
                .expect("audit read");
            assert_eq!((adds, removes), (1, 1));
        }
        let _ = std::fs::remove_file(&p);
    }
}
