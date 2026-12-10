//! Unix domain socket control channel with SO_PEERCRED authentication.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crate::db::Db;
use crate::exec::{self, RunnerConfig};
use crate::util::{home_expand, iso_now};

pub type Result<T> = std::result::Result<T, String>;

pub struct UdsCtx {
    pub db: Arc<Db>,
    pub cfg: RunnerConfig,
    pub socket_path: String,
    pub admin_uids: Vec<u32>,
    pub wake: Arc<AtomicBool>,
    pub drain: Arc<AtomicBool>,
}

fn peer_uid(stream: &UnixStream) -> Result<u32> {
    use std::os::fd::AsRawFd;
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(stream.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED,
            &mut cred as *mut _ as *mut libc::c_void, &mut len)
    };
    if rc != 0 { return Err("SO_PEERCRED failed".into()); }
    Ok(cred.uid as u32)
}

fn authorized(uid: u32, ctx: &UdsCtx) -> bool {
    if ctx.admin_uids.contains(&uid) { return true; }
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(&ctx.db.path).map(|m| m.uid() == uid).unwrap_or(false)
}

fn owner_uid(db: &Db) -> u32 {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(&db.path).map(|m| m.uid()).unwrap_or(unsafe { libc::getuid() })
}

fn handle_authed(cmd: &str, uid: u32, ctx: &UdsCtx) -> String {
    let parts: Vec<&str> = cmd.trim().split_whitespace().collect();
    if parts.is_empty() { return "ERR empty command".into(); }
    if !authorized(uid, ctx) { return "ERR unauthorized".into(); }
    let job_id = parts.get(1).copied().unwrap_or("");
    let is_admin = uid == owner_uid(&ctx.db) || ctx.admin_uids.contains(&uid);
    match parts[0] {
        "PING" => "OK pong".into(),
        "STATUS" => "OK running".into(),
        "WAKE" => { ctx.wake.store(true, Ordering::SeqCst); "OK wake".into() }
        "KILL" => {
            if job_id.is_empty() { return "ERR missing job id".into(); }
            match ctx.db.get_job(job_id) {
                Ok(Some(j)) => {
                    if let Some(cid) = j.container_id.clone() { let _ = exec::container_stop(&ctx.cfg, &cid); }
                    let now = iso_now();
                    let _ = ctx.db.set_fields(job_id, &[("state", "E".into()), ("finished_at", now), ("container_id", "".into())]);
                    let _ = ctx.db.audit("user", "kill", "jobs", job_id, "{}");
                    ctx.wake.store(true, Ordering::SeqCst);
                    "OK killed".into()
                }
                _ => "ERR no such job".into(),
            }
        }
        "PAUSE" | "RESUME" => {
            let suspend = parts[0] == "PAUSE";
            match exec::set_suspended(&ctx.db, &ctx.cfg, job_id, suspend) {
                Ok(()) => format!("OK {}", if suspend { "paused" } else { "resumed" }),
                Err(e) => format!("ERR {}", e),
            }
        }
        "PRIO" => {
            let delta: i64 = match parts.get(2).and_then(|s| s.parse().ok()) { Some(v) => v, None => return "ERR bad delta".into() };
            // Raising a priority is privileged; lowering is allowed for any
            // peer that already passed authorized()'s owner/admin check.
            if delta > 0 && !is_admin { return "ERR priority raise requires owner or admin uid".into(); }
            match ctx.db.get_job(job_id) {
                Ok(Some(j)) => {
                    let np = (j.priority + delta).clamp(-1000, 1000);
                    let _ = ctx.db.set_fields(job_id, &[("priority", np.to_string())]);
                    let _ = ctx.db.audit("user", "priority", "jobs", job_id, &serde_json::json!({"delta": delta}).to_string());
                    format!("OK priority {}", np)
                }
                _ => "ERR no such job".into(),
            }
        }
        _ => format!("ERR unknown command: {}", parts[0]),
    }
}

const IO_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_REQUEST: u64 = 4096;

fn send_reply(stream: &mut UnixStream, text: &str) {
    let _ = stream.write_all(text.as_bytes());
    let _ = stream.flush();
    let _ = stream.shutdown(std::net::Shutdown::Write);
}

/// Handle one client in its own thread: a silent client can only stall this
/// thread (bounded by the 2s socket timeouts), never the accept loop.
fn serve_client(mut stream: UnixStream, ctx: Arc<UdsCtx>) {
    if stream.set_read_timeout(Some(IO_TIMEOUT)).is_err()
        || stream.set_write_timeout(Some(IO_TIMEOUT)).is_err() { return; }
    // Fail closed: no peer credentials means no reply and no command.
    let uid = match peer_uid(&stream) { Ok(u) => u, Err(_) => return };
    let mut line = String::new();
    {
        let mut reader = BufReader::new(&stream).take(MAX_REQUEST);
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
    }
    // A saturated buffer without a newline is a truncated command: reject it.
    if line.len() >= MAX_REQUEST as usize && !line.ends_with('\n') {
        send_reply(&mut stream, "ERR request too long");
        return;
    }
    let reply = handle_authed(&line, uid, &ctx);
    send_reply(&mut stream, &reply);
}

/// Blocking UDS server. Call from a dedicated thread.
pub fn serve(ctx: Arc<UdsCtx>) -> Result<()> {
    use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};

    let path = home_expand(&ctx.socket_path);
    let pp = std::path::Path::new(&path);
    let parent = pp.parent().filter(|x| !x.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true).mode(0o700);
    builder.create(parent).map_err(|e| format!("mkdir {}: {}", parent.display(), e))?;
    // Enforce 0700 on a pre-existing parent we own (never on a symlink or a
    // directory belonging to someone else).
    match std::fs::symlink_metadata(parent) {
        Ok(m) if m.is_dir() && !m.file_type().is_symlink() && m.uid() == unsafe { libc::geteuid() } => {
            std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))
                .map_err(|e| format!("chmod {}: {}", parent.display(), e))?;
        }
        Ok(_) => return Err(format!("refusing symlink or foreign parent dir: {}", parent.display())),
        Err(e) => return Err(format!("stat {}: {}", parent.display(), e)),
    }

    let me = unsafe { libc::geteuid() };
    // Remove only an actual socket we own; never a symlink, regular file or
    // another user's socket.
    match std::fs::symlink_metadata(pp) {
        Ok(m) if m.file_type().is_socket() && m.uid() == me => {
            std::fs::remove_file(pp).map_err(|e| format!("remove stale socket {}: {}", path, e))?;
        }
        Ok(_) => return Err(format!("refusing to replace non-socket or foreign socket: {}", path)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("stat {}: {}", path, e)),
    }

    // A transient bind failure must not kill the daemon: log and retry.
    let listener = 'bind: loop {
        match UnixListener::bind(pp) {
            Ok(l) => {
                // Linux does not apply fchmod to a Unix socket inode: chmod
                // the path immediately after bind.  The parent is 0700 and
                // ours, so no other user can swap the path at this point;
                // verify it is still our socket before touching it.
                let perms_ok = match std::fs::symlink_metadata(pp) {
                    Ok(m) if m.file_type().is_socket() && m.uid() == me =>
                        std::fs::set_permissions(pp, std::fs::Permissions::from_mode(0o600)).is_ok(),
                    _ => false,
                };
                if !perms_ok {
                    eprintln!("jobqd: UDS chmod {} failed (retrying)", path);
                    drop(l);
                    if let Ok(m) = std::fs::symlink_metadata(pp) {
                        if m.file_type().is_socket() && m.uid() == me { let _ = std::fs::remove_file(pp); }
                    }
                    std::thread::sleep(IO_TIMEOUT);
                    continue 'bind;
                }
                break l;
            }
            Err(e) => {
                eprintln!("jobqd: UDS bind {}: {} (retrying)", path, e);
                if let Ok(m) = std::fs::symlink_metadata(pp) {
                    if m.file_type().is_socket() && m.uid() == me { let _ = std::fs::remove_file(pp); }
                }
                std::thread::sleep(IO_TIMEOUT);
            }
        }
    };

    for conn in listener.incoming() {
        let stream = match conn {
            Ok(s) => s,
            Err(e) => { eprintln!("jobqd: UDS accept: {}", e); continue; }
        };
        let ctx = Arc::clone(&ctx);
        if let Err(e) = std::thread::Builder::new()
            .name("jobq-uds-client".into())
            .spawn(move || serve_client(stream, ctx)) {
            eprintln!("jobqd: UDS client thread: {}", e);
        }
    }
    Ok(())
}

/// Send one command to the daemon and return its reply.
pub fn send(path: &str, cmd: &str) -> Result<String> {
    let p = home_expand(path);
    let mut stream = UnixStream::connect(&p).map_err(|e| format!("connect {}: {}", p, e))?;
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
    stream.set_write_timeout(Some(Duration::from_secs(5))).ok();
    stream.write_all(format!("{}\n", cmd).as_bytes()).map_err(|e| e.to_string())?;
    let mut reply = String::new();
    BufReader::new(&stream).read_line(&mut reply).map_err(|e| e.to_string())?;
    Ok(reply.trim().to_string())
}
