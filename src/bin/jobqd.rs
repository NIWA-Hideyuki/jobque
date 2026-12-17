//! jobqd - local scheduler/worker daemon with periodic submit and UDS control.
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use clap::Parser;
use jobque_core::config::DaemonArgs;
use jobque_core::db::Db;
use jobque_core::exec::{self, RunnerConfig};
use jobque_core::model::JobState;
use jobque_core::util::{epoch_now, iso_now, iso_to};
use jobque_core::{catalog, deps, http, metrics, sched, uds};

fn main() {
    let args = DaemonArgs::parse();
    if !(0.2..=60.0).contains(&args.poll_interval) {
        eprintln!("jobqd: --poll-interval must be between 0.2 and 60");
        std::process::exit(2);
    }
    if args.allowed_root.is_empty() {
        eprintln!("jobqd: --allowed-root is required (scratch lives under it)");
        std::process::exit(2);
    }
    let db = match Db::open(&args.db, args.busy_timeout) { Ok(d) => Arc::new(d), Err(e) => die(&e) };
    if let Err(e) = db.init_schema() { die(&e); }
    if std::env::var("JOBQUE_SKIP_UID_CHECK").is_err() {
        use std::os::unix::fs::MetadataExt;
        let owner = std::fs::metadata(&db.path).map(|m| m.uid()).unwrap_or(u32::MAX);
        if owner != unsafe { libc::getuid() } { die("DB owner UID does not match real UID"); }
    }
    let root = args.allowed_root[0].clone();
    let runner = std::env::var("JOBQUE_RUNNER").unwrap_or_else(|_| "docker".into());
    if runner == "local" && !args.allow_local_runner {
        die("runner='local' requires --allow-local-runner");
    }
    if unsafe { libc::getuid() } == 0 && !args.allow_root {
        die("jobqd refuses to run as root; use a non-privileged user or --allow-root");
    }
    let policy = match jobque_core::policy::SecurityPolicy::build(
        &args.allowed_image, args.image_allowlist.as_deref(), args.allow_public_ports,
        args.container_uid, args.container_gid, args.allow_root,
        args.no_user_images,
    ) { Ok(p) => p, Err(e) => die(&e) };
    let notify_on: Vec<String> = args
        .notify_on
        .split(',')
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    for ev in &notify_on {
        if !matches!(ev.as_str(), "success" | "failure" | "dependency" | "stuck") {
            die(&format!(
                "--notify-on must be success,failure,dependency,stuck (got {})",
                ev
            ));
        }
    }
    let cfg = Arc::new(RunnerConfig {
        allowed_root: root.clone(), poll_ms: (args.poll_interval * 1000.0 / 4.0).max(50.0) as u64,
        runner,
        docker: std::env::var("JOBQUE_DOCKER").unwrap_or_else(|_| "docker".into()),
        audit_days: args.audit_days,
        lease_seconds: jobque_core::model::LEASE_SECONDS,
        lease_refresh_seconds: jobque_core::model::LEASE_REFRESH_SECONDS,
        allow_local: args.allow_local_runner,
        policy: policy.clone(),
        notify_webhook: args.notify_webhook.clone(),
        notify_email: args.notify_email.clone(),
        notify_on,
        secrets_dir: args.secrets_dir.clone(),
    });
    if let Err(e) = exec::create_dirs_secure(std::path::Path::new(&format!("{}/.jobque/scratch", root))) { die(&format!("allowed-root: {}", e)); }

    if let Err(e) = exec::recover_on_start(&db, &cfg) { die(&format!("recovery: {}", e)); }
    if let Err(e) = catalog::ensure_catalog(&args.catalog_dir) { die(&format!("catalog: {}", e)); }
    if let Err(e) = catalog::rescan(&db, &args.catalog_dir, Some(&root)) { die(&format!("catalog rescan: {}", e)); }

    let drain = Arc::new(AtomicBool::new(false));
    let wake = Arc::new(AtomicBool::new(false));
    let workers = Arc::new(AtomicUsize::new(0));

    // signals
    let sig_drain = drain.clone();
    let mut signals = match signal_hook::iterator::Signals::new([libc::SIGTERM, libc::SIGINT]) { Ok(s) => s, Err(e) => die(&e.to_string()) };
    std::thread::spawn(move || { for _ in signals.forever() { sig_drain.store(true, Ordering::SeqCst); } });

    // UDS server
    let uds_ctx = Arc::new(uds::UdsCtx {
        db: db.clone(), cfg: (*cfg).clone(), socket_path: args.socket.clone(),
        admin_uids: args.admin_uid.clone(), wake: wake.clone(), drain: drain.clone(),
    });
    let uds_db = db.clone();
    std::thread::spawn(move || {
        if let Err(e) = uds::serve(uds_ctx) { eprintln!("jobqd: UDS server: {}", e); }
        let _ = uds_db;
    });

    // Optional HTTP API. It shares the DB and the security policy with the
    // UDS path but uses bearer tokens and roles instead of SO_PEERCRED.
    if let Some(listen) = args.http_listen.clone() {
        let token_file = match args.api_token_file.clone() {
            Some(p) if !p.is_empty() => p,
            _ => die("--http-listen requires --api-token-file"),
        };
        if let Err(e) = http::validate_token_file(&token_file) { die(&e); }
        let http_ctx = Arc::new(http::HttpCtx {
            db: db.clone(),
            cfg: (*cfg).clone(),
            token_file,
            catalog_dir: args.catalog_dir.clone(),
            root: root.clone(),
            policy: policy.clone(),
            wake: wake.clone(),
        });
        let allow_public = args.allow_public_api;
        std::thread::spawn(move || {
            if let Err(e) = http::serve(&listen, allow_public, http_ctx) {
                eprintln!("jobqd: HTTP server: {}", e);
            }
        });
    }
    sd_notify("READY=1\nSTATUS=running");
    let _ = db.meta_set("daemon_status", "running");

    // The queued-job cap is enforced at submission, where the array size is
    // known; storing it in meta lets CLI/TUI/API submissions share one policy.
    let _ = db.meta_set("max_active_per_owner", &args.max_active_per_owner.to_string());
    let mut scheduler = sched::Scheduler {
        persist: args.persist_cursor,
        max_running_per_owner: args.max_running_per_owner,
        ..Default::default()
    };
    if args.persist_cursor {
        if let Some(v) = db.meta_get("wrr_cursor").and_then(|s| s.parse::<usize>().ok()) { scheduler.cursor = v; }
        if let Some(v) = db.meta_get("wrr_credit").and_then(|s| s.parse::<i64>().ok()) { scheduler.credit = v; }
        if let Some(v) = db.meta_get("wrr_credit_cls") { scheduler.credit_cls = v; }
    }
    let poll = Duration::from_secs_f64(args.poll_interval);
    let dep_scan = Duration::from_secs_f64(args.dep_scan_interval);
    let mut last_metrics = Instant::now();
    let mut last_dep_scan = Instant::now();
    // M17: audit retention runs once at startup and then at least daily.
    if let Err(e) = db.audit_retention(args.audit_days) { eprintln!("jobqd: audit retention: {}", e); }
    let mut last_retention = Instant::now();
    if let Err(e) = metrics::write(&db, &args.metrics) { eprintln!("jobqd: metrics: {}", e); }
    while !drain.load(Ordering::SeqCst) {
        let tick = Instant::now();
        if let Err(e) = tick_transitions(&db) { eprintln!("jobqd: transitions: {}", e); }
        if let Err(e) = catalog::periodic_scan(&db, &args.catalog_dir, &root) { eprintln!("jobqd: periodic: {}", e); }
        match sched::dequeue_one(&db, &mut scheduler) {
            Ok(Some(job)) => {
                let db2 = db.clone(); let cfg2 = cfg.clone(); let w = workers.clone();
                w.fetch_add(1, Ordering::SeqCst);
                std::thread::spawn(move || {
                    if let Err(e) = exec::run_job(&db2, &job.job_id, &cfg2) { eprintln!("jobqd: job {}: {}", job.job_id, e); }
                    w.fetch_sub(1, Ordering::SeqCst);
                });
            }
            Ok(None) => {}
            Err(e) => eprintln!("jobqd: dequeue: {}", e),
        }
        if args.persist_cursor {
            let _ = db.meta_set("wrr_cursor", &scheduler.cursor.to_string());
            let _ = db.meta_set("wrr_credit", &scheduler.credit.to_string());
            let _ = db.meta_set("wrr_credit_cls", &scheduler.credit_cls);
        }
        if last_retention.elapsed() >= Duration::from_secs(86400) {
            if let Err(e) = db.audit_retention(args.audit_days) { eprintln!("jobqd: audit retention: {}", e); }
            last_retention = Instant::now();
        }
        if last_dep_scan.elapsed() >= dep_scan {
            if let Err(e) = deps::scan(
                &db,
                &cfg,
                args.dep_grace_seconds,
                !args.no_dep_auto_fail,
            ) {
                eprintln!("jobqd: dependency scan: {}", e);
            }
            last_dep_scan = Instant::now();
        }
        if last_metrics.elapsed() >= Duration::from_secs(5) {
            if let Err(e) = metrics::write(&db, &args.metrics) { eprintln!("jobqd: metrics: {}", e); }
            let _ = db.meta_set("daemon_heartbeat", &iso_now());
            last_metrics = Instant::now();
        }
        if wake.swap(false, Ordering::SeqCst) { continue; }
        let elapsed = tick.elapsed();
        if elapsed < poll { std::thread::sleep(poll - elapsed); }
    }

    // drain
    let _ = db.meta_set("daemon_status", "draining");
    sd_notify("STOPPING=1\nSTATUS=draining");
    let deadline = Instant::now() + Duration::from_secs(args.drain_timeout.max(0) as u64);
    while workers.load(Ordering::SeqCst) > 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    if workers.load(Ordering::SeqCst) > 0 {
        eprintln!("jobqd: drain timeout, stopping running containers");
        let jobs = db.list_jobs(Some(&[JobState::R, JobState::S]), None).unwrap_or_default();
        for j in jobs { if let Some(c) = j.container_id { let _ = exec::container_stop(&cfg, &c); } }
        std::thread::sleep(Duration::from_millis(500));
    }
    let _ = std::fs::remove_file(jobque_core::util::home_expand(&args.socket));
    sd_notify("STOPPED=1");
}

fn tick_transitions(db: &Db) -> Result<(), String> {
    // Parse the timestamp instead of comparing text: executionTime may carry
    // an RFC3339 offset (+09:00), which sorts completely differently from the
    // UTC `iso_now()` string.  The old SQL comparison promoted a future
    // +09:00 job hours late (and an offset past the UTC clock usually early,
    // though queued_jobs then filtered it out).
    let now_epoch = epoch_now();
    let now = iso_now();
    let jobs = db.list_jobs(Some(&[JobState::W, JobState::T]), None)?;
    for j in jobs {
        let due = j
            .execution_time
            .as_deref()
            .and_then(iso_to)
            .map(|t| t <= now_epoch)
            .unwrap_or(false);
        if due {
            db.set_fields(
                &j.job_id,
                &[("state", "Q".into()), ("queued_at", now.clone())],
            )?;
        }
    }
    Ok(())
}

fn sd_notify(state: &str) {
    if let Ok(path) = std::env::var("NOTIFY_SOCKET") {
        if let Ok(sock) = std::os::unix::net::UnixDatagram::unbound() {
            let _ = sock.send_to(state.as_bytes(), path);
        }
    }
}

fn die(msg: &str) -> ! { eprintln!("jobqd: {}", msg); std::process::exit(1); }
