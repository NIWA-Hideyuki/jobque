//! Read-only views over job logs and the audit trail.
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::TcpStream;
use std::time::Duration;
use crate::db::Db;
use crate::model::AuditRow;
use crate::util::{home_expand, resolve_logical};

pub type Result<T> = std::result::Result<T, String>;

/// Never read more than the last 1 MiB of a log, and never show more than 20 lines.
const TAIL_LIMIT_BYTES: u64 = 1024 * 1024;
const TAIL_LIMIT_LINES: usize = 20;

pub fn log_tail(allowed_root: &str, logical: &str, nlines: usize) -> Result<String> {
    // A logical dsn only means something relative to the daemon's root. Without
    // it the resolve step would treat "/out/x.log" as a host path and the pane
    // would show a misleading ENOENT.
    if allowed_root.trim().is_empty() {
        return Err("--allowed-root not set: start jobqtop with the same --allowed-root as jobqd to read log paths".into());
    }
    let real = resolve_logical(allowed_root, logical).map_err(|e| format!("log path: {}", e))?;
    // Reject symlinks anywhere in the path.
    let mut cur = std::path::PathBuf::new();
    for c in real.components() {
        cur.push(c);
        if let Ok(meta) = std::fs::symlink_metadata(&cur) {
            if meta.file_type().is_symlink() { return Err(format!("symlink not allowed: {}", cur.display())); }
        }
    }
    let mut f = std::fs::File::open(&real).map_err(|e| format!("open {}: {}", real.display(), e))?;
    let len = f.metadata().map_err(|e| e.to_string())?.len();
    let skip = len.saturating_sub(TAIL_LIMIT_BYTES);
    f.seek(SeekFrom::Start(skip)).map_err(|e| e.to_string())?;
    let mut buf = Vec::with_capacity((len - skip) as usize);
    f.take(TAIL_LIMIT_BYTES).read_to_end(&mut buf).map_err(|e| e.to_string())?;
    let mut text = String::from_utf8_lossy(&buf).into_owned();
    if skip > 0 {
        // The first line in the window may be truncated; drop it whole.
        match text.find('\n') {
            Some(i) => { text.drain(..=i); }
            None => text.clear(),
        }
    }
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(nlines.min(TAIL_LIMIT_LINES));
    Ok(lines[start..].join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_tail_requires_allowed_root() {
        let e = log_tail("", "/out/x.log", 20).unwrap_err();
        assert!(e.contains("--allowed-root"), "{}", e);
    }

    #[test]
    fn log_tail_reports_missing_file_under_root() {
        let dir = std::env::temp_dir().join(format!("jq-inspect-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let root = dir.to_string_lossy().to_string();
        let e = log_tail(&root, "/out/missing.log", 20).unwrap_err();
        assert!(e.starts_with("open ") && e.contains("missing.log"), "{}", e);
        std::fs::remove_dir_all(&dir).ok();
    }
}

pub fn job_transitions(db: &Db, job_id: &str) -> Result<Vec<AuditRow>> {
    db.audit_rows(Some("jobs"), Some(job_id), None)
}

pub fn definition_history(db: &Db, def_id: &str) -> Result<Vec<AuditRow>> {
    db.audit_rows(None, None, Some(def_id))
}

/// One-shot HTTP GET probe with a 1 second timeout (F12 service endpoint hint).
pub fn http_probe(host: &str, port: u16, path: &str) -> Result<String> {
    let addr = format!("{}:{}", host, port);
    let mut s = TcpStream::connect_timeout(&addr.parse().map_err(|e| format!("bad address {}: {}", addr, e))?, Duration::from_secs(1))
        .map_err(|e| format!("connect {}: {}", addr, e))?;
    s.set_read_timeout(Some(Duration::from_secs(1))).ok();
    let req = format!("GET {} HTTP/1.0\r\nHost: {}\r\nConnection: close\r\n\r\n", path, host);
    s.write_all(req.as_bytes()).map_err(|e| e.to_string())?;
    let mut buf = [0u8; 256];
    let n = s.read(&mut buf).unwrap_or(0);
    let head = String::from_utf8_lossy(&buf[..n]);
    let code = head.split_whitespace().nth(1).unwrap_or("000");
    Ok(format!("HTTP {}", code))
}

pub fn home(p: &str) -> String { home_expand(p) }
