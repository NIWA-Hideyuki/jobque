//! Control operations shared by jobqtop's subcommands and its TUI panel.
//!
//! These used to live in the standalone `jobqctl` binary.  Keeping them in the
//! library means the CLI and the TUI run exactly the same code path, including
//! the security policy and the guarded backup/restore handling.
use std::path::Path;
use std::sync::Arc;

use crate::config::{CtlCmd, ImageOp, TopArgs};
use crate::db::Db;
use crate::model::{JobState, Trigger};
use crate::policy::{self, SecurityPolicy};
use crate::submit::{self, SubmitOpts};
use crate::util::{home_expand, iso_now, validate_id};
use crate::{deps, inspect, sched, uds, yaml};

pub fn build_policy(args: &TopArgs) -> Result<Arc<SecurityPolicy>, String> {
    SecurityPolicy::build(
        &args.allowed_image,
        args.image_allowlist.as_deref(),
        args.allow_public_ports,
        None,
        None,
        false,
        args.no_user_images,
    )
}

pub struct Ctx<'a> {
    pub db: &'a Db,
    pub catalog_dir: &'a str,
    pub root: Option<&'a str>,
    pub policy: &'a SecurityPolicy,
}

fn ctx<'a>(db: &'a Db, args: &'a TopArgs, policy: &'a SecurityPolicy) -> Ctx<'a> {
    Ctx {
        db,
        catalog_dir: &args.catalog_dir,
        root: args.allowed_root.first().map(|s| s.as_str()),
        policy,
    }
}

/// Dispatch a control subcommand. Restore runs before the live DB is opened so
/// a garbage backup can never create or modify the live database.
pub fn run(args: &TopArgs, cmd: &CtlCmd) -> Result<Vec<String>, String> {
    if args.readonly {
        match cmd {
            CtlCmd::Submit { .. }
            | CtlCmd::Backup { .. }
            | CtlCmd::Restore { .. }
            | CtlCmd::Image { op: ImageOp::Add { .. } | ImageOp::Remove { .. } } => {
                return Err("readonly: this operation changes state".into());
            }
            _ => {}
        }
    }
    if let CtlCmd::Restore { path } = cmd {
        return restore(&args.db, &args.socket, path).map(|s| vec![s]);
    }
    let db = Db::open(&args.db, 5000)?;
    if !args.readonly {
        db.init_schema()?;
    }
    let policy = build_policy(args)?;
    let c = ctx(&db, args, &policy);
    match cmd {
        CtlCmd::Submit { file, def_id, allow_dead_deps } => {
            submit(&c, file, def_id.as_deref(), *allow_dead_deps)
        }
        CtlCmd::List { state, class } => list(&db, state.as_deref(), class.as_deref()),
        CtlCmd::Explain {
            job_id: _,
            dry_run: Some(file),
        } => dry_run(&c, file),
        CtlCmd::Explain {
            job_id: Some(id),
            dry_run: None,
        } => explain(&db, id),
        CtlCmd::Explain { .. } => Err("explain needs a job id".into()),
        CtlCmd::DryRun { file } => dry_run(&c, file),
        CtlCmd::History { target, def } => history(&db, target, *def),
        CtlCmd::Backup { path } => backup(&db, path.as_deref()).map(|s| vec![s]),
        CtlCmd::Restore { .. } => unreachable!("restore is handled before opening the DB"),
        CtlCmd::Queues => queues(&db),
        CtlCmd::Deps => deps_list(&db),
        CtlCmd::Image { op } => image_op(&db, op),
    }
}

pub fn submit(c: &Ctx, file: &str, def_id: Option<&str>, allow_dead_deps: bool) -> Result<Vec<String>, String> {
    if let Some(id) = def_id {
        validate_id(id)?;
    }
    let text = std::fs::read_to_string(home_expand(file))
        .map_err(|e| format!("{}: {}", file, e))?;
    let spec = yaml::parse_with_extends(
        &text,
        def_id.unwrap_or(""),
        c.catalog_dir,
        Some(c.db),
        c.root,
    )
    .map_err(|e| e.to_string())?;
    let stem = Path::new(file)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    if def_id.is_none() {
        if let Some((target, refs)) =
            deps::referenced_definition(c.db, c.catalog_dir, &[spec.name.as_str(), stem])
        {
            return Err(format!(
                "spec.dependsOn: definition {} is referenced by {}; submit with --def-id {}",
                target,
                refs.join(", "),
                target
            ));
        }
    }
    if let Some(cycle) = deps::definition_cycle(
        c.db,
        Some(c.catalog_dir),
        def_id.or(Some(stem)),
        &spec,
    ) {
        return Err(format!("spec.dependsOn: {}", cycle));
    }
    let extra = c.db.list_allowed_images().unwrap_or_default();
    c.policy.validate_spec(&spec, &extra)?;
    let opts = SubmitOpts {
        definition_id: def_id,
        trigger: Trigger::Manual,
        schedule_run: None,
        actor: &submit::whoami(),
        sched_overlap_hold: false,
        allow_dead_deps,
    };
    let ids = submit::submit_spec(c.db, &spec, &opts)?;
    Ok(vec![format!("submitted: {}", ids.join(", "))])
}

/// List every active job that is waiting on a dependency edge, grouped by
/// reason, plus the wait-for cycles found in the current job set.
pub fn deps_list(db: &Db) -> Result<Vec<String>, String> {
    let diag = deps::diagnose(db)?;
    let mut out = Vec::new();
    if diag.waiting.is_empty() && diag.cycles.is_empty() {
        out.push("(no dependency waits or cycles)".into());
        return Ok(out);
    }
    if !diag.waiting.is_empty() {
        out.push(format!(
            "{:<18} {:<3} {:<18} {:<6} {:>7} {}",
            "JOB", "ST", "DEFINITION", "ACTION", "TIMEOUT", "REASON"
        ));
        for w in &diag.waiting {
            out.push(format!(
                "{:<18} {:<3} {:<18} {:<6} {:>7} {}",
                w.job_id,
                w.state,
                w.definition_id.as_deref().unwrap_or("-"),
                w.on_dependency_failure,
                w.dependency_timeout_seconds.unwrap_or(0),
                w.reasons.join("; ")
            ));
        }
    }
    if !diag.cycles.is_empty() {
        out.push("dependency cycles:".into());
        for cycle in &diag.cycles {
            out.push(format!("  {}", cycle.join(" -> ")));
        }
    }
    Ok(out)
}

pub fn list(db: &Db, state: Option<&str>, class: Option<&str>) -> Result<Vec<String>, String> {
    let states: Option<Vec<JobState>> =
        state.map(|s| s.split(',').filter_map(JobState::from_code).collect());
    let jobs = db.list_jobs(states.as_deref(), class)?;
    let mut out = vec![format!(
        "{:<18} {:<24} {:<10} {:<3} {:<4} {:>7} {:<6}",
        "ID", "NAME", "CLASS", "ST", "PRI", "RETRY", "OWNER"
    )];
    for j in jobs {
        out.push(format!(
            "{:<18} {:<24} {:<10} {:<3} {:<4} {:>2}/{} {:<6}",
            j.job_id, j.job_name, j.class, j.state.code(), j.priority,
            j.attempt - 1, j.retry_limit, j.owner
        ));
    }
    Ok(out)
}

pub fn explain(db: &Db, job_id: &str) -> Result<Vec<String>, String> {
    let e = sched::explain(db, job_id)?;
    let mut out = vec![
        format!("Job ID:        {}", e.job_id),
        format!("Class:         {}", e.class),
        format!("State:         {}", e.state),
        format!("Base priority: {}", e.priority),
        format!("queued_at:     {}", e.queued_at),
        format!("Wait seconds:  {}", e.wait_seconds),
        format!(
            "Aging:         +{} ({}s per step, max {})",
            e.aging,
            crate::model::IDLE_AGING_SECONDS,
            crate::model::MAX_AGING
        ),
        format!("Effective pri: {}", e.effective),
        format!("Class weight:  {}", e.weight),
        format!("max_concurrent:{} running: {}", e.max_concurrent, e.running),
    ];
    if let Some(n) = e.schedule_run {
        out.push(format!("Schedule run:  {}", n));
    }
    if let Some(n) = e.next_run_at {
        out.push(format!("Next run:      {}", n));
    }
    if e.reasons.is_empty() {
        out.push("Result:        eligible for dispatch".into());
    } else {
        for r in e.reasons {
            out.push(format!("Reason:        {}", r));
        }
    }
    Ok(out)
}

/// Validate a definition without inserting anything. Errors keep the C-style
/// `valid: no / error: ...` output so scripts can still parse it.
pub fn dry_run(c: &Ctx, file: &str) -> Result<Vec<String>, String> {
    let text = std::fs::read_to_string(home_expand(file))
        .map_err(|e| format!("valid: no\nerror: {}: {}", file, e))?;
    let spec = yaml::parse_with_extends(&text, "", c.catalog_dir, Some(c.db), c.root)
        .map_err(|e| format!("valid: no\nerror: {}", e))?;
    let extra = c.db.list_allowed_images().unwrap_or_default();
    c.policy
        .validate_spec(&spec, &extra)
        .map_err(|e| format!("valid: no\nerror: {}", e))?;
    crate::deps::validate_after(c.db, &spec.after, false)
        .map_err(|e| format!("valid: no\nerror: {}", e))?;
    let stem = Path::new(file)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    if let Some(cycle) = crate::deps::definition_cycle(
        c.db,
        Some(c.catalog_dir),
        Some(stem),
        &spec,
    ) {
        return Err(format!("valid: no\nerror: spec.dependsOn: {}", cycle));
    }
    let conn = c.db.reader();
    let queued: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM jobs WHERE class=? AND state='Q'",
            [&spec.class],
            |r| r.get(0),
        )
        .unwrap_or(0);
    Ok(vec![
        "valid: yes".into(),
        format!("class: {}", spec.class),
        format!("queued in class: {}", queued),
        "db unchanged: no INSERT was performed".into(),
    ])
}

pub fn image_op(db: &Db, op: &ImageOp) -> Result<Vec<String>, String> {
    match op {
        ImageOp::List => {
            let v = db.list_allowed_images()?;
            if v.is_empty() {
                Ok(vec!["(none; only the daemon base allowlist is active)".into()])
            } else {
                Ok(v)
            }
        }
        ImageOp::Add { image } => {
            policy::validate_allowlist_entry(image)?;
            let norm = policy::normalize_image(image);
            let added = db.add_allowed_image(&norm, &submit::whoami())?;
            Ok(vec![if added {
                format!("added: {}", norm)
            } else {
                format!("already present: {}", norm)
            }])
        }
        ImageOp::Remove { image } => {
            let norm = policy::normalize_image(image);
            let removed = db.remove_allowed_image(&norm, &submit::whoami())?;
            Ok(vec![if removed {
                format!("removed: {}", norm)
            } else {
                format!("not present: {}", norm)
            }])
        }
    }
}

pub fn history(db: &Db, target: &str, def: bool) -> Result<Vec<String>, String> {
    let rows = if def {
        inspect::definition_history(db, target)?
    } else {
        inspect::job_transitions(db, target)?
    };
    Ok(rows
        .into_iter()
        .map(|r| {
            format!(
                "{} | {} | {} | {}/{} | {}",
                r.at, r.actor, r.action, r.target_type, r.target_id, r.detail
            )
        })
        .collect())
}

pub fn queues(db: &Db) -> Result<Vec<String>, String> {
    Ok(db
        .list_queues()?
        .into_iter()
        .map(|q| {
            format!(
                "{:<10} max={:<3} weight={} {}",
                q.class,
                q.max_concurrent,
                q.weight,
                q.description.unwrap_or_default()
            )
        })
        .collect())
}

fn default_backup_path(db_path: &str) -> String {
    let path = std::path::Path::new(db_path);
    let dir = path.parent().unwrap_or_else(|| std::path::Path::new("."));
    let ts = iso_now().replace(':', "-");
    format!("{}/backups/jobque-{}.db", dir.display(), ts)
}

pub fn backup(db: &Db, path: Option<&str>) -> Result<String, String> {
    let p = path.map(|s| s.to_string()).unwrap_or_else(|| default_backup_path(&db.path));
    db.backup(&p)?;
    let expanded = home_expand(&p);
    let digest = crate::util::sha256_file(std::path::Path::new(&expanded))
        .map_err(|e| format!("backup digest: {}", e))?;
    write_sidecar(&expanded, &digest)?;
    Ok(format!("backup: {}", expanded))
}

/// Write `<backup>.sha256` atomically, mode 0600 before any content is written.
fn write_sidecar(backup: &str, digest: &str) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let sidecar = format!("{}.sha256", backup);
    let dir = std::path::Path::new(&sidecar)
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."));
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let mut opened = None;
    for seq in 0..1000u32 {
        let cand = dir.join(format!(".jqsha.{}.{}.{}", std::process::id(), now, seq));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&cand)
        {
            Ok(f) => {
                opened = Some((f, cand));
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("sidecar tmp: {}", e)),
        }
    }
    let (mut f, tmp) = opened.ok_or_else(|| "sidecar tmp: no unique name".to_string())?;
    let result = (|| -> Result<(), String> {
        writeln!(f, "{}", digest).map_err(|e| e.to_string())?;
        f.sync_all().map_err(|e| e.to_string())?;
        Ok(())
    })();
    drop(f);
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
        return result;
    }
    std::fs::rename(&tmp, &sidecar)
        .map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            format!("sidecar rename: {}", e)
        })
}

/// H5: read-only verification that `path` is a jobque DB with the three tables
/// whose counts restore compares. Verify through /proc/self/fd/N so the file
/// checked is exactly the file later copied, even if the path is swapped.
fn count_tables_fd(f: &std::fs::File) -> Option<[i64; 3]> {
    use std::os::fd::AsRawFd;
    let fd_path = format!("/proc/self/fd/{}", f.as_raw_fd());
    let conn = rusqlite::Connection::open_with_flags(
        &fd_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .ok()?;
    table_counts(&conn)
}

fn table_counts(conn: &rusqlite::Connection) -> Option<[i64; 3]> {
    let mut counts = [-1i64; 3];
    for (i, table) in ["jobs", "queues", "job_definitions"].iter().enumerate() {
        let n: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
                [*table],
                |r| r.get(0),
            )
            .ok()?;
        if n == 0 {
            return None;
        }
        counts[i] = conn
            .query_row(&format!("SELECT COUNT(*) FROM {}", table), [], |r| r.get(0))
            .ok()?;
    }
    Some(counts)
}

fn count_tables_path(path: &str) -> Option<[i64; 3]> {
    let conn = rusqlite::Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .ok()?;
    table_counts(&conn)
}

/// Read `<backup>.sha256`, refusing symlinks and malformed digests.
fn read_sidecar(sidecar: &str) -> Result<String, String> {
    use std::io::BufRead;
    use std::os::unix::fs::OpenOptionsExt;
    let m = std::fs::symlink_metadata(sidecar).map_err(|e| e.to_string())?;
    if m.file_type().is_symlink() || !m.is_file() {
        return Err(format!("checksum sidecar is not a regular file: {}", sidecar));
    }
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(sidecar)
        .map_err(|e| e.to_string())?;
    let mut line = String::new();
    std::io::BufReader::new(f)
        .read_line(&mut line)
        .map_err(|e| e.to_string())?;
    let token = line.trim().split_whitespace().next().unwrap_or("");
    if token.len() != 64 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("malformed checksum sidecar: {}", sidecar));
    }
    Ok(token.to_ascii_lowercase())
}

/// SHA-256 of the file behind `f`, read from a duplicate of that same fd.
fn digest_fd(f: &std::fs::File) -> Result<String, String> {
    use sha2::{Digest, Sha256};
    use std::io::{Read, Seek, SeekFrom};
    let mut clone = f.try_clone().map_err(|e| e.to_string())?;
    clone.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
    let mut h = Sha256::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = clone.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().iter().map(|b| format!("{:02x}", b)).collect())
}

/// H5: copy src over dst atomically: temp file in the same directory, fsync,
/// chmod 0600, fchown to the replaced DB's uid/gid, then rename.
fn copy_file_preserve(src_file: &std::fs::File, dst: &str) -> Result<(), String> {
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};

    let smeta = src_file.metadata().map_err(|e| format!("stat backup fd: {}", e))?;
    let (uid, gid) = match std::fs::symlink_metadata(dst) {
        Ok(m) => (m.uid(), m.gid()),
        Err(_) => (smeta.uid(), smeta.gid()),
    };
    let dstp = std::path::Path::new(dst);
    let dir = dstp
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true).mode(0o700);
    builder.create(dir).map_err(|e| format!("mkdir {}: {}", dir.display(), e))?;

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let mut out = None;
    let mut tmp_path = None;
    for seq in 0..1000u32 {
        let cand = dir.join(format!(".jqrestore.{}.{}.{}", std::process::id(), now, seq));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&cand)
        {
            Ok(f) => {
                out = Some(f);
                tmp_path = Some(cand);
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("mkstemp: {}", e)),
        }
    }
    let mut out = out.ok_or_else(|| "mkstemp: no unique name".to_string())?;
    let tmp_path = tmp_path.unwrap();
    let cleanup = |p: &std::path::Path| {
        let _ = std::fs::remove_file(p);
    };

    let mut input = src_file;
    input
        .seek(SeekFrom::Start(0))
        .map_err(|e| {
            cleanup(&tmp_path);
            format!("seek backup: {}", e)
        })?;
    let mut buf = [0u8; 65536];
    loop {
        let n = input.read(&mut buf).map_err(|e| {
            cleanup(&tmp_path);
            format!("read backup: {}", e)
        })?;
        if n == 0 {
            break;
        }
        out.write_all(&buf[..n]).map_err(|e| {
            cleanup(&tmp_path);
            format!("write {}: {}", tmp_path.display(), e)
        })?;
    }
    out.sync_all().map_err(|e| {
        cleanup(&tmp_path);
        format!("fsync {}: {}", tmp_path.display(), e)
    })?;
    if unsafe { libc::fchmod(out.as_raw_fd(), 0o600) } != 0 {
        let e = std::io::Error::last_os_error();
        cleanup(&tmp_path);
        return Err(format!("fchmod {}: {}", tmp_path.display(), e));
    }
    let rc = unsafe { libc::fchown(out.as_raw_fd(), uid, gid) };
    if rc != 0 {
        let e = std::io::Error::last_os_error();
        cleanup(&tmp_path);
        return Err(format!("fchown {}: {}", tmp_path.display(), e));
    }
    drop(out);
    std::fs::rename(&tmp_path, dst).map_err(|e| {
        cleanup(&tmp_path);
        format!("rename {} -> {}: {}", tmp_path.display(), dst, e)
    })?;
    Ok(())
}

/// H5: safe restore. Never opens the live DB before the backup is verified.
pub fn restore(db_path: &str, socket_path: &str, path: &str) -> Result<String, String> {
    use std::os::unix::fs::OpenOptionsExt;
    let src = home_expand(path);
    // Only an exact "OK running" reply means jobqd owns the socket.
    if let Ok(reply) = uds::send(socket_path, "STATUS") {
        if reply == "OK running" {
            return Err(
                "restore: jobqd is running; stop it (systemctl --user stop jobqd) first".into(),
            );
        }
    }
    let src_file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&src)
        .map_err(|e| format!("restore: open {}: {}", src, e))?;
    match src_file.metadata() {
        Ok(m) if m.is_file() => {}
        _ => return Err(format!("restore: not a regular file: {}", src)),
    };
    let before = count_tables_fd(&src_file)
        .ok_or_else(|| format!("restore: backup is not a readable jobque DB: {}", src))?;
    let sidecar = format!("{}.sha256", src);
    let expected = read_sidecar(&sidecar).map_err(|e| {
        if e.contains("No such file") {
            format!(
                "restore: missing checksum sidecar {}; create backups with `jobqtop backup`",
                sidecar
            )
        } else {
            format!("restore: {}", e)
        }
    })?;
    let actual = digest_fd(&src_file).map_err(|e| format!("restore: checksum failed: {}", e))?;
    if actual != expected {
        return Err(format!(
            "restore: SHA-256 mismatch for {} (expected {}, got {}); backup may be corrupted or tampered with",
            src, expected, actual
        ));
    }
    let dst = home_expand(db_path);
    copy_file_preserve(&src_file, &dst).map_err(|e| format!("restore: {}", e))?;
    // The replaced database must not inherit a WAL/SHM/journal left behind by
    // the previous one (a crashed jobqd leaves them).  SQLite would replay
    // those frames into the restored file on the next open, resurrecting data
    // that was written after the backup and potentially corrupting pages.
    for suffix in ["-wal", "-shm", "-journal"] {
        let side = format!("{}{}", dst, suffix);
        match std::fs::remove_file(&side) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(format!(
                    "restore: remove stale {}: {}",
                    side, e
                ))
            }
        }
    }
    let after = count_tables_path(&dst).unwrap_or([-1, -1, -1]);
    // The count query opens the restored DB read-only; SQLite may create empty
    // -wal/-shm sidecars for a WAL-mode header.  Remove them again so the
    // restored directory contains only the database file (a later daemon start
    // will recreate them as needed).
    for suffix in ["-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{}", dst, suffix));
    }
    if before != after {
        return Err(format!(
            "restore: verification failed (jobs {}/{} queues {}/{} defs {}/{})",
            before[0], after[0], before[1], after[1], before[2], after[2]
        ));
    }
    Ok(format!(
        "restore: OK - jobs={} queues={} job_definitions={} (sha256={})",
        after[0],
        after[1],
        after[2],
        &actual[..12]
    ))
}
