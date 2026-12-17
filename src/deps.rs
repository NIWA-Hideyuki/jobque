//! Dependency edges: evaluation, wait-for graph diagnosis, and the
//! Phase 1-3 policy finalizer (hard-dead `after`, fail-all cycles, timeouts,
//! `onDependencyFailure`, array barriers and chain propagation).
//!
//! The scheduler still decides dispatch in `sched::dequeue_one`; this module
//! is the single source of truth for what a dependency edge means.  It also
//! builds the wait-for graph so `jobqtop explain`/`jobqtop deps` and the
//! daemon's periodic scan can report cycles and edges that can never fire.

use std::collections::{BTreeMap, HashMap, HashSet};

use rusqlite::{params, Connection, OptionalExtension};

use crate::db::{Db, Result};
use crate::exec::RunnerConfig;
use crate::model::*;
use crate::util::{epoch_now, iso_now, iso_to};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EdgeState {
    Satisfied,
    Waiting,
    NoPrior,
    Missing,
    Failed,
    Service,
    /// The newest array element succeeded, but an older element is unfinished
    /// or failed.  Current semantics still let the child run; this state is a
    /// warning until the array barrier mode exists.
    ArrayPartial,
}

impl EdgeState {
    pub fn is_blocking(self) -> bool {
        matches!(
            self,
            EdgeState::Waiting
                | EdgeState::NoPrior
                | EdgeState::Missing
                | EdgeState::Failed
                | EdgeState::Service
        )
    }

    pub fn cause(self) -> &'static str {
        match self {
            EdgeState::Satisfied => "satisfied",
            EdgeState::Waiting => "waiting",
            EdgeState::NoPrior => "no_prior",
            EdgeState::Missing => "missing",
            EdgeState::Failed => "failed",
            EdgeState::Service => "service",
            EdgeState::ArrayPartial => "array_partial",
        }
    }
}

#[derive(Clone, Debug)]
pub struct EdgeEval {
    pub kind: &'static str,
    pub value: String,
    pub target: Option<String>,
    pub state: EdgeState,
    pub detail: String,
}

#[derive(Clone, Debug)]
pub struct WaitingJob {
    pub job_id: String,
    pub state: String,
    pub definition_id: Option<String>,
    pub queued_at: String,
    pub dependency_timeout_seconds: Option<i64>,
    pub on_dependency_failure: String,
    pub reasons: Vec<String>,
    pub edges: Vec<EdgeEval>,
}

#[derive(Clone, Debug, Default)]
pub struct Diagnosis {
    pub waiting: Vec<WaitingJob>,
    pub cycles: Vec<Vec<String>>,
    pub counts: BTreeMap<&'static str, i64>,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct ScanSummary {
    pub waiting: i64,
    pub stuck: i64,
    pub cycles: i64,
    pub finalized: i64,
}

#[derive(Clone, Debug)]
struct ActiveJob {
    job_id: String,
    state: String,
    definition_id: Option<String>,
    queued_at: String,
    dependency_timeout_seconds: Option<i64>,
    on_dependency_failure: String,
    deps: Vec<Dep>,
}

fn state_exit(state: &str, exit: Option<i64>) -> String {
    match exit {
        Some(n) => format!("{} exit={}", state, n),
        None => state.to_string(),
    }
}

fn active_jobs(c: &Connection) -> Result<Vec<ActiveJob>> {
    let mut st = c
        .prepare(
            "SELECT job_id,state,definition_id,queued_at,dependency_timeout_seconds,\
             on_dependency_failure,deps FROM jobs \
             WHERE state IN ('Q','W','T','H') AND deps<>'[]' ORDER BY seq",
        )
        .map_err(|e| e.to_string())?;
    let rows = st
        .query_map([], |r| {
            let deps: String = r.get(6)?;
            Ok(ActiveJob {
                job_id: r.get(0)?,
                state: r.get(1)?,
                definition_id: r.get(2)?,
                queued_at: r.get(3)?,
                dependency_timeout_seconds: r.get(4)?,
                on_dependency_failure: r
                    .get::<_, Option<String>>(5)?
                    .unwrap_or_else(|| "wait".into()),
                deps: serde_json::from_str(&deps).unwrap_or_default(),
            })
        })
        .map_err(|e| e.to_string())?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())
}

/// Evaluate one edge for the job `job_id`.  `job_id` is excluded from the
/// `dependsOn` newest-job lookup, matching the scheduler's SQL exactly.
pub fn evaluate_edge_for(c: &Connection, job_id: &str, dep: &Dep) -> Result<EdgeEval> {
    // A self-dependency (`dependsOn: [<own definition>]`) is the run-to-run
    // serialization idiom: it must wait for the previous run, not for the
    // newest other run.  The latter turns two concurrently queued runs into a
    // mutual wait (A waits for B, B waits for A) that the cycle scan then
    // fails as a deadlock.  Resolve the own-definition edge by `seq < current
    // seq`, which always points at the previous submission.
    let current: Option<(i64, Option<String>)> = c
        .query_row(
            "SELECT seq,definition_id FROM jobs WHERE job_id=?",
            params![job_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(|e| e.to_string())?;
    match dep {
        Dep::Job(id) => {
            let row: Option<(String, Option<i64>, i64)> = c
                .query_row(
                    "SELECT state,exit_status,service FROM jobs WHERE job_id=?",
                    params![id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()
                .map_err(|e| e.to_string())?;
            match row {
                None => Ok(EdgeEval {
                    kind: "job",
                    value: id.clone(),
                    target: None,
                    state: EdgeState::Missing,
                    detail: format!("waiting for job {}: not found", id),
                }),
                Some((state, exit, service)) => {
                    let satisfied = state == "A" && exit == Some(0);
                    if !satisfied && state == "R" && service != 0 {
                        return Ok(EdgeEval {
                            kind: "job",
                            value: id.clone(),
                            target: Some(id.clone()),
                            state: EdgeState::Satisfied,
                            detail: format!(
                                "job {} is a running service (start counts as ready; no health check)",
                                id
                            ),
                        });
                    }
                    let edge_state = if satisfied {
                        EdgeState::Satisfied
                    } else if state == "A" || state == "E" {
                        EdgeState::Failed
                    } else {
                        EdgeState::Waiting
                    };
                    let detail = if satisfied {
                        format!("job {} archived successfully", id)
                    } else {
                        format!("waiting for job {}: state {}", id, state_exit(&state, exit))
                    };
                    Ok(EdgeEval {
                        kind: "job",
                        value: id.clone(),
                        target: Some(id.clone()),
                        state: edge_state,
                        detail,
                    })
                }
            }
        }
        Dep::Def(def) => {
            let self_edge = current
                .as_ref()
                .and_then(|(_, d)| d.as_deref())
                .map(|d| d == def.as_str())
                .unwrap_or(false);
            let row: Option<(String, String, Option<i64>, i64, Option<String>, i64, Option<i64>)> =
                if self_edge {
                    let seq = current.as_ref().map(|(s, _)| *s).unwrap_or(0);
                    c.query_row(
                        "SELECT job_id,state,exit_status,service,array_id,array_barrier,array_count FROM jobs \
                         WHERE definition_id=? AND seq<? ORDER BY seq DESC LIMIT 1",
                        params![def, seq],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)),
                    )
                    .optional()
                    .map_err(|e| e.to_string())?
                } else {
                    c.query_row(
                        "SELECT job_id,state,exit_status,service,array_id,array_barrier,array_count FROM jobs \
                         WHERE definition_id=? AND job_id<>? ORDER BY seq DESC LIMIT 1",
                        params![def, job_id],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)),
                    )
                    .optional()
                    .map_err(|e| e.to_string())?
                };
            let Some((id, state, exit, service, array_id, array_barrier, array_count)) = row else {
                return Ok(EdgeEval {
                    kind: "definition",
                    value: def.clone(),
                    target: None,
                    state: EdgeState::NoPrior,
                    detail: format!("waiting for definition {}: no prior job", def),
                });
            };
            let base = format!(
                "waiting for definition {}: newest job {} is {}",
                def,
                id,
                state_exit(&state, exit)
            );
            if state == "A" && exit == Some(0) {
                if let Some(aid) = array_id.as_deref().filter(|s| !s.is_empty()) {
                    if array_barrier != 0 {
                        let expected = array_count.unwrap_or(1).max(1);
                        let rows: Vec<(String, String, Option<i64>)> = {
                            let mut st = c
                                .prepare(
                                    "SELECT job_id,state,exit_status FROM jobs \
                                     WHERE array_id=? ORDER BY seq",
                                )
                                .map_err(|e| e.to_string())?;
                            let rows = st
                                .query_map(params![aid], |r| {
                                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                                })
                                .map_err(|e| e.to_string())?;
                            rows.collect::<std::result::Result<Vec<_>, _>>()
                                .map_err(|e| e.to_string())?
                        };
                        let bad: Vec<String> = rows
                            .iter()
                            .filter(|(_, s, e)| s == "A" && *e != Some(0) || s == "E")
                            .map(|(bid, s, e)| format!("{}({})", bid, state_exit(s, *e)))
                            .collect();
                        if !bad.is_empty() {
                            return Ok(EdgeEval {
                                kind: "definition",
                                value: def.clone(),
                                target: Some(id.clone()),
                                state: EdgeState::Failed,
                                detail: format!(
                                    "array barrier: definition {} array {} has failed element(s): {}",
                                    def,
                                    aid,
                                    bad.join(", ")
                                ),
                            });
                        }
                        if (rows.len() as i64) < expected {
                            return Ok(EdgeEval {
                                kind: "definition",
                                value: def.clone(),
                                target: Some(id.clone()),
                                state: EdgeState::Failed,
                                detail: format!(
                                    "array barrier: definition {} array {} has {}/{} element(s); missing elements cannot satisfy the barrier",
                                    def,
                                    aid,
                                    rows.len(),
                                    expected
                                ),
                            });
                        }
                        let unfinished: Vec<String> = rows
                            .iter()
                            .filter(|(_, s, e)| !(s == "A" && *e == Some(0)))
                            .map(|(bid, s, e)| format!("{}({})", bid, state_exit(s, *e)))
                            .take(5)
                            .collect();
                        if !unfinished.is_empty() {
                            return Ok(EdgeEval {
                                kind: "definition",
                                value: def.clone(),
                                target: Some(id.clone()),
                                state: EdgeState::Waiting,
                                detail: format!(
                                    "array barrier: definition {} array {} waiting for element(s): {}",
                                    def,
                                    aid,
                                    unfinished.join(", ")
                                ),
                            });
                        }
                        return Ok(EdgeEval {
                            kind: "definition",
                            value: def.clone(),
                            target: Some(id.clone()),
                            state: EdgeState::Satisfied,
                            detail: format!(
                                "array barrier: all {} element(s) of definition {} array {} succeeded",
                                expected, def, aid
                            ),
                        });
                    }
                    let bad: Vec<(String, String, Option<i64>)> = {
                        let mut st = c
                            .prepare(
                                "SELECT job_id,state,exit_status FROM jobs \
                                 WHERE array_id=? AND job_id<>? \
                                   AND (state<>'A' OR COALESCE(exit_status,1)<>0) \
                                 ORDER BY seq LIMIT 5",
                            )
                            .map_err(|e| e.to_string())?;
                        let rows = st
                            .query_map(params![aid, id], |r| {
                                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                            })
                            .map_err(|e| e.to_string())?;
                        rows.collect::<std::result::Result<Vec<_>, _>>()
                            .map_err(|e| e.to_string())?
                    };
                    if !bad.is_empty() {
                        let list = bad
                            .iter()
                            .map(|(bid, bstate, bexit)| {
                                format!("{}({})", bid, state_exit(bstate, *bexit))
                            })
                            .collect::<Vec<_>>()
                            .join(", ");
                        return Ok(EdgeEval {
                            kind: "definition",
                            value: def.clone(),
                            target: Some(id.clone()),
                            state: EdgeState::ArrayPartial,
                            detail: format!(
                                "warning: definition {}: newest job {} succeeded, but array {} \
                                 has unfinished/failed element(s): {}",
                                def, id, aid, list
                            ),
                        });
                    }
                }
                return Ok(EdgeEval {
                    kind: "definition",
                    value: def.clone(),
                    target: Some(id.clone()),
                    state: EdgeState::Satisfied,
                    detail: format!(
                        "definition {}: newest job {} archived successfully",
                        def, id
                    ),
                });
            }
            if state == "R" && service != 0 {
                return Ok(EdgeEval {
                    kind: "definition",
                    value: def.clone(),
                    target: Some(id.clone()),
                    state: EdgeState::Satisfied,
                    detail: format!(
                        "definition {}: service job {} is running (start counts as ready; no health check)",
                        def, id
                    ),
                });
            }
            let edge_state = if state == "A" || state == "E" {
                EdgeState::Failed
            } else {
                EdgeState::Waiting
            };
            Ok(EdgeEval {
                kind: "definition",
                value: def.clone(),
                target: Some(id),
                state: edge_state,
                detail: base,
            })
        }
    }
}

pub fn evaluate_job_for(c: &Connection, job_id: &str, deps: &[Dep]) -> Result<Vec<EdgeEval>> {
    deps.iter()
        .map(|d| evaluate_edge_for(c, job_id, d))
        .collect()
}

pub fn evaluate_job(c: &Connection, j: &Job) -> Result<Vec<EdgeEval>> {
    evaluate_job_for(c, &j.job_id, &j.deps)
}

/// The first blocking edge, using the historic scheduler wording.
pub fn blocking_reason(c: &Connection, j: &Job) -> Result<Option<String>> {
    for edge in evaluate_job(c, j)? {
        if edge.state.is_blocking() {
            return Ok(Some(edge.detail));
        }
    }
    Ok(None)
}

/// Blocking edges after the first one, plus array warnings and the cycle path.
/// `sched::explain` adds these after `blocking_reason` so a job with several
/// unsatisfied edges shows all of them.
pub fn additional_reasons(c: &Connection, j: &Job) -> Result<Vec<String>> {
    let mut out = Vec::new();
    let mut seen_first = false;
    for edge in evaluate_job(c, j)? {
        if edge.state.is_blocking() {
            if seen_first {
                out.push(edge.detail.clone());
            } else {
                seen_first = true;
            }
        } else if edge.state == EdgeState::ArrayPartial {
            out.push(edge.detail.clone());
        }
    }
    if let Some(members) = cycle_for(c, &j.job_id)? {
        out.push(format!("dependency cycle among: {}", members.join(", ")));
    }
    Ok(out)
}

fn sccs(n: usize, adj: &[Vec<usize>], radj: &[Vec<usize>]) -> Vec<Vec<usize>> {
    let mut seen = vec![false; n];
    let mut order = Vec::with_capacity(n);
    for start in 0..n {
        if seen[start] {
            continue;
        }
        seen[start] = true;
        let mut stack: Vec<(usize, usize)> = vec![(start, 0)];
        while let Some((v, idx)) = stack.pop() {
            if idx < adj[v].len() {
                stack.push((v, idx + 1));
                let w = adj[v][idx];
                if !seen[w] {
                    seen[w] = true;
                    stack.push((w, 0));
                }
            } else {
                order.push(v);
            }
        }
    }

    let mut seen2 = vec![false; n];
    let mut out = Vec::new();
    for &start in order.iter().rev() {
        if seen2[start] {
            continue;
        }
        seen2[start] = true;
        let mut comp = Vec::new();
        let mut stack = vec![start];
        while let Some(v) = stack.pop() {
            comp.push(v);
            for &w in &radj[v] {
                if !seen2[w] {
                    seen2[w] = true;
                    stack.push(w);
                }
            }
        }
        out.push(comp);
    }
    out
}

fn cycle_components(c: &Connection, jobs: &[ActiveJob]) -> Result<Vec<Vec<String>>> {
    let index: HashMap<&str, usize> = jobs
        .iter()
        .enumerate()
        .map(|(i, j)| (j.job_id.as_str(), i))
        .collect();
    let n = jobs.len();
    let mut adj = vec![Vec::new(); n];
    let mut radj = vec![Vec::new(); n];
    for (i, j) in jobs.iter().enumerate() {
        for edge in evaluate_job_for(c, &j.job_id, &j.deps)? {
            if !edge.state.is_blocking() {
                continue;
            }
            let Some(target) = edge.target.as_deref() else {
                continue;
            };
            if target == j.job_id {
                continue;
            }
            if let Some(&t) = index.get(target) {
                adj[i].push(t);
                radj[t].push(i);
            }
        }
    }
    let mut out = Vec::new();
    for comp in sccs(n, &adj, &radj) {
        if comp.len() < 2 {
            continue;
        }
        let mut ids: Vec<String> = comp.into_iter().map(|i| jobs[i].job_id.clone()).collect();
        ids.sort();
        out.push(ids);
    }
    out.sort();
    Ok(out)
}

pub fn cycle_for(c: &Connection, job_id: &str) -> Result<Option<Vec<String>>> {
    let jobs = active_jobs(c)?;
    for cycle in cycle_components(c, &jobs)? {
        if cycle.iter().any(|id| id == job_id) {
            return Ok(Some(cycle));
        }
    }
    Ok(None)
}

pub fn diagnose_conn(c: &Connection) -> Result<Diagnosis> {
    let jobs = active_jobs(c)?;
    let mut diag = Diagnosis::default();
    for j in &jobs {
        let edges = evaluate_job_for(c, &j.job_id, &j.deps)?;
        let blocking: Vec<&EdgeEval> = edges.iter().filter(|e| e.state.is_blocking()).collect();
        let warnings: Vec<&EdgeEval> = edges
            .iter()
            .filter(|e| e.state == EdgeState::ArrayPartial)
            .collect();
        if blocking.is_empty() && warnings.is_empty() {
            continue;
        }
        let mut reasons: Vec<String> = blocking.iter().map(|e| e.detail.clone()).collect();
        reasons.extend(warnings.iter().map(|e| e.detail.clone()));
        for e in &blocking {
            *diag.counts.entry(e.state.cause()).or_insert(0) += 1;
        }
        if !warnings.is_empty() {
            *diag.counts.entry("array_partial").or_insert(0) += 1;
        }
        diag.waiting.push(WaitingJob {
            job_id: j.job_id.clone(),
            state: j.state.clone(),
            definition_id: j.definition_id.clone(),
            queued_at: j.queued_at.clone(),
            dependency_timeout_seconds: j.dependency_timeout_seconds,
            on_dependency_failure: j.on_dependency_failure.clone(),
            reasons,
            edges,
        });
    }
    diag.cycles = cycle_components(c, &jobs)?;
    let cycle_jobs: i64 = diag.cycles.iter().map(|x| x.len() as i64).sum();
    if cycle_jobs > 0 {
        diag.counts.insert("cycle", cycle_jobs);
    }
    Ok(diag)
}

pub fn diagnose(db: &Db) -> Result<Diagnosis> {
    let c = db.reader();
    diagnose_conn(&c)
}

fn parse_issue(value: &str) -> Option<(&str, &str, i64)> {
    let mut parts = value.splitn(3, '|');
    let cause = parts.next()?;
    let target = parts.next()?;
    let seen = parts.next()?.parse::<i64>().ok()?;
    Some((cause, target, seen))
}

fn prune_meta(db: &Db, keep: &HashSet<String>) -> Result<()> {
    let stale: Vec<String> = {
        let c = db.reader();
        let mut st = c
            .prepare("SELECT key FROM meta WHERE key LIKE 'dep.issue.%' OR key LIKE 'dep.cycle.%'")
            .map_err(|e| e.to_string())?;
        let rows = st
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(|e| e.to_string())?;
        rows.flatten().filter(|k| !keep.contains(k)).collect()
    };
    if stale.is_empty() {
        return Ok(());
    }
    db.tx(|c| {
        for key in &stale {
            c.execute("DELETE FROM meta WHERE key=?", params![key])
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    })
}

/// Finalize a waiting job because its dependency can no longer succeed.
/// The update is conditional on `state='Q'`, so a concurrent dispatch wins.
pub fn finalize_dependency(
    db: &Db,
    cfg: &RunnerConfig,
    job: &Job,
    exit_status: i64,
    action: &str,
    reason: &str,
    detail: &str,
) -> Result<bool> {
    let now = iso_now();
    let changed: usize = db.tx(|c| {
        let n = c
            .execute(
                "UPDATE jobs SET state='A',exit_status=?,finished_at=?,lease_expires_at='',\
                 container_id='',suspended_at='',worker_pid=NULL,updated_at=? \
                 WHERE job_id=? AND state='Q'",
                params![exit_status, &now, &now, &job.job_id],
            )
            .map_err(|e| e.to_string())?;
        if n == 1 {
            Db::audit_tx(c, "deps", action, "jobs", &job.job_id, detail)?;
        }
        Ok(n)
    })?;
    if changed == 1 {
        crate::exec::remove_scratch(cfg, &job.job_id, None);
        let mut terminal = job.clone();
        terminal.state = JobState::A;
        terminal.exit_status = Some(exit_status);
        terminal.finished_at = Some(now);
        let _ = crate::notify::dispatch_event(
            db,
            cfg,
            &terminal,
            "dependency",
            reason,
        );
    }
    Ok(changed == 1)
}

/// Periodic daemon scan: record first-seen issues, audit once, and (Phase 1)
/// finalize `after` edges whose target disappeared.  Cycles are reported but
/// not acted on yet.
pub fn scan(
    db: &Db,
    cfg: &RunnerConfig,
    grace_seconds: i64,
    auto_fail: bool,
) -> Result<ScanSummary> {
    let diag = diagnose(db)?;
    let now = epoch_now();
    let mut keep = HashSet::new();
    let mut stuck_jobs = HashSet::new();
    let mut finalized = 0i64;

    for waiting in &diag.waiting {
        let blocking: Vec<&EdgeEval> = waiting
            .edges
            .iter()
            .filter(|e| e.state.is_blocking())
            .collect();
        if auto_fail && waiting.state == "Q" && !blocking.is_empty() {
            if let Some(limit) = waiting.dependency_timeout_seconds.filter(|t| *t > 0) {
                let started = iso_to(&waiting.queued_at).unwrap_or(now);
                if now.saturating_sub(started) >= limit {
                    if let Some(job) = db.get_job(&waiting.job_id)? {
                        if job.state == JobState::Q {
                            let detail = serde_json::json!({
                                "reason": "dependency timeout",
                                "limit_seconds": limit,
                            })
                            .to_string();
                            if finalize_dependency(
                                db,
                                cfg,
                                &job,
                                124,
                                "dependency_timeout",
                                &format!("dependency wait exceeded {}s", limit),
                                &detail,
                            )? {
                                finalized += 1;
                                stuck_jobs.remove(&waiting.job_id);
                                continue;
                            }
                        }
                    }
                }
            }
        }
        for edge in &waiting.edges {
            let tracked = matches!(
                edge.state,
                EdgeState::NoPrior
                    | EdgeState::Missing
                    | EdgeState::Failed
                    | EdgeState::Service
                    | EdgeState::ArrayPartial
            );
            if !tracked {
                continue;
            }
            let key = format!("dep.issue.{}.{}.{}", waiting.job_id, edge.kind, edge.value);
            keep.insert(key.clone());
            if edge.state.is_blocking() {
                stuck_jobs.insert(waiting.job_id.clone());
            }
            let target = edge.target.clone().unwrap_or_default();
            let mut first_seen = now;
            let mut fresh = true;
            if let Some(current) = db.meta_get(&key) {
                if let Some((cause, old_target, seen)) = parse_issue(&current) {
                    if cause == edge.state.cause() && old_target == target {
                        first_seen = seen;
                        fresh = false;
                    }
                }
            }
            if fresh {
                db.meta_set(&key, &format!("{}|{}|{}", edge.state.cause(), target, now))?;
                let detail = serde_json::json!({
                    "cause": edge.state.cause(),
                    "dependency": edge.value,
                    "target": edge.target,
                    "detail": edge.detail,
                })
                .to_string();
                db.audit("deps", "dependency_stuck", "jobs", &waiting.job_id, &detail)?;
                if edge.state.is_blocking() {
                    if let Some(job) = db.get_job(&waiting.job_id)? {
                        let _ = crate::notify::dispatch_event(
                            db,
                            cfg,
                            &job,
                            "stuck",
                            &edge.detail,
                        );
                    }
                }
            }
            let should_fail = match edge.state {
                EdgeState::Missing => true,
                EdgeState::Failed => waiting.on_dependency_failure == "fail",
                _ => false,
            };
            if auto_fail
                && should_fail
                && waiting.state == "Q"
                && now.saturating_sub(first_seen) >= grace_seconds.max(0)
            {
                if let Some(job) = db.get_job(&waiting.job_id)? {
                    if job.state == JobState::Q {
                        let detail = serde_json::json!({
                            "reason": if edge.state == EdgeState::Missing {
                                "dependency job missing"
                            } else {
                                "dependency failed"
                            },
                            "dependency": edge.value,
                        })
                        .to_string();
                        if finalize_dependency(
                            db,
                            cfg,
                            &job,
                            125,
                            "dependency_failed",
                            &format!("dependency {} is {}", edge.value, edge.state.cause()),
                            &detail,
                        )? {
                            finalized += 1;
                            keep.remove(&key);
                            stuck_jobs.remove(&waiting.job_id);
                            break;
                        }
                    }
                }
            }
        }
    }

    for cycle in &diag.cycles {
        let mut ids = cycle.clone();
        ids.sort();
        let key = format!("dep.cycle.{}", ids.join(","));
        keep.insert(key.clone());
        for id in cycle {
            stuck_jobs.insert(id.clone());
        }
        let first_seen = db
            .meta_get(&key)
            .and_then(|v| v.parse::<i64>().ok())
            .unwrap_or(now);
        if db.meta_get(&key).is_none() {
            db.meta_set(&key, &now.to_string())?;
            let detail = serde_json::json!({ "members": cycle }).to_string();
            let target = cycle.first().cloned().unwrap_or_default();
            db.audit("deps", "dependency_cycle", "jobs", &target, &detail)?;
            if let Some(job) = db.get_job(&target)? {
                let _ = crate::notify::dispatch_event(
                    db,
                    cfg,
                    &job,
                    "stuck",
                    &format!("dependency cycle among: {}", cycle.join(", ")),
                );
            }
        }
        if auto_fail && now.saturating_sub(first_seen) >= grace_seconds.max(0) {
            for id in cycle {
                if let Some(job) = db.get_job(id)? {
                    if job.state == JobState::Q {
                        let detail = serde_json::json!({
                            "reason": "dependency cycle",
                            "members": cycle,
                        })
                        .to_string();
                        if finalize_dependency(
                            db,
                            cfg,
                            &job,
                            125,
                            "dependency_failed",
                            "dependency cycle",
                            &detail,
                        )? {
                            finalized += 1;
                            stuck_jobs.remove(id);
                        }
                    }
                }
            }
        }
    }

    let diag = if finalized > 0 { diagnose(db)? } else { diag };
    prune_meta(db, &keep)?;

    let waiting = diag
        .waiting
        .iter()
        .filter(|w| w.edges.iter().any(|e| e.state.is_blocking()))
        .count() as i64;
    let stuck = stuck_jobs.len() as i64;
    let cycles = diag.cycles.len() as i64;
    let count = |name: &str| diag.counts.get(name).copied().unwrap_or(0);
    db.meta_set("dep_scan_waiting", &waiting.to_string())?;
    db.meta_set("dep_scan_stuck", &stuck.to_string())?;
    db.meta_set("dep_scan_cycles", &cycles.to_string())?;
    db.meta_set("dep_scan_missing", &count("missing").to_string())?;
    db.meta_set("dep_scan_failed", &count("failed").to_string())?;
    db.meta_set("dep_scan_service", &count("service").to_string())?;
    db.meta_set("dep_scan_no_prior", &count("no_prior").to_string())?;
    db.meta_set("dep_scan_array_partial", &count("array_partial").to_string())?;
    db.meta_set("dep_scan_cycle_jobs", &count("cycle").to_string())?;

    Ok(ScanSummary { waiting, stuck, cycles, finalized })
}

pub fn metrics_text(db: &Db) -> String {
    let get = |key: &str| {
        db.meta_get(key)
            .and_then(|v| v.parse::<i64>().ok())
            .unwrap_or(0)
    };
    let mut out = String::new();
    out.push_str("# HELP jobque_dependency_waiting Jobs with a blocked dependency edge.\n");
    out.push_str("# TYPE jobque_dependency_waiting gauge\n");
    out.push_str(&format!(
        "jobque_dependency_waiting {}\n",
        get("dep_scan_waiting")
    ));
    out.push_str("# HELP jobque_dependency_stuck Jobs blocked by a dependency.\n");
    out.push_str("# TYPE jobque_dependency_stuck gauge\n");
    for reason in [
        "missing",
        "failed",
        "service",
        "no_prior",
        "array_partial",
        "cycle",
    ] {
        let key = match reason {
            "cycle" => "dep_scan_cycle_jobs".to_string(),
            other => format!("dep_scan_{}", other),
        };
        out.push_str(&format!(
            "jobque_dependency_stuck{{reason=\"{}\"}} {}\n",
            reason,
            get(&key)
        ));
    }
    out.push_str("# HELP jobque_dependency_cycles Dependency cycles observed by the last scan.\n");
    out.push_str("# TYPE jobque_dependency_cycles gauge\n");
    out.push_str(&format!(
        "jobque_dependency_cycles {}\n",
        get("dep_scan_cycles")
    ));
    out
}

/// Validate `spec.after` against the real job table.  Missing ids are always
/// rejected; a failed/cancelled parent is rejected unless the caller opts in.
pub fn validate_after_conn(c: &Connection, after: &[String], allow_dead: bool) -> Result<()> {
    if after.is_empty() {
        return Ok(());
    }
    let max_seq: i64 = c
        .query_row("SELECT COALESCE(MAX(seq),0) FROM jobs", [], |r| r.get(0))
        .unwrap_or(0);
    for (i, id) in after.iter().enumerate() {
        let row: Option<(String, Option<i64>)> = c
            .query_row(
                "SELECT state,exit_status FROM jobs WHERE job_id=?",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        let Some((state, exit)) = row else {
            let seq = id
                .split('.')
                .next()
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(0);
            let hint = if seq > max_seq {
                "future job id"
            } else {
                "unknown or deleted job"
            };
            return Err(format!(
                "spec.after[{}]: job {} not found ({})",
                i, id, hint
            ));
        };
        let dead = (state == "A" && exit != Some(0)) || state == "E";
        if dead && !allow_dead {
            return Err(format!(
                "spec.after[{}]: job {} is {}; rerun it or pass --allow-dead-deps",
                i,
                id,
                state_exit(&state, exit)
            ));
        }
    }
    Ok(())
}

pub fn validate_after(db: &Db, after: &[String], allow_dead: bool) -> Result<()> {
    let c = db.reader();
    validate_after_conn(&c, after, allow_dead)
}

fn collect_definitions(db: &Db, catalog_dir: Option<&str>) -> BTreeMap<String, Vec<String>> {
    let mut graph = BTreeMap::new();
    for d in db.list_definitions().unwrap_or_default() {
        if !d.valid {
            continue;
        }
        let dir = catalog_dir.unwrap_or("");
        if let Ok(spec) = crate::yaml::parse_with_extends(&d.source, &d.def_id, dir, Some(db), None) {
            graph.insert(d.def_id, spec.depends_on);
        }
    }
    if let Some(dir) = catalog_dir {
        for (id, path) in crate::catalog::def_files(dir) {
            let text = match crate::catalog::read_bounded(
                &path.to_string_lossy(),
                crate::catalog::MAX_DEF_BYTES,
            ) {
                Ok(t) => t,
                Err(_) => continue,
            };
            if let Ok(spec) =
                crate::yaml::parse_with_extends(&text, &id, dir, Some(db), None)
            {
                graph.insert(id, spec.depends_on);
            }
        }
    }
    graph
}

fn cycle_reachable(start: &str, graph: &BTreeMap<String, Vec<String>>) -> Option<Vec<String>> {
    fn dfs(
        cur: &str,
        graph: &BTreeMap<String, Vec<String>>,
        path: &mut Vec<String>,
        on_path: &mut HashSet<String>,
        done: &mut HashSet<String>,
    ) -> Option<Vec<String>> {
        path.push(cur.to_string());
        on_path.insert(cur.to_string());
        if let Some(nexts) = graph.get(cur) {
            for next in nexts {
                // A self-edge is the run-to-run serialization idiom, not a cycle.
                if next == cur {
                    continue;
                }
                if on_path.contains(next) {
                    let pos = path.iter().position(|x| x == next).unwrap_or(0);
                    let mut cycle = path[pos..].to_vec();
                    cycle.push(next.clone());
                    return Some(cycle);
                }
                if !done.contains(next) {
                    if let Some(cycle) = dfs(next, graph, path, on_path, done) {
                        return Some(cycle);
                    }
                }
            }
        }
        on_path.remove(cur);
        path.pop();
        done.insert(cur.to_string());
        None
    }

    let mut path = Vec::new();
    let mut on_path = HashSet::new();
    let mut done = HashSet::new();
    dfs(start, graph, &mut path, &mut on_path, &mut done)
}

/// Definition-level cycle check used by submit.  Returns a printable path when
/// a cycle (including one reachable through the new definition's edges) exists.
pub fn definition_cycle(
    db: &Db,
    catalog_dir: Option<&str>,
    new_id: Option<&str>,
    spec: &JobSpec,
) -> Option<String> {
    if spec.depends_on.is_empty() {
        return None;
    }
    let id = new_id.filter(|s| !s.is_empty())?;
    let mut graph = collect_definitions(db, catalog_dir);
    graph.insert(id.to_string(), spec.depends_on.clone());
    cycle_reachable(id, &graph).map(|path| format!("dependency cycle: {}", path.join(" -> ")))
}

/// Find definitions whose `dependsOn` names one of `candidates`.
pub fn referenced_definition(
    db: &Db,
    catalog_dir: &str,
    candidates: &[&str],
) -> Option<(String, Vec<String>)> {
    let graph = collect_definitions(db, Some(catalog_dir));
    for candidate in candidates.iter().filter(|s| !s.is_empty()) {
        let mut refs: Vec<String> = graph
            .iter()
            .filter(|(def, deps)| def.as_str() != *candidate && deps.iter().any(|d| d == *candidate))
            .map(|(def, _)| def.clone())
            .collect();
        if !refs.is_empty() {
            refs.sort();
            return Some(((*candidate).to_string(), refs));
        }
    }
    None
}

fn active_dependents(db: &Db, target_id: &str) -> Result<Vec<String>> {
    let jobs = db.list_jobs(
        Some(&[JobState::Q, JobState::W, JobState::T, JobState::H]),
        None,
    )?;
    let mut out = Vec::new();
    for j in jobs {
        for dep in &j.deps {
            if let Dep::Job(id) = dep {
                if id == target_id {
                    out.push(j.job_id.clone());
                    break;
                }
            }
        }
    }
    Ok(out)
}

fn newest_dependents(db: &Db, target_id: &str) -> Result<Vec<String>> {
    let jobs = db.list_jobs(
        Some(&[JobState::Q, JobState::W, JobState::T, JobState::H]),
        None,
    )?;
    let mut out = Vec::new();
    let c = db.reader();
    for j in &jobs {
        for dep in &j.deps {
            if let Dep::Def(def) = dep {
                let newest: Option<String> = c
                    .query_row(
                        "SELECT job_id FROM jobs WHERE definition_id=? AND job_id<>? \
                         ORDER BY seq DESC LIMIT 1",
                        params![def, j.job_id],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| e.to_string())?;
                if newest.as_deref() == Some(target_id) {
                    out.push(j.job_id.clone());
                    break;
                }
            }
        }
    }
    Ok(out)
}

/// Refuse a delete that would silently leave active jobs waiting on this run.
pub fn delete_block(db: &Db, target_id: &str) -> Result<Option<String>> {
    let mut refs = active_dependents(db, target_id)?;
    refs.extend(newest_dependents(db, target_id)?);
    refs.sort();
    refs.dedup();
    if refs.is_empty() {
        Ok(None)
    } else {
        Ok(Some(format!(
            "delete blocked: {} active job(s) depend on this run: {}",
            refs.len(),
            refs.join(", ")
        )))
    }
}

/// Rerunning a successful parent resets its success and can block children
/// that were about to run.  Failed parents are exempt: rerunning them is the
/// documented recovery path.
pub fn rerun_block(db: &Db, target_id: &str) -> Result<Option<String>> {
    let job = match db.get_job(target_id)? {
        Some(j) => j,
        None => return Ok(None),
    };
    if job.state != JobState::A || job.exit_status != Some(0) {
        return Ok(None);
    }
    let mut refs = active_dependents(db, target_id)?;
    refs.extend(newest_dependents(db, target_id)?);
    refs.sort();
    refs.dedup();
    if refs.is_empty() {
        Ok(None)
    } else {
        Ok(Some(format!(
            "rerun blocked: {} active job(s) depend on this successful run: {}",
            refs.len(),
            refs.join(", ")
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scc_finds_mutual_cycle() {
        let adj = vec![vec![1], vec![0], vec![2]];
        let radj = vec![vec![1], vec![0], vec![2]];
        let comps = sccs(3, &adj, &radj);
        assert!(comps.iter().any(|c| c.len() == 2));
    }

    #[test]
    fn issue_value_round_trip() {
        let (cause, target, seen) = parse_issue("missing||123").unwrap();
        assert_eq!(cause, "missing");
        assert_eq!(target, "");
        assert_eq!(seen, 123);
    }
}
