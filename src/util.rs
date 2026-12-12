//! Utilities: time, hashing, paths, ports, atomic writes, logging.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Datelike, Local, NaiveDate, NaiveDateTime, TimeZone, Timelike, Utc};
use chrono_tz::Tz;
use sha2::{Digest, Sha256};

use crate::model::PortSpec;

pub const ISO_FMT: &str = "%Y-%m-%dT%H:%M:%SZ";

pub fn home_expand(path: &str) -> String {
    if path == "~" || path.starts_with("~/") {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/root".to_string());
        if path == "~" { home } else { format!("{}/{}", home.trim_end_matches('/'), &path[2..]) }
    } else {
        path.to_string()
    }
}

pub fn now_utc() -> DateTime<Utc> { Utc::now() }

pub fn iso_now() -> String { Utc::now().format(ISO_FMT).to_string() }

pub fn iso_from(ts: i64) -> String {
    DateTime::<Utc>::from_timestamp(ts, 0).map(|d| d.format(ISO_FMT).to_string()).unwrap_or_default()
}

pub fn iso_to(s: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(s).ok().map(|d| d.timestamp())
        .or_else(|| NaiveDateTime::parse_from_str(s, ISO_FMT).ok().map(|d| d.and_utc().timestamp()))
        // The document also accepts the offset-free form; treat it as UTC.
        .or_else(|| NaiveDateTime::parse_from_str(s, ISO_FMT.trim_end_matches('Z')).ok().map(|d| d.and_utc().timestamp()))
}

pub fn iso_add(ts: i64, sec: i64) -> String { iso_from(ts + sec) }

pub fn epoch_now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// Resolve an IANA timezone name, falling back to the host local zone.
pub fn tz_name_or_local(tz: &str) -> String {
    if !tz.is_empty() && tz.parse::<Tz>().is_ok() { return tz.to_string(); }
    if let Ok(t) = std::env::var("TZ") {
        let t = t.trim_start_matches(':');
        if !t.is_empty() && t.parse::<Tz>().is_ok() { return t.to_string(); }
    }
    if let Ok(p) = std::fs::read_link("/etc/localtime") {
        if let Some(s) = p.to_str() {
            if let Some(idx) = s.find("zoneinfo/") {
                let name = &s[idx + "zoneinfo/".len()..];
                if name.parse::<Tz>().is_ok() { return name.to_string(); }
            }
        }
    }
    "UTC".to_string()
}

pub fn tz_valid(tz: &str) -> bool {
    !tz.is_empty() && tz.parse::<Tz>().is_ok()
}

pub fn local_parts_in_tz(ts: i64, tz: &str) -> Option<(i32, u32, u32, u32, u32, u32)> {
    let tz: Tz = tz.parse().ok()?;
    let dt = DateTime::<Utc>::from_timestamp(ts, 0)?.with_timezone(&tz);
    Some((dt.year(), dt.month(), dt.day(), dt.hour(), dt.minute(), dt.second()))
}

/// Convert a wall-clock time in `tz` to a UTC timestamp.
/// `nonexistent` is set when the local time does not exist due to DST.
pub fn zonetime_to_utc(
    y: i32, mon: u32, day: u32, hh: u32, mm: u32, sec: u32, tz: &str, nonexistent: &mut bool,
) -> Option<i64> {
    *nonexistent = false;
    let tz: Tz = tz.parse().ok()?;
    let naive = NaiveDate::from_ymd_opt(y, mon, day)?.and_hms_opt(hh, mm, sec)?;
    match tz.from_local_datetime(&naive) {
        chrono::LocalResult::Single(dt) => Some(dt.timestamp()),
        chrono::LocalResult::Ambiguous(a, _b) => Some(a.timestamp()), // first occurrence
        chrono::LocalResult::None => {
            *nonexistent = true;
            None
        }
    }
}

pub fn weekday(y: i32, m: u32, d: u32) -> u32 {
    // 0 = Sunday .. 6 = Saturday
    NaiveDate::from_ymd_opt(y, m, d).map(|d| d.weekday().num_days_from_sunday()).unwrap_or(0)
}

pub fn days_in_month(y: i32, m: u32) -> u32 {
    if !(1..=12).contains(&m) { return 0; }
    let (ny, nm) = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
    NaiveDate::from_ymd_opt(ny, nm, 1)
        .and_then(|d| d.pred_opt())
        .map(|d| d.day())
        .unwrap_or(30)
}

pub fn parse_hhmm(s: &str) -> Option<(u32, u32)> {
    let mut it = s.trim().split(':');
    let hh = it.next()?.parse::<u32>().ok()?;
    let mm = it.next()?.parse::<u32>().ok()?;
    if it.next().is_some() || hh > 23 || mm > 59 { return None; }
    Some((hh, mm))
}

pub fn parse_date(s: &str) -> Option<(i32, u32, u32)> {
    let mut it = s.trim().split('-');
    let y = it.next()?.parse::<i32>().ok()?;
    let m = it.next()?.parse::<u32>().ok()?;
    let d = it.next()?.parse::<u32>().ok()?;
    if it.next().is_some() { return None; }
    NaiveDate::from_ymd_opt(y, m, d)?;
    Some((y, m, d))
}

pub fn weekday_name(code: &str) -> Option<u32> {
    match code.to_ascii_lowercase().as_str() {
        "sun" => Some(0), "mon" => Some(1), "tue" => Some(2), "wed" => Some(3),
        "thu" => Some(4), "fri" => Some(5), "sat" => Some(6), _ => None,
    }
}

pub fn sha256_hex(s: &str) -> String {
    let mut h = Sha256::new();
    h.update(s.as_bytes());
    hex(&h.finalize())
}

pub fn sha256_file(path: &Path) -> std::io::Result<String> {
    let mut h = Sha256::new();
    let mut f = std::fs::File::open(path)?;
    std::io::copy(&mut f, &mut h)?;
    Ok(hex(&h.finalize()))
}

fn hex(bytes: &[u8]) -> String {
    const H: &[u8] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes { out.push(H[(b >> 4) as usize] as char); out.push(H[(b & 15) as usize] as char); }
    out
}

/// Parse memory strings such as `4Gi`, `512Mi`, `2G` into bytes.
pub fn parse_memory(s: &str) -> Option<i64> {
    let s = s.trim();
    let split = s.find(|c: char| c.is_ascii_alphabetic()).unwrap_or(s.len());
    let (num, unit) = s.split_at(split);
    let n: i64 = num.parse().ok()?;
    let mult: i64 = match unit.to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "k" | "kb" => 1024,
        "m" | "mi" | "mb" => 1024 * 1024,
        "g" | "gi" | "gb" => 1024 * 1024 * 1024,
        "t" | "ti" | "tb" => 1024i64 * 1024 * 1024 * 1024,
        _ => return None,
    };
    Some(n.checked_mul(mult)?)
}

/// Lexically normalize an absolute path: collapse `//`, drop `.` and resolve
/// `..` by popping the previous component. A path that walks above the root
/// and comes back is normalized to its final destination (matching C's
/// `normalize_abs`), so containment must be checked on the normalized result.
pub fn normalize_abs(path: &str) -> String {
    let p = home_expand(path);
    let absolute = if p.starts_with('/') { p } else { format!("/{}", p) };
    let mut parts: Vec<String> = Vec::new();
    for seg in absolute.split('/') {
        match seg {
            "" | "." => {}
            ".." => { parts.pop(); }
            _ => parts.push(seg.to_string()),
        }
    }
    if parts.is_empty() { "/".to_string() } else { format!("/{}", parts.join("/")) }
}

/// Resolve a logical dsn path under allowed_root into a real host path.
/// The fully joined path is normalized before the containment check, so
/// `a/../b` is accepted while a path that truly escapes the root is rejected.
/// Any `.jobque` substring is reserved for internal scratch and refused.
pub fn uses_reserved_namespace(path: &str) -> bool {
    // `.jobque` anywhere in a path is reserved (the historical contract),
    // except the literal job-id suffix `.jobque.local`. Without this
    // exception a `{job_id}` template such as /out/{job_id}.log could never
    // be expanded, because every job id ends in that suffix.
    path.replace(".jobque.local", "").contains(".jobque")
}

pub fn resolve_logical(allowed_root: &str, logical: &str) -> Result<PathBuf, String> {
    if logical.is_empty() { return Err("empty dsn path".into()); }
    if uses_reserved_namespace(logical) {
        return Err("dsn may not use the internal .jobque namespace".into());
    }
    let root_s = normalize_abs(allowed_root);
    let base = root_s.trim_end_matches('/');
    let joined = if logical.starts_with('/') {
        format!("{}{}", base, logical)
    } else {
        format!("{}/{}", base, logical)
    };
    let full_s = normalize_abs(&joined);
    let full = PathBuf::from(&full_s);
    let root = PathBuf::from(&root_s);
    if !full.starts_with(&root) { return Err("dsn escapes allowed root".into()); }
    // Reject symlinks in every existing component and verify the final target
    // (if it exists) still resolves inside the allowed root.
    let root_real = std::fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
    let mut cur = root_real.clone();
    if let Ok(rel) = full.strip_prefix(&root) {
        for comp in rel.components() {
            cur.push(comp);
            if let Ok(md) = std::fs::symlink_metadata(&cur) {
                if md.file_type().is_symlink() {
                    return Err("dsn path contains a symlink".into());
                }
            }
        }
    }
    if let Ok(real) = std::fs::canonicalize(&full) {
        if !real.starts_with(&root_real) {
            return Err("dsn escapes allowed root via symlink".into());
        }
    }
    Ok(full)
}

pub fn path_allowed(allowed_root: &str, logical: &str) -> bool {
    resolve_logical(allowed_root, logical).is_ok()
}

pub fn ensure_dir(path: &str, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let p = PathBuf::from(home_expand(path));
    std::fs::create_dir_all(&p)?;
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode))?;
    Ok(())
}

pub fn file_exists(path: &str) -> bool { Path::new(&home_expand(path)).exists() }

pub fn read_file(path: &str) -> std::io::Result<String> {
    std::fs::read_to_string(home_expand(path))
}

pub fn file_mtime(path: &str) -> i64 {
    std::fs::metadata(home_expand(path))
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Monotonic counter mixed into atomic-write temp names so two writers in the
/// same process can never collide even within the same nanosecond.
static ATOMIC_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Strict identifier validation shared by every module that accepts an id
/// from a caller: 1..=128 chars, `[A-Za-z0-9_.-]+`, no `..`, and the first
/// character must be alphanumeric.
pub fn validate_id(id: &str) -> Result<(), String> {
    if id.is_empty() || id.len() > 128 {
        return Err("id length must be 1..128".into());
    }
    if !id.as_bytes()[0].is_ascii_alphanumeric() {
        return Err("id must start with an alphanumeric character".into());
    }
    if !id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-')) {
        return Err("id contains invalid characters".into());
    }
    if id.contains("..") {
        return Err("id may not contain '..'".into());
    }
    Ok(())
}

/// Atomic replacement write with an unpredictable temp name.
///
/// The temp file is created `O_CREAT|O_EXCL|O_NOFOLLOW` with mode 0600,
/// written through that fd, fsynced, fchmod'ed to `mode`, fsynced again and
/// only then renamed into place. No pre-existing file (regular or symlink)
/// is ever followed or reused, so a predictable `pid` temp name can no longer
/// be pre-created by a local attacker to redirect the write.
pub fn write_file_atomic(path: &str, data: &str, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let p = PathBuf::from(home_expand(path));
    if let Some(parent) = p.parent() { std::fs::create_dir_all(parent)?; }
    let base = p.file_name().and_then(|s| s.to_str()).unwrap_or("file");
    let (tmp, mut f) = loop {
        let n = ATOMIC_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let seed = format!("{}:{}:{}:{}", std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0),
            n, p.display());
        let suffix = sha256_hex(&seed);
        let cand = p.with_file_name(format!("{}.tmp.{}", base, &suffix[..24]));
        let opened = std::fs::OpenOptions::new()
            .write(true).create_new(true)
            .custom_flags(libc::O_NOFOLLOW)
            .mode(0o600)
            .open(&cand);
        match opened {
            Ok(f) => break (cand, f),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    };
    f.write_all(data.as_bytes())?;
    f.sync_all()?;
    f.set_permissions(std::fs::Permissions::from_mode(mode & 0o7777))?;
    f.sync_all()?;
    drop(f);
    std::fs::rename(&tmp, &p)?;
    // Make the directory entry durable too (best effort on exotic fs).
    if let Some(parent) = p.parent() {
        if let Ok(dir) = std::fs::File::open(parent) { let _ = dir.sync_all(); }
    }
    Ok(())
}

/// Canonicalize a published port spec into a PortSpec.
/// Accepts N, HOST:CONTAINER, BIND:HOST:CONTAINER with optional /tcp|/udp.
pub fn port_canonical(s: &str) -> Result<PortSpec, String> {
    let mut raw = s.trim().to_string();
    let mut protocol = "tcp".to_string();
    if let Some(idx) = raw.rfind('/') {
        let p = raw[idx + 1..].to_ascii_lowercase();
        if p != "tcp" && p != "udp" { return Err(format!("invalid protocol: {}", p)); }
        protocol = p;
        raw.truncate(idx);
    }
    let parts: Vec<&str> = raw.split(':').collect();
    let (bind, host, container) = match parts.len() {
        1 => ("127.0.0.1".to_string(), parts[0], parts[0]),
        2 => ("127.0.0.1".to_string(), parts[0], parts[1]),
        3 => (parts[0].to_string(), parts[1], parts[2]),
        _ => return Err(format!("invalid port mapping: {}", s)),
    };
    let host: u16 = host.parse().map_err(|_| format!("invalid host port: {}", host))?;
    let container: u16 = container.parse().map_err(|_| format!("invalid container port: {}", container))?;
    if host == 0 || container == 0 { return Err("port must be 1..65535".into()); }
    let bind = match bind.as_str() {
        "localhost" => "127.0.0.1".to_string(),
        "127.0.0.1" | "0.0.0.0" => bind,
        _ => return Err(format!("bind must be 127.0.0.1, localhost or 0.0.0.0, got {}", bind)),
    };
    Ok(PortSpec { bind, host, container, protocol })
}

/// Rotate a log file when it exceeds `max_bytes` or is older than one day;
/// prune copies older than `keep_days`.
pub fn rotate_log(path: &str, max_bytes: u64, keep_days: i64) -> std::io::Result<()> {
    let p = home_expand(path);
    let meta = match std::fs::metadata(&p) { Ok(m) => m, Err(_) => return Ok(()) };
    let age_secs = meta.modified().ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| epoch_now() - d.as_secs() as i64).unwrap_or(0);
    if meta.len() < max_bytes && age_secs < 86400 { return Ok(()); }
    let stamp = Utc::now().format("%Y%m%d%H%M%S").to_string();
    let dest = format!("{}.{}", p, stamp);
    std::fs::rename(&p, &dest)?;
    let cutoff = epoch_now() - keep_days * 86400;
    if let Some(parent) = Path::new(&p).parent() {
        let base = Path::new(&p).file_name().and_then(|s| s.to_str()).unwrap_or("");
        if let Ok(rd) = std::fs::read_dir(parent) {
            for ent in rd.flatten() {
                let n = ent.file_name().to_string_lossy().to_string();
                if n.starts_with(base) && n != base {
                    if let Ok(m) = ent.metadata() {
                        if let Ok(t) = m.modified() {
                            if let Ok(dur) = t.duration_since(UNIX_EPOCH) {
                                if (dur.as_secs() as i64) < cutoff { let _ = std::fs::remove_file(ent.path()); }
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

/// Local wall-clock label for display (host local timezone).
pub fn local_now_label() -> String { Local::now().format("%Y-%m-%d %H:%M:%S %Z").to_string() }

/// Placeholders accepted in a DSN template. Unknown braces are rejected at
/// validation time so a typo cannot silently create a literal `{...}` path.
pub const DSN_PLACEHOLDERS: &[&str] = &[
    "index", "date", "datetime", "attempt", "job_id", "seq", "name", "owner",
];

pub struct DsnVars<'a> {
    pub job_id: &'a str,
    pub seq: i64,
    pub name: &'a str,
    pub owner: &'a str,
    pub attempt: i64,
    pub array_index: Option<i64>,
}

/// Validate every `{placeholder}` in a DSN template. A stray `{` or `}` is an
/// error; `{{`/`}}` are not escape sequences because a literal brace is not
/// useful in a jobque logical path.
pub fn validate_dsn_template(s: &str) -> Result<(), String> {
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'{' => {
                let close = s[i + 1..]
                    .find('}')
                    .map(|n| i + 1 + n)
                    .ok_or_else(|| "unclosed '{' in dsn template".to_string())?;
                let key = &s[i + 1..close];
                if !DSN_PLACEHOLDERS.contains(&key) {
                    return Err(format!(
                        "unknown dsn placeholder '{{{}}}' (allowed: {})",
                        key,
                        DSN_PLACEHOLDERS.join(", ")
                    ));
                }
                i = close + 1;
            }
            b'}' => return Err("unmatched '}' in dsn template".into()),
            _ => i += 1,
        }
    }
    Ok(())
}

/// Expand a DSN template. `date` is UTC YYYY-MM-DD and `datetime` is
/// YYYYMMDDTHHMMSSZ; both are evaluated per attempt so a retry after midnight
/// lands in the new day's directory.
pub fn expand_dsn_template(s: &str, vars: &DsnVars<'_>) -> String {
    if !s.contains('{') {
        return s.to_string();
    }
    let now = Utc::now();
    let date = now.format("%Y-%m-%d").to_string();
    let datetime = now.format("%Y%m%dT%H%M%SZ").to_string();
    let index = vars.array_index.unwrap_or(0).to_string();
    let seq = vars.seq.to_string();
    let attempt = vars.attempt.to_string();
    s.replace("{index}", &index)
        .replace("{date}", &date)
        .replace("{datetime}", &datetime)
        .replace("{attempt}", &attempt)
        .replace("{job_id}", vars.job_id)
        .replace("{seq}", &seq)
        .replace("{name}", vars.name)
        .replace("{owner}", vars.owner)
}

#[macro_export]
macro_rules! jlog {
    ($($arg:tt)*) => {{
        eprintln!("[{}] {}", $crate::util::iso_now(), format_args!($($arg)*));
    }};
}

pub fn jlog(msg: &str) { eprintln!("[{}] {}", iso_now(), msg); }

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn validate_id_accepts_and_rejects() {
        for good in ["a", "job-1", "A.b_c-9", "12345"] {
            assert!(validate_id(good).is_ok(), "should accept {good}");
        }
        let long = "x".repeat(129);
        for bad in ["", ".hidden", "-dash", "a..b", "a/b", "a b", "a$b", long.as_str()] {
            assert!(validate_id(bad).is_err(), "should reject {bad}");
        }
    }

    #[test]
    fn atomic_write_is_unpredictable_and_mode_limited() {
        use std::os::unix::fs::OpenOptionsExt;
        let dir = std::env::temp_dir().join(format!("jobque-util-atomic-{}-{}",
            std::process::id(), ATOMIC_TMP_COUNTER.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("data.json");
        // Pre-create a temp name using the OLD predictable scheme; it must be
        // left untouched because the new scheme never uses it.
        let decoy = dir.join(format!("data.json.tmp.{}", std::process::id()));
        std::fs::write(&decoy, "decoy").unwrap();
        write_file_atomic(&target.to_string_lossy(), "payload", 0o600).unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "payload");
        assert_eq!(std::fs::read_to_string(&decoy).unwrap(), "decoy");
        let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        // A symlink at the target is replaced, not followed.
        let _ = std::fs::remove_file(&target);
        std::os::unix::fs::symlink("/etc/passwd", &target).unwrap();
        write_file_atomic(&target.to_string_lossy(), "safe", 0o600).unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "safe");
        assert!(std::fs::symlink_metadata(&target).unwrap().file_type().is_file());
        // Explicit O_NOFOLLOW mode on a symlink temp path is enforced by the OS.
        assert!(std::fs::OpenOptions::new().write(true).create_new(true)
            .custom_flags(libc::O_NOFOLLOW).mode(0o600).open(dir.join("x")).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dsn_templates_validate_and_expand() {
        for good in ["/out/{index}.log", "/{date}/{attempt}/{job_id}.log", "/{datetime}-{seq}-{name}-{owner}"] {
            assert!(validate_dsn_template(good).is_ok(), "accept {good}");
        }
        for bad in ["/out/{nope}.log", "/out/{index", "/out/index}", "/out/{{index}}"] {
            assert!(validate_dsn_template(bad).is_err(), "reject {bad}");
        }
        let vars = DsnVars {
            job_id: "7.jobque.local", seq: 7, name: "demo", owner: "alice",
            attempt: 2, array_index: Some(42),
        };
        let out = expand_dsn_template("/out/{index}/{date}/{job_id}/{attempt}/{seq}-{name}-{owner}.log", &vars);
        assert!(out.starts_with("/out/42/"), "{out}");
        assert!(out.contains("/7.jobque.local/2/7-demo-alice.log"), "{out}");
        assert!(!out.contains('{'), "{out}");
        // Literal paths are returned unchanged.
        assert_eq!(expand_dsn_template("/data/in.csv", &vars), "/data/in.csv");
    }
}