//! Integration tests against a real SQLite store (no mocks).
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use jobque_core::catalog;
use jobque_core::db::Db;
use jobque_core::deps;
use jobque_core::exec::{self, RunnerConfig};
use jobque_core::model::*;
use jobque_core::sched::{self, Scheduler};
use jobque_core::submit::{self, SubmitOpts};
use jobque_core::util::iso_now;
use jobque_core::yaml;

static SEQ: AtomicU64 = AtomicU64::new(0);

fn db() -> Db {
    let n = SEQ.fetch_add(1, Ordering::SeqCst);
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    let p = format!("/tmp/jobque-test-{}-{}.db", std::process::id(), stamp + n as u128);
    let _ = std::fs::remove_file(&p);
    let d = Db::open(&p, 5000).unwrap();
    d.init_schema().unwrap();
    d
}

/// Per-test allowed root. Tests run in parallel and job ids repeat across
/// stores; sharing `temp_dir()` made scratch removal race (the scratch path is
/// `<root>/.jobque/scratch/<job_id>`).
fn unique_root() -> String {
    let n = SEQ.fetch_add(1, Ordering::SeqCst);
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    let p = std::env::temp_dir().join(format!("jobque-root-{}-{}", std::process::id(), stamp + n as u128));
    std::fs::create_dir_all(&p).unwrap();
    p.to_string_lossy().to_string()
}

fn spec(text: &str) -> JobSpec { yaml::parse_definition(text, None, None).unwrap() }

fn submit(db: &Db, s: &JobSpec) -> Vec<String> {
    submit::submit_spec(db, s, &SubmitOpts { actor: "test", ..Default::default() }).unwrap()
}

#[test]
fn array_expands_into_independent_tasks() {
    let d = db();
    let s = spec(r#"
apiVersion: jobque/v1
kind: Job
metadata: { name: array-job }
spec:
  class: batch
  steps:
    - name: main
      image: alpine
      command: ["/bin/echo", "hi"]
  array:
    count: 3
    start: 10
    step: 2
"#);
    let ids = submit(&d, &s);
    assert_eq!(ids.len(), 3);
    let jobs: Vec<Job> = ids.iter().map(|id| d.get_job(id).unwrap().unwrap()).collect();
    let arr = jobs[0].array_id.clone().unwrap();
    assert!(jobs.iter().all(|j| j.array_id.as_deref() == Some(arr.as_str())));
    assert_eq!(jobs.iter().map(|j| j.array_index.unwrap()).collect::<Vec<_>>(), vec![10, 12, 14]);
    assert_eq!(jobs[0].environment.get("JOBQUE_ARRAY_SIZE").unwrap(), "3");
    assert_eq!(jobs[2].environment.get("JOBQUE_ARRAY_INDEX").unwrap(), "14");
    assert!(jobs.iter().all(|j| j.job_name.contains('[')));
}

#[test]
fn weighted_round_robin_respects_class_weights() {
    let d = db();
    let base = r#"
apiVersion: jobque/v1
kind: Job
metadata: { name: wrr }
spec:
  class: CLSS
  steps:
    - name: main
      image: alpine
      command: ["/bin/true"]
"#;
    for cls in ["urgent", "urgent", "urgent", "batch"] {
        submit(&d, &spec(&base.replace("CLSS", cls)));
    }
    for cls in ["batch", "urgent"] {
        let mut q = d.list_queues().unwrap().into_iter().find(|q| q.class == cls).unwrap();
        q.max_concurrent = 10;
        d.set_queue(&q).unwrap();
    }
    let mut sched = Scheduler { cursor: 1, ..Default::default() }; // start at urgent (weight 3)
    let mut order = Vec::new();
    for _ in 0..4 {
        match sched::dequeue_one(&d, &mut sched).unwrap() {
            Some(j) => order.push(j.class),
            None => break,
        }
    }
    assert_eq!(order, vec!["urgent", "urgent", "urgent", "batch"], "WRR order: {:?}", order);
}

#[test]
fn aging_increases_effective_priority() {
    let d = db();
    let ids = submit(&d, &spec(r#"
apiVersion: jobque/v1
kind: Job
metadata: { name: aged }
spec:
  class: batch
  priority: 2
  steps:
    - name: main
      image: alpine
      command: ["/bin/true"]
"#));
    let id = &ids[0];
    d.set_fields(id, &[("queued_at", "2020-01-01T00:00:00Z".into())]).unwrap();
    let e = sched::explain(&d, id).unwrap();
    assert_eq!(e.aging, MAX_AGING);
    assert_eq!(e.effective, 2 + MAX_AGING);
    assert!(e.wait_seconds > 0);
    assert!(e.reasons.is_empty());
}

#[test]
fn transient_failure_retries_then_archives() {
    // A non-zero step exit is PERMANENT: it goes straight to A with no retry
    // and the attempt counter unchanged.
    std::env::set_var("JOBQUE_RUNNER", "local");
    let d = db();
    let ids = submit(&d, &spec(r#"
apiVersion: jobque/v1
kind: Job
metadata: { name: fail-once }
spec:
  class: batch
  retryLimit: 1
  output: /tmp/jobque-retry.log
  steps:
    - name: main
      image: alpine
      command: ["/bin/sh", "-c", "exit 7"]
"#));
    let id = &ids[0];
    d.set_fields(id, &[("state", "R".into())]).unwrap();
    let root = unique_root();
    let mut cfg = RunnerConfig::new(&root);
    cfg.allow_local = true; // local runner requires explicit opt-in
    exec::run_job(&d, id, &cfg).unwrap();
    let j = d.get_job(id).unwrap().unwrap();
    assert_eq!(j.state, JobState::A, "non-zero exit must archive immediately");
    assert_eq!(j.attempt, 1, "permanent failure consumes no retry");
    assert_ne!(j.exit_status.unwrap_or(0), 0);
}

#[test]
fn transient_lease_failure_retries_then_archives() {
    // Lease expiry is a transient failure: E -> T -> A, consuming one retry.
    std::env::set_var("JOBQUE_RUNNER", "local");
    let d = db();
    let ids = submit(&d, &spec(r#"
apiVersion: jobque/v1
kind: Job
metadata: { name: lease-fail }
spec:
  class: batch
  retryLimit: 1
  output: /tmp/jobque-lease-retry.log
  steps:
    - name: main
      image: alpine
      command: ["/bin/sh", "-c", "sleep 5"]
"#));
    let id = &ids[0];
    let root = unique_root();
    let mut cfg = RunnerConfig::new(&root);
    cfg.allow_local = true; // local runner requires explicit opt-in
    let past = "2020-01-01T00:00:00Z";

    d.set_fields(id, &[("state", "R".into()), ("lease_expires_at", past.into())]).unwrap();
    exec::run_job(&d, id, &cfg).unwrap();
    let j = d.get_job(id).unwrap().unwrap();
    assert_eq!(j.state, JobState::T, "expected retry state, got {}", j.state);
    assert_eq!(j.attempt, 2, "retry increments attempt");

    d.set_fields(id, &[("state", "R".into()), ("lease_expires_at", past.into())]).unwrap();
    exec::run_job(&d, id, &cfg).unwrap();
    let j = d.get_job(id).unwrap().unwrap();
    assert_eq!(j.state, JobState::A, "expected archive after retry, got {}", j.state);
    assert_eq!(j.attempt, 2);
    assert_eq!(j.exit_status, Some(-1));
}

#[test]
fn max_runtime_caps_the_whole_job() {
    // maxRuntimeSeconds is one budget for the whole attempt: two 2s steps with
    // a 3s cap must fail during the second step, not per step (a per-step 3s
    // cap would let both steps finish).
    std::env::set_var("JOBQUE_RUNNER", "local");
    let d = db();
    let ids = submit(&d, &spec(r#"
apiVersion: jobque/v1
kind: Job
metadata: { name: runtime-cap }
spec:
  class: batch
  maxRuntimeSeconds: 3
  output: /tmp/jobque-maxruntime.log
  steps:
    - name: one
      image: alpine
      command: ["/bin/sh", "-c", "sleep 2"]
    - name: two
      image: alpine
      command: ["/bin/sh", "-c", "sleep 2"]
"#));
    let id = &ids[0];
    let mut cfg = RunnerConfig::new(&unique_root());
    cfg.allow_local = true;
    cfg.poll_ms = 100;
    d.set_fields(id, &[("state", "R".into())]).unwrap();
    exec::run_job(&d, id, &cfg).unwrap();
    let j = d.get_job(id).unwrap().unwrap();
    assert_eq!(j.max_runtime_seconds, Some(3), "cap must survive submission");
    assert_eq!(j.state, JobState::A, "expected archive after the cap, got {}", j.state);
    assert_eq!(j.exit_status, Some(-1));
    let reasons: Vec<String> = d
        .audit_rows(Some("jobs"), Some(id.as_str()), None)
        .unwrap()
        .into_iter()
        .filter(|r| r.action == "fail")
        .map(|r| r.detail)
        .collect();
    assert!(
        reasons.iter().any(|r| r.contains("max runtime exceeded")),
        "audit must name the cap: {reasons:?}"
    );
}

#[test]
fn a_live_worker_renews_the_lease_for_a_non_service_job() {
    // The lease is a liveness token. A running non-service job renews it, so a
    // job that outlives a single lease lifetime still completes; only a worker
    // that stops renewing (crash) is reclaimed.
    std::env::set_var("JOBQUE_RUNNER", "local");
    let d = db();
    let ids = submit(&d, &spec(r#"
apiVersion: jobque/v1
kind: Job
metadata: { name: lease-renew }
spec:
  class: batch
  output: /tmp/jobque-lease-renew.log
  steps:
    - name: main
      image: alpine
      command: ["/bin/sh", "-c", "sleep 5"]
"#));
    let id = &ids[0];
    let mut cfg = RunnerConfig::new(&unique_root());
    cfg.allow_local = true;
    cfg.lease_seconds = 3;
    cfg.lease_refresh_seconds = 1;
    // A lease that expires while the job is still running: without renewal the
    // loop would archive it with "lease expired" after ~3s.
    let short = jobque_core::util::iso_from(jobque_core::util::epoch_now() + 3);
    d.set_fields(id, &[("state", "R".into()), ("lease_expires_at", short)]).unwrap();
    exec::run_job(&d, id, &cfg).unwrap();
    let j = d.get_job(id).unwrap().unwrap();
    // A successful job passes C and is archived, so A with exit 0 is the
    // success shape; the point is that no "lease expired" fail happened.
    assert_eq!(j.state, JobState::A, "expected archive after success, got {}", j.state);
    assert_eq!(j.exit_status, Some(0), "the step must have finished");
    let details: Vec<String> = d
        .audit_rows(Some("jobs"), Some(id.as_str()), None)
        .unwrap()
        .into_iter()
        .map(|r| format!("{} {}", r.action, r.detail))
        .collect();
    assert!(
        !details.iter().any(|r| r.contains("lease expired")),
        "a live worker must not expire its own lease: {details:?}"
    );

    // Control: with renewal disabled (interval beyond the lease) the same job
    // must die with "lease expired", so the success above is caused by the
    // renewal and not by a lost lease check.
    d.set_fields(
        id,
        &[("state", "R".into()), ("lease_expires_at", jobque_core::util::iso_from(jobque_core::util::epoch_now() + 2))],
    )
    .unwrap();
    cfg.lease_refresh_seconds = 3600;
    exec::run_job(&d, id, &cfg).unwrap();
    let j = d.get_job(id).unwrap().unwrap();
    assert_eq!(j.state, JobState::A, "without renewal the cap applies: {}", j.state);
    let details: Vec<String> = d
        .audit_rows(Some("jobs"), Some(id.as_str()), None)
        .unwrap()
        .into_iter()
        .map(|r| format!("{} {}", r.action, r.detail))
        .collect();
    assert!(
        details.iter().any(|r| r.contains("lease expired")),
        "control run must record lease expired: {details:?}"
    );
}

#[test]
fn periodic_schedule_fires_a_job() {
    let d = db();
    let td = std::env::temp_dir().join(format!("jqcat-{}-{}", std::process::id(), SEQ.load(Ordering::SeqCst)));
    let _ = std::fs::remove_dir_all(&td);
    std::fs::create_dir_all(&td).unwrap();
    let dir = td.to_string_lossy().to_string();
    let yaml_text = r#"
apiVersion: jobque/v1
kind: Job
metadata: { name: periodic }
spec:
  class: batch
  steps:
    - name: main
      image: alpine
      command: ["/bin/echo", "tick"]
  schedule:
    enabled: true
    freq: daily
    time: "03:17"
"#;
    catalog::save_definition(&d, &dir, "periodic", yaml_text, None).unwrap();
    assert!(d.get_schedule("periodic").unwrap().is_some());
    // Force the next run into the past.
    d.exec("UPDATE schedules SET next_run_at='2020-01-01T00:00:00Z' WHERE def_id='periodic'").unwrap();
    catalog::periodic_scan(&d, &dir, "/tmp").unwrap();
    let jobs = d.list_jobs(None, None).unwrap();
    assert_eq!(jobs.len(), 1, "expected one scheduled job");
    assert_eq!(jobs[0].trigger, Trigger::Schedule);
    assert_eq!(jobs[0].definition_id.as_deref(), Some("periodic"));
    assert_eq!(jobs[0].schedule_run, Some(1));
    let s = d.get_schedule("periodic").unwrap().unwrap();
    assert_eq!(s.fired_count, 1);
    assert_eq!(s.run_count, 1);
    assert!(s.next_run_at > iso_now());
    let _ = std::fs::remove_dir_all(td);
}

#[test]
fn periodic_submit_failure_advances_the_schedule_and_continues() {
    let d = db();
    d.meta_set("max_active_per_owner", "1").unwrap();
    let td = std::env::temp_dir().join(format!(
        "jqcat-fail-{}-{}",
        std::process::id(),
        SEQ.load(Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&td);
    std::fs::create_dir_all(&td).unwrap();
    let dir = td.to_string_lossy().to_string();
    for name in ["sched_a", "sched_b"] {
        let text = format!(
            "apiVersion: jobque/v1\nkind: Job\nmetadata: {{ name: {name} }}\nspec:\n  class: batch\n  steps:\n    - name: main\n      image: alpine\n      command: [\"/bin/echo\", \"tick\"]\n  schedule:\n    freq: daily\n    time: \"04:17\"\n"
        );
        catalog::save_definition(&d, &dir, name, &text, None).unwrap();
    }
    d.exec("UPDATE schedules SET next_run_at='2020-01-01T00:00:00Z'").unwrap();

    // The first schedule fills the owner's single active slot; the second
    // submission is rejected by quota.  The scan must still advance both
    // next_run_at values instead of retrying the same occurrence forever.
    catalog::periodic_scan(&d, &dir, "/tmp").unwrap();
    let jobs = d.list_jobs(None, None).unwrap();
    assert_eq!(jobs.len(), 1, "only one scheduled job should fit the quota");
    let mut fired = 0;
    let mut ran = 0;
    for name in ["sched_a", "sched_b"] {
        let s = d.get_schedule(name).unwrap().unwrap();
        assert_ne!(s.next_run_at, "2020-01-01T00:00:00Z", "{name} did not advance");
        fired += s.fired_count;
        ran += s.run_count;
    }
    assert_eq!(fired, 2);
    assert_eq!(ran, 1);
    let _ = std::fs::remove_dir_all(td);
}

#[test]
fn validation_rejects_bad_definitions() {
    assert!(yaml::parse_definition("apiVersion: nope\nkind: Job\nspec: {}", None, None).is_err());
    assert!(yaml::parse_definition("apiVersion: jobque/v1\nkind: Job\nspec:\n  class: nonexistent\n  steps:\n    - name: x\n      image: alpine\n      command: [\"/bin/true\"]\n", Some(&db()), None).is_err());
}

const VALID_BASE: &str = r#"apiVersion: jobque/v1
kind: Job
metadata: { name: v }
spec:
  class: batch
  steps:
    - name: s
      image: alpine
      command: ["/bin/true"]
"#;

#[test]
fn validation_edge_rules() {
    // .jobque is rejected as a substring even without an allowed-root.
    let bad_out = VALID_BASE.replace("  class: batch\n", "  class: batch\n  output: /tmp/x.jobque/y\n");
    assert_eq!(yaml::parse_definition(&bad_out, None, None).unwrap_err().path, "spec.output");
    let bad_dsn = VALID_BASE.replace("      image: alpine\n",
        "      image: alpine\n      inputs:\n        - name: i\n          dsn: /tmp/foo.jobque/bar\n");
    assert_eq!(yaml::parse_definition(&bad_dsn, None, None).unwrap_err().path, "spec.steps[0].inputs[0].dsn");

    // resources.memory must be parseable.
    let bad_mem = VALID_BASE.replace("      image: alpine\n",
        "      image: alpine\n      resources:\n        memory: nonsense\n");
    assert_eq!(yaml::parse_definition(&bad_mem, None, None).unwrap_err().path, "spec.steps[0].resources.memory");
    let good_mem = VALID_BASE.replace("      image: alpine\n",
        "      image: alpine\n      resources:\n        memory: 512Mi\n");
    assert!(yaml::parse_definition(&good_mem, None, None).is_ok());

    // schedule startOn must not follow endOn.
    let bad_range = VALID_BASE.replace("  steps:\n",
        "  schedule:\n    freq: daily\n    time: \"01:00\"\n    startOn: 2026-03-01\n    endOn: 2026-02-01\n  steps:\n");
    assert_eq!(yaml::parse_definition(&bad_range, None, None).unwrap_err().path, "spec.schedule.startOn");

    // array.maxConcurrent = 0 means unbounded; start must be >= 0.
    let zero_conc = VALID_BASE.replace("  steps:\n",
        "  array:\n    count: 2\n    maxConcurrent: 0\n  steps:\n");
    assert!(yaml::parse_definition(&zero_conc, None, None).is_ok());
    let neg_start = VALID_BASE.replace("  steps:\n", "  array:\n    count: 2\n    start: -1\n  steps:\n");
    assert_eq!(yaml::parse_definition(&neg_start, None, None).unwrap_err().path, "spec.array.start");

    // Fully joined path normalization: leaving and re-entering the root is OK.
    let reenter = VALID_BASE.replace("      image: alpine\n",
        "      image: alpine\n      inputs:\n        - name: i\n          dsn: ../tmp/data\n");
    assert!(yaml::parse_definition(&reenter, None, Some("/tmp")).is_ok());
    let escape = VALID_BASE.replace("      image: alpine\n",
        "      image: alpine\n      inputs:\n        - name: i\n          dsn: ../../etc/passwd\n");
    assert!(yaml::parse_definition(&escape, None, Some("/tmp")).is_err());
}

#[test]
fn array_fail_fast_holds_active_siblings() {
    std::env::set_var("JOBQUE_RUNNER", "local");
    let d = db();
    let ids = submit(&d, &spec(r#"
apiVersion: jobque/v1
kind: Job
metadata: { name: ff }
spec:
  class: batch
  steps:
    - name: s
      image: alpine
      command: ["/bin/sh", "-c", "exit 3"]
  array:
    count: 3
    onFailure: fail-fast
"#));
    assert_eq!(ids.len(), 3);
    let arr = d.get_job(&ids[0]).unwrap().unwrap().array_id.unwrap();
    assert_eq!(d.get_job(&ids[0]).unwrap().unwrap().environment.get("JOBQUE_ARRAY_ON_FAILURE").map(String::as_str), Some("fail-fast"));
    d.set_fields(&ids[1], &[("state", "Q".into())]).unwrap();
    d.set_fields(&ids[2], &[("state", "T".into())]).unwrap();
    d.set_fields(&ids[0], &[("state", "R".into())]).unwrap();
    let mut cfg = RunnerConfig::new(&unique_root());
    cfg.allow_local = true; // local runner requires explicit opt-in
    exec::run_job(&d, &ids[0], &cfg).unwrap();
    for id in [&ids[1], &ids[2]] {
        let j = d.get_job(id).unwrap().unwrap();
        assert_eq!(j.state, JobState::H, "sibling should be held");
        assert_eq!(j.hold_types, vec!["USER".to_string()]);
    }
    let rows = d.audit_rows(None, None, None).unwrap();
    assert!(rows.iter().any(|r| r.action == "array_failfast" && r.target_id == arr));
}

#[test]
fn rerun_failed_indices_excludes_null_exit_status() {
    let d = db();
    let ids = submit(&d, &spec(r#"
apiVersion: jobque/v1
kind: Job
metadata: { name: arr }
spec:
  class: batch
  steps:
    - name: s
      image: alpine
      command: ["/bin/true"]
  array:
    count: 2
"#));
    let arr = d.get_job(&ids[0]).unwrap().unwrap().array_id.unwrap();
    d.set_fields(&ids[0], &[("state", "A".into()), ("exit_status", "9".into())]).unwrap();
    d.set_fields(&ids[1], &[("state", "A".into())]).unwrap(); // exit_status stays NULL
    let n = submit::rerun_failed_indices(&d, &arr, "test").unwrap();
    assert_eq!(n, 1, "NULL exit_status must be excluded");
    assert_eq!(d.get_job(&ids[0]).unwrap().unwrap().state, JobState::Q);
    assert_eq!(d.get_job(&ids[1]).unwrap().unwrap().state, JobState::A);
}

#[test]
fn rescan_does_not_override_runtime_schedule_state() {
    let d = db();
    let td = std::env::temp_dir().join(format!("jqcat20-{}-{}", std::process::id(), SEQ.load(Ordering::SeqCst)));
    let _ = std::fs::remove_dir_all(&td);
    std::fs::create_dir_all(&td).unwrap();
    let dir = td.to_string_lossy().to_string();
    let text = r#"apiVersion: jobque/v1
kind: Job
metadata: { name: sched }
spec:
  class: batch
  steps:
    - name: s
      image: alpine
      command: ["/bin/true"]
  schedule:
    enabled: false
    freq: daily
    time: "01:00"
"#;
    catalog::save_definition(&d, &dir, "sched", text, None).unwrap();
    assert!(!d.get_schedule("sched").unwrap().unwrap().enabled);
    catalog::toggle_schedule(&d, "sched").unwrap();
    assert!(d.get_schedule("sched").unwrap().unwrap().enabled);
    // Change the file so rescan actually reconciles the definition.
    std::fs::write(format!("{}/sched.yaml", dir), format!("{}\n# touched\n", text)).unwrap();
    catalog::rescan(&d, &dir, None).unwrap();
    let s = d.get_schedule("sched").unwrap().unwrap();
    assert!(s.enabled, "runtime resume must survive rescan");
    assert_eq!(s.status, "active");
    let _ = std::fs::remove_dir_all(td);
}

#[test]
fn explain_reports_priority_and_wrr_reasons() {
    let d = db();
    let base = r#"apiVersion: jobque/v1
kind: Job
metadata: { name: e }
spec:
  class: CLS
  priority: PRI
  steps:
    - name: s
      image: alpine
      command: ["/bin/true"]
"#;
    let low = submit(&d, &spec(&base.replace("CLS", "batch").replace("PRI", "0")))[0].clone();
    submit(&d, &spec(&base.replace("CLS", "batch").replace("PRI", "9")));
    d.meta_set("wrr_cursor", "1").unwrap(); // points to "urgent"
    let e = sched::explain(&d, &low).unwrap();
    assert!(e.reasons.iter().any(|r| r.contains("higher effective priority job") && r.contains("batch")));
    assert!(e.reasons.iter().any(|r| r.contains("WRR cursor points to class urgent")));
}

#[test]
fn timeline_view_and_atomic_backup() {
    use std::os::unix::fs::PermissionsExt;
    let d = db();
    submit(&d, &spec(VALID_BASE));
    {
        let c = d.reader();
        let n: i64 = c.query_row("SELECT COUNT(*) FROM sqlite_master WHERE type='view' AND name='v_job_timeline'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1, "v_job_timeline view missing");
    }
    let td = std::env::temp_dir().join(format!("jqbak-{}-{}", std::process::id(), SEQ.load(Ordering::SeqCst)));
    let _ = std::fs::remove_file(&td);
    let path = td.to_string_lossy().to_string();
    d.backup(&path).unwrap();
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let b = Db::open(&path, 1000).unwrap();
    assert_eq!(b.count("jobs"), 1);
    let _ = std::fs::remove_file(&td);
}

#[test]
fn local_runner_requires_explicit_opt_in() {
    let d = db();
    let ids = submit(&d, &spec(VALID_BASE));
    d.set_fields(&ids[0], &[("state", "R".into())]).unwrap();
    let mut cfg = RunnerConfig::new(&std::env::temp_dir().to_string_lossy());
    cfg.runner = "local".into();
    cfg.allow_local = false;
    let err = exec::run_job(&d, &ids[0], &cfg).unwrap_err();
    assert!(err.contains("local runner disabled"), "unexpected error: {err}");
    // A refused runner must not leave the row R with no worker.
    assert_eq!(d.get_job(&ids[0]).unwrap().unwrap().state, JobState::A);
}

#[test]
fn setup_failure_finalizes_the_job_instead_of_leaving_it_r() {
    let d = db();
    let root = unique_root();
    let mut cfg = RunnerConfig::new(&root);
    cfg.runner = "local".into();
    cfg.allow_local = true;
    let id = submit(&d, &spec(VALID_BASE))[0].clone();
    d.set_fields(&id, &[("state", "R".into())]).unwrap();

    // Make the scratch work directory uncreatable: a regular file occupies it.
    let work = format!("{}/.jobque/scratch/{}/work", root, id);
    std::fs::create_dir_all(std::path::Path::new(&work).parent().unwrap()).unwrap();
    std::fs::write(&work, "not a dir").unwrap();

    let err = exec::run_job(&d, &id, &cfg).unwrap_err();
    assert!(err.contains("mkdir"), "unexpected error: {err}");
    let j = d.get_job(&id).unwrap().unwrap();
    assert_eq!(j.state, JobState::A, "setup failure must not stick in R");
    assert_eq!(j.exit_status, Some(-1));
    let details: Vec<String> = d
        .audit_rows(Some("jobs"), Some(&id), None)
        .unwrap()
        .into_iter()
        .filter(|r| r.action == "fail")
        .map(|r| r.detail)
        .collect();
    assert!(
        details.iter().any(|d| d.contains("runner error")),
        "{details:?}"
    );
}


#[test]
fn dependency_blocks_dispatch_until_parent_archives_successfully() {
    let d = db();
    let parent = spec(r#"
apiVersion: jobque/v1
kind: Job
metadata: { name: parent }
spec:
  steps:
    - image: alpine
      command: ["/bin/true"]
"#);
    let child = spec(r#"
apiVersion: jobque/v1
kind: Job
metadata: { name: child }
spec:
  dependsOn: [parent]
  steps:
    - image: alpine
      command: ["/bin/true"]
"#);
    let pids = submit::submit_spec(
        &d,
        &parent,
        &SubmitOpts { definition_id: Some("parent"), actor: "test", ..Default::default() },
    )
    .unwrap();
    let cids = submit::submit_spec(
        &d,
        &child,
        &SubmitOpts { definition_id: Some("child"), actor: "test", ..Default::default() },
    )
    .unwrap();
    let child_job = d.get_job(&cids[0]).unwrap().unwrap();
    {
        let conn = d.reader();
        let reason = sched::dependency_block(&conn, &child_job).unwrap();
        assert!(reason.unwrap().contains("waiting for definition parent"));
    }
    let mut sched_state = Scheduler::default();
    let first = sched::dequeue_one(&d, &mut sched_state).unwrap().expect("parent dispatches");
    assert_eq!(first.job_id, pids[0]);
    // Parent is running, not archived: the child must stay queued.
    assert!(sched::dequeue_one(&d, &mut sched_state).unwrap().is_none());
    d.set_fields(&pids[0], &[("state", "A".into()), ("exit_status", "0".into())]).unwrap();
    let next = sched::dequeue_one(&d, &mut sched_state).unwrap().expect("child dispatches after parent");
    assert_eq!(next.job_id, cids[0]);
}

#[test]
fn dependency_on_failed_parent_keeps_child_queued() {
    let d = db();
    let parent = spec(r#"
apiVersion: jobque/v1
kind: Job
metadata: { name: parent-fail }
spec:
  steps:
    - image: alpine
      command: ["/bin/true"]
"#);
    let child = spec(r#"
apiVersion: jobque/v1
kind: Job
metadata: { name: child-wait }
spec:
  dependsOn: [parent-fail]
  steps:
    - image: alpine
      command: ["/bin/true"]
"#);
    let pids = submit::submit_spec(
        &d, &parent,
        &SubmitOpts { definition_id: Some("parent-fail"), actor: "test", ..Default::default() },
    ).unwrap();
    let cids = submit::submit_spec(
        &d, &child,
        &SubmitOpts { definition_id: Some("child-wait"), actor: "test", ..Default::default() },
    ).unwrap();
    d.set_fields(&pids[0], &[("state", "A".into()), ("exit_status", "2".into())]).unwrap();
    let mut sched_state = Scheduler::default();
    assert!(sched::dequeue_one(&d, &mut sched_state).unwrap().is_none());
    let cj = d.get_job(&cids[0]).unwrap().unwrap();
    let conn = d.reader();
    assert!(sched::dependency_block(&conn, &cj).unwrap().unwrap().contains("exit=2"));
}


#[test]
fn dependency_timeout_scan_finalizes_a_queued_child() {
    let d = db();
    let child = spec(r#"
apiVersion: jobque/v1
kind: Job
metadata: { name: timeout-child }
spec:
  dependsOn: [never-run]
  dependencyTimeoutSeconds: 1
  steps:
    - image: alpine
      command: ["/bin/true"]
"#);
    let ids = submit::submit_spec(
        &d,
        &child,
        &SubmitOpts { definition_id: Some("timeout-child"), actor: "test", ..Default::default() },
    )
    .unwrap();
    d.set_fields(&ids[0], &[("queued_at", "2000-01-01T00:00:00Z".into())]).unwrap();
    let cfg = RunnerConfig::new(&unique_root());
    deps::scan(&d, &cfg, 0, true).unwrap();
    let j = d.get_job(&ids[0]).unwrap().unwrap();
    assert_eq!(j.state, JobState::A);
    assert_eq!(j.exit_status, Some(124));
}

#[test]
fn on_dependency_failure_fail_finalizes_the_child() {
    let d = db();
    let parent = spec(r#"
apiVersion: jobque/v1
kind: Job
metadata: { name: fail-parent }
spec:
  steps:
    - image: alpine
      command: ["/bin/true"]
"#);
    let child = spec(r#"
apiVersion: jobque/v1
kind: Job
metadata: { name: fail-child }
spec:
  dependsOn: [fail-parent]
  onDependencyFailure: fail
  steps:
    - image: alpine
      command: ["/bin/true"]
"#);
    let pids = submit::submit_spec(
        &d, &parent,
        &SubmitOpts { definition_id: Some("fail-parent"), actor: "test", ..Default::default() },
    ).unwrap();
    let cids = submit::submit_spec(
        &d, &child,
        &SubmitOpts { definition_id: Some("fail-child"), actor: "test", ..Default::default() },
    ).unwrap();
    d.set_fields(&pids[0], &[("state", "A".into()), ("exit_status", "1".into())]).unwrap();
    let cfg = RunnerConfig::new(&unique_root());
    deps::scan(&d, &cfg, 0, true).unwrap();
    let j = d.get_job(&cids[0]).unwrap().unwrap();
    assert_eq!(j.state, JobState::A);
    assert_eq!(j.exit_status, Some(125));
}

#[test]
fn runtime_cycle_scan_fails_every_queued_member() {
    let d = db();
    let a = spec(r#"
apiVersion: jobque/v1
kind: Job
metadata: { name: cycle-a }
spec:
  dependsOn: [cycle-b]
  steps:
    - image: alpine
      command: ["/bin/true"]
"#);
    let b = spec(r#"
apiVersion: jobque/v1
kind: Job
metadata: { name: cycle-b }
spec:
  dependsOn: [cycle-a]
  steps:
    - image: alpine
      command: ["/bin/true"]
"#);
    let a_ids = submit::submit_spec(
        &d, &a,
        &SubmitOpts { definition_id: Some("cycle-a"), actor: "test", ..Default::default() },
    ).unwrap();
    let b_ids = submit::submit_spec(
        &d, &b,
        &SubmitOpts { definition_id: Some("cycle-b"), actor: "test", ..Default::default() },
    ).unwrap();
    let cfg = RunnerConfig::new(&unique_root());
    deps::scan(&d, &cfg, 0, true).unwrap();
    for id in [&a_ids[0], &b_ids[0]] {
        let j = d.get_job(id).unwrap().unwrap();
        assert_eq!(j.state, JobState::A, "{id}");
        assert_eq!(j.exit_status, Some(125), "{id}");
    }
}

#[test]
fn running_service_parent_satisfies_the_edge() {
    let d = db();
    let parent = spec(r#"
apiVersion: jobque/v1
kind: Job
metadata: { name: service-parent }
spec:
  service: true
  steps:
    - image: alpine
      command: ["/bin/sleep", "10"]
"#);
    let child = spec(r#"
apiVersion: jobque/v1
kind: Job
metadata: { name: service-child }
spec:
  dependsOn: [service-parent]
  steps:
    - image: alpine
      command: ["/bin/true"]
"#);
    let pids = submit::submit_spec(
        &d, &parent,
        &SubmitOpts { definition_id: Some("service-parent"), actor: "test", ..Default::default() },
    ).unwrap();
    let cids = submit::submit_spec(
        &d, &child,
        &SubmitOpts { definition_id: Some("service-child"), actor: "test", ..Default::default() },
    ).unwrap();
    d.set_fields(&pids[0], &[("state", "R".into())]).unwrap();
    let mut sched_state = Scheduler::default();
    let picked = sched::dequeue_one(&d, &mut sched_state).unwrap().expect("child dispatches");
    assert_eq!(picked.job_id, cids[0]);
}


#[test]
fn per_owner_running_quota_blocks_a_flood() {
    let d = db();
    let s = spec(r#"
apiVersion: jobque/v1
kind: Job
metadata: { name: quota-run }
spec:
  steps:
    - image: alpine
      command: ["/bin/true"]
"#);
    let ids = submit::submit_spec_as(
        &d, &s,
        &SubmitOpts { actor: "test", ..Default::default() },
        "alice", 1000,
    ).unwrap();
    let ids2 = submit::submit_spec_as(
        &d, &s,
        &SubmitOpts { actor: "test", ..Default::default() },
        "alice", 1000,
    ).unwrap();
    let mut sched_state = Scheduler { max_running_per_owner: 1, ..Default::default() };
    assert!(sched::dequeue_one(&d, &mut sched_state).unwrap().is_some());
    assert!(sched::dequeue_one(&d, &mut sched_state).unwrap().is_none());
    let second = d.get_job(&ids2[0]).unwrap().unwrap();
    let conn = d.reader();
    assert!(sched::owner_quota_block(&conn, &second, &sched_state).unwrap().unwrap().contains("max_running_per_owner"));
    let _ = ids;
}

#[test]
fn per_owner_queued_quota_is_enforced_at_submission() {
    let d = db();
    d.meta_set("max_active_per_owner", "1").unwrap();
    let s = spec(r#"
apiVersion: jobque/v1
kind: Job
metadata: { name: quota-queue }
spec:
  steps:
    - image: alpine
      command: ["/bin/true"]
"#);
    submit::submit_spec_as(
        &d, &s,
        &SubmitOpts { actor: "test", ..Default::default() },
        "bob", 1000,
    ).unwrap();
    let e = submit::submit_spec_as(
        &d, &s,
        &SubmitOpts { actor: "test", ..Default::default() },
        "bob", 1000,
    ).unwrap_err();
    assert!(e.contains("max_active_per_owner"), "{}", e);
    // Another owner still has room.
    submit::submit_spec_as(
        &d, &s,
        &SubmitOpts { actor: "test", ..Default::default() },
        "carol", 1000,
    ).unwrap();
}

#[test]
fn after_unknown_id_is_rejected_at_submit() {
    let d = db();
    let s = spec(r#"
apiVersion: jobque/v1
kind: Job
metadata: { name: after-unknown }
spec:
  after: ["999.jobque.local"]
  steps:
    - image: alpine
      command: ["/bin/true"]
"#);
    let e = submit::submit_spec(
        &d,
        &s,
        &SubmitOpts { actor: "test", ..Default::default() },
    )
    .unwrap_err();
    assert!(e.contains("spec.after[0]"), "{e}");
    assert!(e.contains("not found"), "{e}");
}

#[test]
fn after_failed_parent_requires_allow_dead_deps() {
    let d = db();
    let parent = spec(r#"
apiVersion: jobque/v1
kind: Job
metadata: { name: dead-parent }
spec:
  steps:
    - image: alpine
      command: ["/bin/true"]
"#);
    let pids = submit::submit_spec(
        &d,
        &parent,
        &SubmitOpts { definition_id: Some("dead-parent"), actor: "test", ..Default::default() },
    )
    .unwrap();
    d.set_fields(&pids[0], &[("state", "A".into()), ("exit_status", "7".into())]).unwrap();
    let child_text = r#"
apiVersion: jobque/v1
kind: Job
metadata: { name: dead-child }
spec:
  after: ["PARENT"]
  steps:
    - image: alpine
      command: ["/bin/true"]
"#.replace("PARENT", &pids[0]);
    let child = spec(&child_text);
    let e = submit::submit_spec(
        &d,
        &child,
        &SubmitOpts { definition_id: Some("dead-child"), actor: "test", ..Default::default() },
    )
    .unwrap_err();
    assert!(e.contains("spec.after[0]") && e.contains("exit=7"), "{e}");
    let ids = submit::submit_spec(
        &d,
        &child,
        &SubmitOpts {
            definition_id: Some("dead-child"),
            actor: "test",
            allow_dead_deps: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(ids.len(), 1);
}

#[test]
fn array_self_dependency_and_unseeded_self_dependency_are_rejected() {
    let d = db();
    let arr = spec(r#"
apiVersion: jobque/v1
kind: Job
metadata: { name: arrself }
spec:
  dependsOn: [arrself]
  array:
    count: 2
  steps:
    - image: alpine
      command: ["/bin/true"]
"#);
    let e = submit::submit_spec(
        &d,
        &arr,
        &SubmitOpts { definition_id: Some("arrself"), actor: "test", ..Default::default() },
    )
    .unwrap_err();
    assert!(e.contains("array job cannot depend on its own definition"), "{e}");

    let once = spec(r#"
apiVersion: jobque/v1
kind: Job
metadata: { name: selfonly }
spec:
  dependsOn: [selfonly]
  steps:
    - image: alpine
      command: ["/bin/true"]
"#);
    let e = submit::submit_spec(
        &d,
        &once,
        &SubmitOpts { definition_id: Some("selfonly"), actor: "test", ..Default::default() },
    )
    .unwrap_err();
    assert!(e.contains("has no prior job"), "{e}");

    // A bootstrap run without the self-edge makes the next submission legal.
    let boot = spec(r#"
apiVersion: jobque/v1
kind: Job
metadata: { name: selfonly }
spec:
  steps:
    - image: alpine
      command: ["/bin/true"]
"#);
    submit::submit_spec(
        &d,
        &boot,
        &SubmitOpts { definition_id: Some("selfonly"), actor: "test", ..Default::default() },
    )
    .unwrap();
    let ids = submit::submit_spec(
        &d,
        &once,
        &SubmitOpts { definition_id: Some("selfonly"), actor: "test", ..Default::default() },
    )
    .unwrap();
    assert_eq!(ids.len(), 1);
}

#[test]
fn dependency_cycle_is_detected_by_the_wait_for_graph() {
    let d = db();
    let a = spec(r#"
apiVersion: jobque/v1
kind: Job
metadata: { name: cyc-a }
spec:
  dependsOn: [cyc-b]
  steps:
    - image: alpine
      command: ["/bin/true"]
"#);
    let b = spec(r#"
apiVersion: jobque/v1
kind: Job
metadata: { name: cyc-b }
spec:
  dependsOn: [cyc-a]
  steps:
    - image: alpine
      command: ["/bin/true"]
"#);
    let a_id = submit::submit_spec(
        &d, &a,
        &SubmitOpts { definition_id: Some("cyc-a"), actor: "test", ..Default::default() },
    ).unwrap()[0].clone();
    let b_id = submit::submit_spec(
        &d, &b,
        &SubmitOpts { definition_id: Some("cyc-b"), actor: "test", ..Default::default() },
    ).unwrap()[0].clone();
    let diag = deps::diagnose(&d).unwrap();
    assert_eq!(diag.cycles.len(), 1, "cycles: {:?}", diag.cycles);
    let mut members = diag.cycles[0].clone();
    members.sort();
    let mut expected = vec![a_id, b_id];
    expected.sort();
    assert_eq!(members, expected);
    let mut sched_state = Scheduler::default();
    assert!(sched::dequeue_one(&d, &mut sched_state).unwrap().is_none());
}

#[test]
fn cancel_archives_with_130_and_is_not_requeued() {
    let d = db();
    let s = spec(r#"
apiVersion: jobque/v1
kind: Job
metadata: { name: cancel-me }
spec:
  steps:
    - image: alpine
      command: ["/bin/sleep", "30"]
"#);
    let id = submit(&d, &s)[0].clone();
    d.set_fields(&id, &[("state", "R".into())]).unwrap();
    let root = unique_root();
    let mut cfg = RunnerConfig::new(&root);
    cfg.runner = "local".into();
    exec::kill_job(&d, &cfg, &id, "test").unwrap();
    let j = d.get_job(&id).unwrap().unwrap();
    assert_eq!(j.state, JobState::A);
    assert_eq!(j.exit_status, Some(130));
    let actions: Vec<String> = d.audit_rows(Some("jobs"), Some(&id), None).unwrap()
        .into_iter().map(|r| r.action).collect();
    assert!(actions.iter().any(|a| a == "cancel"), "{actions:?}");

    // The old E->Q crash recovery must not resurrect a cancellation.
    exec::recover_on_start(&d, &cfg).unwrap();
    let j = d.get_job(&id).unwrap().unwrap();
    assert_eq!(j.state, JobState::A);
    assert_eq!(j.exit_status, Some(130));

    // A pre-0.16 cancellation is E + audit action `kill`; recovery must
    // finalize it instead of requeueing it.
    let legacy = submit(&d, &s)[0].clone();
    d.set_fields(
        &legacy,
        &[
            ("state", "E".into()),
            ("finished_at", iso_now()),
        ],
    )
    .unwrap();
    d.audit("test", "kill", "jobs", &legacy, "{}").unwrap();
    exec::recover_on_start(&d, &cfg).unwrap();
    let j = d.get_job(&legacy).unwrap().unwrap();
    assert_eq!(j.state, JobState::A);
    assert_eq!(j.exit_status, Some(130));
}

#[test]
fn delete_and_rerun_guards_see_waiting_dependents() {
    let d = db();
    let parent = spec(r#"
apiVersion: jobque/v1
kind: Job
metadata: { name: guard-parent }
spec:
  steps:
    - image: alpine
      command: ["/bin/true"]
"#);
    let pids = submit::submit_spec(
        &d, &parent,
        &SubmitOpts { definition_id: Some("guard-parent"), actor: "test", ..Default::default() },
    ).unwrap();
    d.set_fields(&pids[0], &[("state", "A".into()), ("exit_status", "0".into())]).unwrap();
    let child_text = r#"
apiVersion: jobque/v1
kind: Job
metadata: { name: guard-child }
spec:
  after: ["PARENT"]
  steps:
    - image: alpine
      command: ["/bin/true"]
"#.replace("PARENT", &pids[0]);
    let child = spec(&child_text);
    submit::submit_spec(
        &d, &child,
        &SubmitOpts { definition_id: Some("guard-child"), actor: "test", ..Default::default() },
    ).unwrap();

    let msg = deps::delete_block(&d, &pids[0]).unwrap().unwrap();
    assert!(msg.contains("delete blocked"), "{msg}");
    let err = submit::rerun_job(&d, &pids[0], "test").unwrap_err();
    assert!(err.contains("rerun blocked"), "{err}");

    // Deleting the parent externally (not through the guard) makes the
    // `after` edge dead; the daemon scan finalizes the child with 125.
    d.delete_job(&pids[0]).unwrap();
    let root = unique_root();
    let mut cfg = RunnerConfig::new(&root);
    cfg.runner = "local".into();
    deps::scan(&d, &cfg, 0, true).unwrap();
    let child_job = d.list_jobs(None, None).unwrap()
        .into_iter().find(|j| j.job_name == "guard-child").unwrap();
    assert_eq!(child_job.state, JobState::A);
    assert_eq!(child_job.exit_status, Some(125));
}

#[test]
fn rerun_and_hold_refuse_running_jobs_and_terminal_holds() {
    let d = db();
    let id = submit(&d, &spec(VALID_BASE))[0].clone();
    d.set_fields(&id, &[("state", "R".into())]).unwrap();

    let err = submit::rerun_job(&d, &id, "test").unwrap_err();
    assert!(err.contains("running"), "{err}");
    assert_eq!(d.get_job(&id).unwrap().unwrap().state, JobState::R);

    let err = submit::hold_job(&d, &id, "test", true).unwrap_err();
    assert!(err.contains("hold blocked"), "{err}");
    assert_eq!(d.get_job(&id).unwrap().unwrap().state, JobState::R);

    // Release is only valid on a USER-held job.
    d.set_fields(&id, &[("state", "Q".into())]).unwrap();
    let err = submit::hold_job(&d, &id, "test", false).unwrap_err();
    assert!(err.contains("not held"), "{err}");

    submit::hold_job(&d, &id, "test", true).unwrap();
    assert_eq!(d.get_job(&id).unwrap().unwrap().state, JobState::H);
    submit::hold_job(&d, &id, "test", false).unwrap();
    assert_eq!(d.get_job(&id).unwrap().unwrap().state, JobState::Q);

    // A terminal job must not be resurrected by hold/release.
    d.set_fields(&id, &[("state", "A".into())]).unwrap();
    let err = submit::hold_job(&d, &id, "test", true).unwrap_err();
    assert!(err.contains("only waiting/held"), "{err}");
    assert_eq!(d.get_job(&id).unwrap().unwrap().state, JobState::A);
}

#[test]
fn restart_requeues_live_lease_r_and_s_jobs_without_consuming_a_retry() {
    use std::os::unix::fs::PermissionsExt;
    let d = db();
    let root = unique_root();
    let stubdir = unique_root();
    let stub = format!("{}/docker-stub", stubdir);
    std::fs::write(&stub, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut cfg = RunnerConfig::new(&root);
    cfg.runner = "docker".into();
    cfg.docker = stub;

    let id = submit(&d, &spec(VALID_BASE))[0].clone();
    d.set_fields(
        &id,
        &[
            ("state", "R".into()),
            ("attempt", "3".into()),
            ("resume_step", "1".into()),
            ("lease_expires_at", iso_now()),
        ],
    )
    .unwrap();

    let id2 = submit(&d, &spec(VALID_BASE))[0].clone();
    d.set_fields(
        &id2,
        &[
            ("state", "S".into()),
            ("attempt", "1".into()),
            ("lease_expires_at", iso_now()),
        ],
    )
    .unwrap();

    exec::recover_on_start(&d, &cfg).unwrap();

    let j = d.get_job(&id).unwrap().unwrap();
    assert_eq!(j.state, JobState::Q);
    assert_eq!(j.attempt, 4, "attempt is bumped for a fresh container name");
    assert_eq!(j.resume_step, 1, "checkpoint step is preserved");
    assert!(j.lease_expires_at.as_deref().unwrap_or("").is_empty());
    let actions: Vec<String> = d
        .audit_rows(Some("jobs"), Some(&id), None)
        .unwrap()
        .into_iter()
        .map(|r| r.action)
        .collect();
    assert!(actions.iter().any(|a| a == "transition"), "{actions:?}");

    let j = d.get_job(&id2).unwrap().unwrap();
    assert_eq!(j.state, JobState::Q);
    assert_eq!(j.attempt, 2);
}

#[test]
fn restart_archives_a_local_runner_job_to_avoid_duplicate_execution() {
    let d = db();
    let root = unique_root();
    let mut cfg = RunnerConfig::new(&root);
    cfg.runner = "local".into();
    let id = submit(&d, &spec(VALID_BASE))[0].clone();
    d.set_fields(
        &id,
        &[("state", "R".into()), ("lease_expires_at", iso_now())],
    )
    .unwrap();

    exec::recover_on_start(&d, &cfg).unwrap();
    let j = d.get_job(&id).unwrap().unwrap();
    assert_eq!(j.state, JobState::A);
    assert_eq!(j.exit_status, Some(-1));
    let details: Vec<String> = d
        .audit_rows(Some("jobs"), Some(&id), None)
        .unwrap()
        .into_iter()
        .filter(|r| r.action == "fail")
        .map(|r| r.detail)
        .collect();
    assert!(
        details.iter().any(|d| d.contains("local runner")),
        "{details:?}"
    );
}

#[test]
fn concurrent_self_dependency_waits_for_the_previous_run_not_the_newest() {
    let d = db();
    let boot = spec(r#"
apiVersion: jobque/v1
kind: Job
metadata: { name: selfprev }
spec:
  steps:
    - image: alpine
      command: ["/bin/true"]
"#);
    let boot_id = submit::submit_spec(
        &d,
        &boot,
        &SubmitOpts { definition_id: Some("selfprev"), actor: "test", ..Default::default() },
    )
    .unwrap()[0]
        .clone();
    d.set_fields(&boot_id, &[("state", "A".into()), ("exit_status", "0".into())])
        .unwrap();

    let once = spec(r#"
apiVersion: jobque/v1
kind: Job
metadata: { name: selfprev }
spec:
  dependsOn: [selfprev]
  steps:
    - image: alpine
      command: ["/bin/true"]
"#);
    let a = submit::submit_spec(
        &d,
        &once,
        &SubmitOpts { definition_id: Some("selfprev"), actor: "test", ..Default::default() },
    )
    .unwrap()[0]
        .clone();
    let b = submit::submit_spec(
        &d,
        &once,
        &SubmitOpts { definition_id: Some("selfprev"), actor: "test", ..Default::default() },
    )
    .unwrap()[0]
        .clone();

    let diag = deps::diagnose(&d).unwrap();
    assert!(diag.cycles.is_empty(), "cycles: {:?}", diag.cycles);

    let mut scheduler = Scheduler::default();
    let first = sched::dequeue_one(&d, &mut scheduler).unwrap().expect("first child is runnable");
    assert_eq!(first.job_id, a, "the older run must go first");
    assert!(
        sched::dequeue_one(&d, &mut scheduler).unwrap().is_none(),
        "the newer run must wait for the older one"
    );

    d.set_fields(&a, &[("state", "A".into()), ("exit_status", "0".into())])
        .unwrap();
    let second = sched::dequeue_one(&d, &mut scheduler).unwrap().expect("second child after the first succeeds");
    assert_eq!(second.job_id, b);
}

#[test]
fn secret_values_are_in_the_docker_environment_not_argv() {
    use std::os::unix::fs::PermissionsExt;

    let d = db();
    let root = unique_root();
    let stubdir = unique_root();
    let sec = unique_root();
    std::fs::set_permissions(&sec, std::fs::Permissions::from_mode(0o700)).unwrap();
    let secret_file = format!("{}/api_token", sec);
    std::fs::write(&secret_file, "S3CR3T-VALUE-123\n").unwrap();
    std::fs::set_permissions(&secret_file, std::fs::Permissions::from_mode(0o600)).unwrap();

    let argv_path = format!("{}/argv.txt", stubdir);
    let env_path = format!("{}/env.txt", stubdir);
    let stub = format!("{}/docker-stub", stubdir);
    std::fs::write(
        &stub,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nenv > '{}'\nexit 0\n",
            argv_path, env_path
        ),
    )
    .unwrap();
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();

    let text = r#"
apiVersion: jobque/v1
kind: Job
metadata: { name: secret-argv }
spec:
  steps:
    - image: alpine
      command: ["/bin/true"]
      secrets:
        API_TOKEN: api_token
"#;
    let id = submit(&d, &spec(text))[0].clone();
    d.set_fields(&id, &[("state", "R".into())]).unwrap();

    let mut cfg = RunnerConfig::new(&root);
    cfg.runner = "docker".into();
    cfg.docker = stub;
    cfg.secrets_dir = Some(sec);
    exec::run_job(&d, &id, &cfg).unwrap();

    let argv = std::fs::read_to_string(&argv_path).unwrap();
    assert!(
        !argv.contains("S3CR3T-VALUE-123"),
        "secret must not be in docker argv: {argv}"
    );
    assert!(argv.lines().any(|l| l == "API_TOKEN"), "argv should pass the key name: {argv}");
    let env = std::fs::read_to_string(&env_path).unwrap();
    assert!(env.contains("API_TOKEN=S3CR3T-VALUE-123"), "docker env should carry the value");
    let j = d.get_job(&id).unwrap().unwrap();
    assert_eq!(j.state, JobState::A);
    assert_eq!(j.exit_status, Some(0));
}
