//! Prometheus-format metrics written to a local file (no HTTP endpoint).
use crate::db::Db;
use crate::util::{epoch_now, home_expand, iso_to};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

pub type Result<T> = std::result::Result<T, String>;

/// Replace the metrics file atomically: exclusive private temp file in the
/// same directory (no symlink following, 0600), fsync, then rename.
fn write_atomic(path: &Path, data: &[u8]) -> Result<()> {
    let parent = path.parent().ok_or_else(|| "metrics path has no parent directory".to_string())?;
    let nonce = SystemTime::now().duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos()).unwrap_or(0);
    let tmp = parent.join(format!(".metrics.{}.{}.tmp", std::process::id(), nonce));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true).mode(0o600).custom_flags(libc::O_NOFOLLOW);
    let mut f = opts.open(&tmp).map_err(|e| e.to_string())?;
    let written = (|| -> Result<()> {
        f.write_all(data).map_err(|e| e.to_string())?;
        f.sync_all().map_err(|e| e.to_string())?;
        Ok(())
    })();
    drop(f);
    written?;
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.to_string());
    }
    // Make the rename itself durable where the filesystem allows it.
    if let Ok(dir) = std::fs::File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}

/// Render the Prometheus exposition text without touching the filesystem.
/// The HTTP `/metrics` endpoint and the optional local file share this so the
/// two views cannot drift.
pub fn render(db: &Db) -> Result<String> {
    let c = db.reader();
    let mut out = String::new();
    out.push_str("# HELP jobque_jobs Jobs by state.\n# TYPE jobque_jobs gauge\n");
    let mut st = c.prepare("SELECT state,COUNT(*) FROM jobs GROUP BY state").map_err(|e| e.to_string())?;
    let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))).map_err(|e| e.to_string())?;
    for (state, n) in rows.flatten() { out.push_str(&format!("jobque_jobs{{state=\"{}\"}} {}\n", state, n)); }
    drop(st);

    out.push_str("# HELP jobque_class_running Running jobs per class.\n# TYPE jobque_class_running gauge\n");
    let mut st = c.prepare("SELECT class, SUM(CASE WHEN state IN ('R','S') THEN 1 ELSE 0 END), SUM(CASE WHEN state IN ('Q','W') THEN 1 ELSE 0 END) FROM jobs GROUP BY class").map_err(|e| e.to_string())?;
    for r in st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?))).map_err(|e| e.to_string())?.flatten() {
        out.push_str(&format!("jobque_class_running{{class=\"{}\"}} {}\n", r.0, r.1));
        out.push_str(&format!("jobque_class_queued{{class=\"{}\"}} {}\n", r.0, r.2));
    }
    drop(st);

    out.push_str("# HELP jobque_wait_seconds_total Total queued wait seconds.\n# TYPE jobque_wait_seconds_total gauge\n");
    let mut st = c.prepare("SELECT queued_at FROM jobs WHERE state IN ('Q','W','T')").map_err(|e| e.to_string())?;
    let mut total_wait = 0i64;
    for r in st.query_map([], |r| r.get::<_, String>(0)).map_err(|e| e.to_string())?.flatten() {
        if let Some(t) = iso_to(&r) { total_wait += (epoch_now() - t).max(0); }
    }
    drop(st);
    out.push_str(&format!("jobque_wait_seconds_total {}\n", total_wait));

    out.push_str("# HELP jobque_run_seconds_total Total execution seconds.\n# TYPE jobque_run_seconds_total gauge\n");
    let mut st = c.prepare("SELECT started_at,finished_at FROM jobs WHERE started_at IS NOT NULL").map_err(|e| e.to_string())?;
    let mut total_run = 0i64;
    for r in st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))).map_err(|e| e.to_string())?.flatten() {
        if let (Some(a), Some(b)) = (iso_to(&r.0), r.1.and_then(|x| iso_to(&x))) { total_run += (b - a).max(0); }
    }
    out.push_str(&format!("jobque_run_seconds_total {}\n", total_run));
    drop(st);
    drop(c);
    out.push_str(&crate::deps::metrics_text(db));
    Ok(out)
}

pub fn write(db: &Db, path: &str) -> Result<()> {
    let p = home_expand(path);
    if let Some(parent) = std::path::Path::new(&p).parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let out = render(db)?;
    write_atomic(std::path::Path::new(&p), out.as_bytes())
}
