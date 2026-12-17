//! YAML definition catalog (files are the source of truth) and periodic submit.

use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use crate::db::Db;
use crate::model::*;
use crate::submit::{self, SubmitOpts};
use crate::util::{epoch_now, file_mtime, iso_from, iso_now, iso_to, sha256_hex, tz_name_or_local};
use crate::{schedule as sched, yaml};

pub type Result<T> = std::result::Result<T, String>;

/// Definitions larger than this are refused before they are parsed.
pub const MAX_DEF_BYTES: u64 = 1024 * 1024;

/// Read a file only after checking its size, so an oversized definition can
/// never be loaded into memory or handed to the YAML parser.
pub fn read_bounded(path: &str, max: u64) -> Result<String> {
    let p = PathBuf::from(crate::util::home_expand(path));
    let meta = std::fs::metadata(&p).map_err(|e| format!("stat {}: {}", p.display(), e))?;
    if !meta.file_type().is_file() { return Err(format!("not a regular file: {}", p.display())); }
    if meta.len() > max { return Err(format!("file too large: {} bytes (limit {})", meta.len(), max)); }
    let f = std::fs::File::open(&p).map_err(|e| format!("open {}: {}", p.display(), e))?;
    let mut buf = Vec::with_capacity(meta.len() as usize + 1);
    f.take(max.saturating_add(1)).read_to_end(&mut buf).map_err(|e| e.to_string())?;
    if buf.len() as u64 > max { return Err(format!("file too large: {}", p.display())); }
    String::from_utf8(buf).map_err(|e| format!("invalid UTF-8 in {}: {}", p.display(), e))
}

/// Resolve `<catalog_dir>/<def_id>.<ext>` so it can never escape the catalog.
/// The id is validated, both the catalog dir and the joined path are
/// canonicalized, and symlink components under the catalog dir are refused.
fn safe_def_path(catalog_dir: &str, def_id: &str, ext: &str) -> Result<PathBuf> {
    crate::util::validate_id(def_id)?;
    let dir = PathBuf::from(crate::util::home_expand(catalog_dir));
    let dir_canon = dir.canonicalize().map_err(|e| format!("catalog dir {}: {}", dir.display(), e))?;
    let rel = format!("{}.{}", def_id, ext);
    let joined = dir.join(&rel);
    // Walk every component under the catalog dir: a symlink there could
    // redirect a write/delete outside the catalog despite a safe lexical path.
    let mut cur = dir_canon.clone();
    for c in Path::new(&rel).components() {
        cur.push(c);
        if let Ok(meta) = std::fs::symlink_metadata(&cur) {
            if meta.file_type().is_symlink() {
                return Err(format!("symlink not allowed: {}", cur.display()));
            }
        }
    }
    match joined.canonicalize() {
        Ok(canon) => {
            if !canon.starts_with(&dir_canon) || canon.parent() != Some(dir_canon.as_path()) {
                return Err(format!("definition path escapes catalog dir: {}", joined.display()));
            }
            Ok(canon)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // New file: its parent must canonicalize to the catalog dir itself.
            let parent = joined.parent().ok_or_else(|| "invalid definition path".to_string())?;
            let parent_canon = parent.canonicalize().map_err(|e| e.to_string())?;
            if parent_canon != dir_canon {
                return Err(format!("definition path escapes catalog dir: {}", joined.display()));
            }
            Ok(joined)
        }
        Err(e) => Err(format!("canonicalize {}: {}", joined.display(), e)),
    }
}

/// Write via an exclusive private temp file in the same directory, then rename.
fn write_def_atomic(path: &Path, data: &str) -> Result<()> {
    let parent = path.parent().ok_or_else(|| "no catalog directory".to_string())?;
    let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("definition");
    let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos()).unwrap_or(0);
    let tmp = parent.join(format!(".{}.tmp.{}.{}", name, std::process::id(), nonce));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true).mode(0o600).custom_flags(libc::O_NOFOLLOW);
    let mut f = opts.open(&tmp).map_err(|e| e.to_string())?;
    let written = (|| -> Result<()> {
        f.write_all(data.as_bytes()).map_err(|e| e.to_string())?;
        f.sync_all().map_err(|e| e.to_string())?;
        Ok(())
    })();
    drop(f);
    written?;
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.to_string());
    }
    Ok(())
}

pub(crate) fn def_files(dir: &str) -> Vec<(String, PathBuf)> {
    let base = PathBuf::from(crate::util::home_expand(dir));
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&base) {
        for e in rd.flatten() {
            let p = e.path();
            // Never follow a symlink out of the catalog dir.
            let meta = match std::fs::symlink_metadata(&p) { Ok(m) => m, Err(_) => continue };
            if meta.file_type().is_symlink() || !meta.file_type().is_file() { continue; }
            let ext = p.extension().and_then(|s| s.to_str()).unwrap_or("");
            if ext != "yaml" && ext != "yml" { continue; }
            let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("").to_string();
            if crate::util::validate_id(&stem).is_err() {
                crate::jlog!("skipping catalog entry with invalid id: {}", stem);
                continue;
            }
            if !stem.is_empty() { out.push((stem, p)); }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// Scan the catalog directory and reconcile job_definitions + schedules.
pub fn rescan(db: &Db, catalog_dir: &str, allowed_root: Option<&str>) -> Result<()> {
    let files = def_files(catalog_dir);
    let seen: std::collections::HashSet<String> = files.iter().map(|(id, _)| id.clone()).collect();
    for (def_id, path) in files {
        let text = match read_bounded(&path.to_string_lossy(), MAX_DEF_BYTES) {
            Ok(t) => t,
            Err(e) => { crate::jlog!("read {}: {}", def_id, e); continue; }
        };
        let hash = sha256_hex(&text);
        let existing = db.get_definition(&def_id)?;
        if existing.as_ref().map(|d| d.source_hash == hash).unwrap_or(false) { continue; }
        let spec = match yaml::parse_with_extends(&text, &def_id, catalog_dir, Some(db), allowed_root) {
            Ok(s) => s,
            Err(e) => {
                let now = iso_now();
                let d = JobDefinition {
                    def_id: def_id.clone(), path: path.to_string_lossy().to_string(), source_hash: hash.clone(),
                    source: text.clone(), valid: false, validation_error: Some(e.to_string()),
                    created_at: existing.as_ref().map(|x| x.created_at.clone()).unwrap_or_else(|| now.clone()),
                    updated_at: iso_from(file_mtime(&path.to_string_lossy())), last_submitted_at: existing.and_then(|x| x.last_submitted_at),
                };
                db.upsert_definition(&d)?;
                db.insert_revision(&def_id, &hash, &text, false, Some(&e.to_string()))?;
                continue;
            }
        };
        let now = iso_now();
        let d = JobDefinition {
            def_id: def_id.clone(), path: path.to_string_lossy().to_string(), source_hash: hash.clone(),
            source: text.clone(), valid: true, validation_error: None,
            created_at: existing.as_ref().map(|x| x.created_at.clone()).unwrap_or_else(|| now.clone()),
            updated_at: iso_from(file_mtime(&path.to_string_lossy())),
            last_submitted_at: existing.and_then(|x| x.last_submitted_at),
        };
        db.upsert_definition(&d)?;
        db.insert_revision(&def_id, &hash, &text, true, None)?;
        sync_schedule(db, &def_id, &spec, &d.created_at, true)?;
    }
    // Definitions whose file was removed externally.
    for d in db.list_definitions()? {
        if !seen.contains(&d.def_id) {
            db.delete_definition(&d.def_id)?;
            crate::jlog!("definition {} removed (file disappeared)", d.def_id);
        }
    }
    Ok(())
}

/// Create/update the schedules row for a definition. Runtime state
/// (`enabled`, `status`, counters) belongs to the daemon and is never
/// overwritten by a YAML rescan; the YAML `enabled` value is applied only
/// when the schedule row is first created (M20).
pub fn sync_schedule(db: &Db, def_id: &str, spec: &JobSpec, created_at: &str, _initial: bool) -> Result<()> {
    let existing = db.get_schedule(def_id)?;
    match &spec.schedule {
        None => { db.delete_schedule(def_id)?; Ok(()) }
        Some(ss) => {
            let (enabled, status, run_count, fired_count, last_run_at) = match &existing {
                Some(s) => (s.enabled, s.status.clone(), s.run_count, s.fired_count, s.last_run_at.clone()),
                None => (ss.enabled, "active".to_string(), 0, 0, None),
            };
            let tz = tz_name_or_local(&ss.timezone);
            let anchor = ss.start_on.clone().unwrap_or_else(|| date_in_tz(created_at, &tz));
            let next = sched::first_next(ss, &anchor, epoch_now())?
                .map(iso_from).unwrap_or_else(|| iso_now());
            let s = Schedule {
                // `enabled` and `status` come from the existing row (runtime
                // state); a fresh row takes the YAML value and starts active.
                def_id: def_id.to_string(), enabled,
                status, timezone: tz, freq: ss.freq, interval: ss.interval,
                time_of_day: ss.time.clone(), byweekday: ss.byweekday.clone(), bymonthday: ss.bymonthday.clone(),
                start_on: ss.start_on.clone(), end_on: ss.end_on.clone(), max_runs: ss.max_runs,
                overlap: ss.overlap, catch_up: ss.catch_up, run_count, fired_count,
                next_run_at: next, last_run_at, updated_at: iso_now(),
            };
            db.upsert_schedule(&s)
        }
    }
}

fn date_in_tz(utc_iso: &str, tz: &str) -> String {
    if let Some(ts) = iso_to(utc_iso) {
        if let Some((y, m, d, _, _, _)) = crate::util::local_parts_in_tz(ts, tz) {
            return format!("{:04}-{:02}-{:02}", y, m, d);
        }
    }
    utc_iso.chars().take(10).collect()
}

/// Atomically save a definition file, then revalidate and sync.
pub fn save_definition(db: &Db, catalog_dir: &str, def_id: &str, text: &str, allowed_root: Option<&str>) -> Result<()> {
    // Only the catalog directory itself is created; the validated id below
    // guarantees the definition file has no parent directories to create.
    let dir = crate::util::home_expand(catalog_dir);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    let path = safe_def_path(catalog_dir, def_id, "yaml")?;
    write_def_atomic(&path, text)?;
    let text = read_bounded(&path.to_string_lossy(), MAX_DEF_BYTES)?;
    let hash = sha256_hex(&text);
    let spec = yaml::parse_with_extends(&text, def_id, catalog_dir, Some(db), allowed_root)
        .map_err(|e| e.to_string())?;
    let existing = db.get_definition(def_id)?;
    let now = iso_now();
    let d = JobDefinition {
        def_id: def_id.to_string(), path: path.to_string_lossy().to_string(), source_hash: hash.clone(), source: text.clone(),
        valid: true, validation_error: None,
        created_at: existing.as_ref().map(|x| x.created_at.clone()).unwrap_or_else(|| now.clone()),
        updated_at: now.clone(), last_submitted_at: existing.and_then(|x| x.last_submitted_at),
    };
    db.upsert_definition(&d)?;
    db.insert_revision(def_id, &hash, &text, true, None)?;
    sync_schedule(db, def_id, &spec, &d.created_at, false)?;
    Ok(())
}

pub fn delete_definition(db: &Db, catalog_dir: &str, def_id: &str) -> Result<()> {
    // Validate before touching either the filesystem or the DB.
    crate::util::validate_id(def_id)?;
    if Path::new(&crate::util::home_expand(catalog_dir)).is_dir() {
        for ext in ["yaml", "yml"] {
            let p = safe_def_path(catalog_dir, def_id, ext)?;
            let _ = std::fs::remove_file(p);
        }
    }
    db.delete_definition(def_id)?;
    db.audit("user", "delete_definition", "job_definitions", def_id, "{}")?;
    Ok(())
}

/// Pause/resume a schedule (the catalog `p` key).
pub fn toggle_schedule(db: &Db, def_id: &str) -> Result<()> {
    let mut s = db.get_schedule(def_id)?.ok_or_else(|| format!("no schedule for {}", def_id))?;
    if s.status == "completed" { return Err("completed schedule cannot be resumed".into()); }
    if s.enabled {
        s.enabled = false; s.status = "paused".into();
    } else {
        s.enabled = true; s.status = "active".into();
        if let Some(next) = sched::next_from_schedule(&s, epoch_now(), &date_in_tz(&iso_now(), &s.timezone))? {
            s.next_run_at = iso_from(next);
        }
    }
    s.updated_at = iso_now();
    db.upsert_schedule(&s)?;
    Ok(())
}

/// Scan due schedules, re-read each YAML, and fire according to overlap policy.
pub fn periodic_scan(db: &Db, catalog_dir: &str, allowed_root: &str) -> Result<()> {
    let now = iso_now();
    let due = db.due_schedules(&now)?;
    for s in due {
        // Re-read and revalidate the source YAML on every firing.
        let d = match db.get_definition(&s.def_id)? { Some(d) => d, None => continue };
        let text = match read_bounded(&d.path, MAX_DEF_BYTES) {
            Ok(t) => t,
            Err(_) => { db.delete_definition(&s.def_id)?; continue; }
        };
        let spec = match yaml::parse_with_extends(&text, &s.def_id, catalog_dir, Some(db), Some(allowed_root)) {
            Ok(v) => v,
            Err(e) => {
                crate::jlog!("schedule {} invalid: {}", s.def_id, e);
                sync_schedule(db, &s.def_id, &JobSpec { schedule: Some(spec_from_schedule(&s)), ..Default::default() }, &d.created_at, false)?;
                continue;
            }
        };
        // Detect a changed schedule definition; resync and defer firing.
        if let Some(ss) = &spec.schedule {
            let mismatch = ss.freq != s.freq || ss.interval != s.interval || ss.time != s.time_of_day
                || ss.overlap != s.overlap || ss.catch_up != s.catch_up;
            if mismatch {
                sync_schedule(db, &s.def_id, &spec, &d.created_at, false)?;
                continue;
            }
        } else {
            db.delete_schedule(&s.def_id)?;
            continue;
        }

        let has_overlap = {
            let c = db.reader();
            let mut st = c.prepare("SELECT state,COALESCE(hold_types,'[]') FROM jobs WHERE definition_id=? AND state IN ('Q','W','R','S','H')").map_err(|e| e.to_string())?;
            let rows = st.query_map([&s.def_id], |r| {
                let holds: String = r.get(1)?;
                let v: Vec<String> = serde_json::from_str(&holds).unwrap_or_default();
                Ok(!v.iter().any(|h| h == "SCHED_OVERLAP"))
            }).map_err(|e| e.to_string())?;
            let flags: Vec<bool> = rows.collect::<std::result::Result<Vec<_>, _>>().map_err(|e| e.to_string())?;
            flags.into_iter().any(|x| x)
        };
        let has_pending_hold = {
            let c = db.reader();
            c.query_row("SELECT 1 FROM jobs WHERE definition_id=? AND state='H' AND hold_types LIKE '%SCHED_OVERLAP%' LIMIT 1", [&s.def_id], |_| Ok(())).is_ok()
        };

        let mut submit_job = true;
        let mut forced_hold = false;
        if has_overlap {
            match s.overlap {
                Overlap::Skip => submit_job = false,
                Overlap::Queue => { if has_pending_hold { submit_job = false; } else { forced_hold = true; } }
                Overlap::Allow => {}
            }
        }

        let mut ran = submit_job;
        if submit_job {
            let run_no = s.run_count + 1;
            let opts = SubmitOpts {
                definition_id: Some(&s.def_id), trigger: Trigger::Schedule, schedule_run: Some(run_no),
                actor: "schedule", sched_overlap_hold: forced_hold,
                allow_dead_deps: false,
            };
            // A quota/validation failure for one definition must not turn
            // every scan into a retry storm: log it, consume this occurrence
            // (next_run_at advances below), and keep the other schedules
            // firing.
            match submit::submit_spec(db, &spec, &opts) {
                Ok(_) => db.set_definition_submitted(&s.def_id, &iso_now())?,
                Err(e) => {
                    crate::jlog!("schedule {} submit failed: {}", s.def_id, e);
                    ran = false;
                }
            }
        }

        let anchor = s.start_on.clone().unwrap_or_else(|| date_in_tz(&d.created_at, &s.timezone));
        let mut next = sched::next_from_schedule(&s, iso_to(&s.next_run_at).unwrap_or(epoch_now()), &anchor)?
            .unwrap_or_else(|| epoch_now() + 1);
        if !s.catch_up {
            // Skip missed occurrences: advance to the first future slot.
            let mut guard = 0;
            while next <= epoch_now() && guard < 10000 {
                if let Some(n) = sched::next_from_schedule(&s, next, &anchor)? { next = n; } else { break; }
                guard += 1;
            }
        }
        let fired = s.fired_count + 1;
        db.tx(|c| {
            crate::db::upsert_schedule_tx(c, &Schedule { next_run_at: iso_from(next), fired_count: fired,
                run_count: s.run_count + if ran { 1 } else { 0 }, last_run_at: if ran { Some(iso_now()) } else { s.last_run_at.clone() },
                updated_at: iso_now(), ..s.clone() })?;
            submit::maybe_complete_schedule(c, &s.def_id)?;
            Ok(())
        })?;
        db.audit("schedule", "fire", "schedules", &s.def_id,
            &serde_json::json!({"fired": fired, "ran": ran, "next": iso_from(next)}).to_string())?;
    }
    // Release SCHED_OVERLAP holds once the blocking job is gone.
    let c = db.reader();
    let holds: Vec<(String, String)> = {
        let mut st = c.prepare("SELECT job_id,definition_id FROM jobs WHERE state='H' AND hold_types LIKE '%SCHED_OVERLAP%'").map_err(|e| e.to_string())?;
        let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).map_err(|e| e.to_string())?;
        rows.collect::<std::result::Result<Vec<_>, _>>().map_err(|e| e.to_string())?
    };
    drop(c);
    for (job_id, def_id) in holds {
        let active = {
            let c = db.reader();
            let n: i64 = c.query_row("SELECT COUNT(*) FROM jobs WHERE definition_id=? AND job_id<>? AND state IN ('Q','W','R','S','H') AND hold_types NOT LIKE '%SCHED_OVERLAP%'",
                rusqlite::params![def_id, job_id], |r| r.get(0)).unwrap_or(0);
            n
        };
        if active == 0 {
            let _ = db.set_fields(&job_id, &[("state", "Q".into()), ("hold_types", "[]".into()), ("queued_at", iso_now())]);
        }
    }
    Ok(())
}

/// Build a minimal ScheduleSpec from a stored row (used when source is invalid).
fn spec_from_schedule(s: &Schedule) -> ScheduleSpec {
    ScheduleSpec {
        enabled: s.enabled, timezone: s.timezone.clone(), freq: s.freq, interval: s.interval,
        time: s.time_of_day.clone(), byweekday: s.byweekday.clone(), bymonthday: s.bymonthday.clone(),
        start_on: s.start_on.clone(), end_on: s.end_on.clone(), max_runs: s.max_runs,
        overlap: s.overlap, catch_up: s.catch_up,
    }
}

/// Ensure the catalog directory exists with 0700 permissions.
pub fn ensure_catalog(dir: &str) -> Result<()> {
    let p = crate::util::home_expand(dir);
    crate::util::ensure_dir(&p, 0o700).map_err(|e| e.to_string())
}
