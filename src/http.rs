//! Minimal HTTP/1.1 API for CI and other systems.
//!
//! No async runtime and no TLS: bind loopback by default, terminate TLS in a
//! reverse proxy if the API must be reachable from another host. Every /v1
//! endpoint and /metrics require a bearer token from a JSON token file. The
//! token file is re-read per request so revocation does not need a restart.
//!
//! Roles: `view` (read), `submit` (read + submit/rerun/cancel own jobs),
//! `admin` (everything).

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::Deserialize;

use crate::db::Db;
use crate::exec::{self, RunnerConfig};
use crate::model::{Job, JobState, Trigger};
use crate::policy::SecurityPolicy;
use crate::submit::{self, SubmitOpts};
use crate::util::home_expand;
use crate::{metrics, yaml};

pub type Result<T> = std::result::Result<T, String>;

const MAX_HEADER: usize = 16 * 1024;
const MAX_BODY: usize = 1024 * 1024;
/// Upper bound on concurrent API connections and on the time a client may
/// take to deliver one request.  Without both, a token-less slowloris can
/// create unbounded threads (each holding a read timeout of 10s per recv) and
/// exhaust memory before authentication ever runs.
const MAX_CONNECTIONS: usize = 128;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
static ACTIVE_CONNECTIONS: AtomicUsize = AtomicUsize::new(0);

struct ConnGuard;
impl Drop for ConnGuard {
    fn drop(&mut self) {
        ACTIVE_CONNECTIONS.fetch_sub(1, Ordering::SeqCst);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Role {
    View,
    Submit,
    Admin,
}

impl Role {
    fn parse(s: &str) -> Option<Self> {
        match s {
            "view" => Some(Role::View),
            "submit" => Some(Role::Submit),
            "admin" => Some(Role::Admin),
            _ => None,
        }
    }
    fn allows_submit(self) -> bool {
        matches!(self, Role::Submit | Role::Admin)
    }
    fn is_admin(self) -> bool {
        self == Role::Admin
    }
}

#[derive(Clone, Deserialize)]
struct TokenEntry {
    name: String,
    token: String,
    #[serde(default = "default_role")]
    role: String,
    /// Secret references this token may use in `steps[].secrets`.  A submit
    /// token without this list cannot use secrets at all; admin tokens are
    /// unrestricted.  This keeps a CI token from reading every file in
    /// `--secrets-dir` just by naming it.
    #[serde(default)]
    secrets: Vec<String>,
}

fn default_role() -> String {
    "view".into()
}

#[derive(Clone, Debug)]
struct Principal {
    name: String,
    role: Role,
    secrets: Vec<String>,
}

pub struct HttpCtx {
    pub db: Arc<Db>,
    pub cfg: RunnerConfig,
    pub token_file: String,
    pub catalog_dir: String,
    pub root: String,
    pub policy: Arc<SecurityPolicy>,
    pub wake: Arc<AtomicBool>,
}

struct Request {
    method: String,
    path: String,
    query: BTreeMap<String, String>,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

struct Response {
    status: u16,
    content_type: &'static str,
    body: Vec<u8>,
}

impl Response {
    fn json(status: u16, value: serde_json::Value) -> Self {
        let body = serde_json::to_vec(&value).unwrap_or_else(|_| b"{}".to_vec());
        Self { status, content_type: "application/json", body }
    }
    fn error(status: u16, message: impl Into<String>) -> Self {
        Self::json(status, serde_json::json!({"error": message.into()}))
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn load_tokens(path: &str) -> Result<Vec<TokenEntry>> {
    use std::io::Read;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    let p = home_expand(path);
    let meta = std::fs::symlink_metadata(&p)
        .map_err(|e| format!("token file {}: {}", path, e))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(format!("token file {} must be a regular file (no symlink)", path));
    }
    if meta.mode() & 0o077 != 0 {
        return Err(format!(
            "token file {} must not be group/world readable (chmod 600)",
            path
        ));
    }
    let mut f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&p)
        .map_err(|e| format!("token file {}: {}", path, e))?;
    let mut text = String::new();
    f.read_to_string(&mut text)
        .map_err(|e| format!("token file {}: {}", path, e))?;
    serde_json::from_str::<Vec<TokenEntry>>(&text)
        .map_err(|e| format!("token file {}: {}", path, e))
}

fn authenticate(ctx: &HttpCtx, req: &Request) -> Result<Principal> {
    let header = req
        .headers
        .get("authorization")
        .ok_or_else(|| "missing Authorization: Bearer <token>".to_string())?;
    let token = header
        .strip_prefix("Bearer ")
        .or_else(|| header.strip_prefix("bearer "))
        .ok_or_else(|| "Authorization must be Bearer <token>".to_string())?
        .trim();
    if token.is_empty() {
        return Err("empty bearer token".into());
    }
    for entry in load_tokens(&ctx.token_file)? {
        if constant_time_eq(token.as_bytes(), entry.token.as_bytes()) {
            let role = Role::parse(&entry.role)
                .ok_or_else(|| format!("token {}: unknown role {}", entry.name, entry.role))?;
            return Ok(Principal { name: entry.name, role, secrets: entry.secrets });
        }
    }
    Err("invalid token".into())
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() => {
                let hex = |c: u8| -> Option<u8> {
                    match c {
                        b'0'..=b'9' => Some(c - b'0'),
                        b'a'..=b'f' => Some(c - b'a' + 10),
                        b'A'..=b'F' => Some(c - b'A' + 10),
                        _ => None,
                    }
                };
                match (hex(b[i + 1]), hex(b[i + 2])) {
                    (Some(h), Some(l)) => {
                        out.push(h * 16 + l);
                        i += 3;
                    }
                    _ => {
                        out.push(b[i]);
                        i += 1;
                    }
                }
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn split_target(target: &str) -> (String, BTreeMap<String, String>) {
    let (path, raw_query) = match target.split_once('?') {
        Some((p, q)) => (p, q),
        None => (target, ""),
    };
    let mut query = BTreeMap::new();
    for pair in raw_query.split('&').filter(|s| !s.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        query.insert(percent_decode(k), percent_decode(v));
    }
    (path.to_string(), query)
}

fn read_request(stream: &mut TcpStream, deadline: Instant) -> Result<Request> {
    let mut buf = Vec::with_capacity(2048);
    let mut chunk = [0u8; 2048];
    let header_end;
    loop {
        if Instant::now() >= deadline {
            return Err("request timeout".into());
        }
        let n = stream.read(&mut chunk).map_err(|e| format!("read: {}", e))?;
        if n == 0 {
            return Err("connection closed before headers".into());
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.len() > MAX_HEADER + MAX_BODY {
            return Err("request too large".into());
        }
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = pos + 4;
            break;
        }
        if buf.len() > MAX_HEADER {
            return Err("headers too large".into());
        }
    }
    let head = std::str::from_utf8(&buf[..header_end])
        .map_err(|_| "headers are not UTF-8".to_string())?;
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().ok_or_else(|| "missing method".to_string())?.to_string();
    let target = parts.next().ok_or_else(|| "missing request target".to_string())?;
    let version = parts.next().unwrap_or("");
    if !version.starts_with("HTTP/1.") {
        return Err("only HTTP/1.x is supported".into());
    }
    let mut headers = BTreeMap::new();
    for line in lines.filter(|l| !l.is_empty()) {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let content_length = headers
        .get("content-length")
        .map(|v| v.parse::<usize>().map_err(|_| "invalid Content-Length".to_string()))
        .transpose()?
        .unwrap_or(0);
    if content_length > MAX_BODY {
        return Err("body too large".into());
    }
    if headers
        .get("transfer-encoding")
        .map(|v| !v.eq_ignore_ascii_case("identity"))
        .unwrap_or(false)
    {
        return Err("chunked transfer encoding is not supported".into());
    }
    let mut body = buf[header_end..].to_vec();
    while body.len() < content_length {
        if Instant::now() >= deadline {
            return Err("request timeout".into());
        }
        let n = stream.read(&mut chunk).map_err(|e| format!("read body: {}", e))?;
        if n == 0 {
            return Err("connection closed before body".into());
        }
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(content_length);
    let (path, query) = split_target(target);
    Ok(Request { method, path, query, headers, body })
}

fn job_json(j: &Job) -> serde_json::Value {
    serde_json::json!({
        "job_id": j.job_id,
        "seq": j.seq,
        "name": j.job_name,
        "owner": j.owner,
        "owner_uid": j.owner_uid,
        "class": j.class,
        "priority": j.priority,
        "state": j.state.code(),
        "submitted_at": j.submitted_at,
        "queued_at": j.queued_at,
        "started_at": j.started_at,
        "finished_at": j.finished_at,
        "attempt": j.attempt,
        "resume_step": j.resume_step,
        "timeout_seconds": j.timeout_seconds,
        "max_runtime_seconds": j.max_runtime_seconds,
        "exit_status": j.exit_status,
        "definition_id": j.definition_id,
        "trigger": j.trigger.as_str(),
        "array_id": j.array_id,
        "array_index": j.array_index,
        "service": j.service,
        "resources": {
            "cpu": j.resources_cpu,
            "memory": j.resources_memory,
            "gpu": j.resources_gpu,
        },
        "deps": j.deps,
        "output": j.output_path,
        "error": j.error_path,
        "steps": j.steps.iter().map(|s| s.name.clone()).collect::<Vec<_>>(),
    })
}

fn can_manage(principal: &Principal, job: &Job) -> bool {
    principal.role.is_admin() || job.owner == principal.name
}

fn route(ctx: &Arc<HttpCtx>, req: &Request) -> Response {
    // Health is deliberately unauthenticated so a container/systemd probe can
    // work without a secret. It exposes no job data.
    if req.method == "GET" && req.path == "/healthz" {
        let status = ctx.db.meta_get("daemon_status").unwrap_or_else(|| "unknown".into());
        return Response::json(200, serde_json::json!({
            "status": "ok",
            "daemon": status,
            "version": crate::model::VERSION,
        }));
    }

    let principal = match authenticate(ctx, req) {
        Ok(p) => p,
        Err(e) => {
            let status = if e == "invalid token" { 401 } else { 401 };
            return Response::error(status, e);
        }
    };

    if req.method == "GET" && req.path == "/metrics" {
        let mut body = Vec::new();
        match metrics::render(&ctx.db) {
            Ok(text) => body.extend_from_slice(text.as_bytes()),
            Err(e) => return Response::error(500, e),
        }
        return Response {
            status: 200,
            content_type: "text/plain; version=0.0.4; charset=utf-8",
            body,
        };
    }

    if req.path == "/v1/jobs" && req.method == "GET" {
        let states = req.query.get("state").map(|s| {
            s.split(',')
                .filter_map(|x| JobState::from_code(x.trim()))
                .collect::<Vec<_>>()
        });
        let class = req.query.get("class").map(String::as_str);
        let limit = req
            .query
            .get("limit")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(100)
            .min(1000);
        let owner = req.query.get("owner");
        let jobs = match ctx.db.list_jobs(states.as_deref(), class) {
            Ok(j) => j,
            Err(e) => return Response::error(500, e),
        };
        let list: Vec<serde_json::Value> = jobs
            .iter()
            .filter(|j| owner.map(|o| &j.owner == o).unwrap_or(true))
            .rev()
            .take(limit)
            .map(job_json)
            .collect();
        return Response::json(200, serde_json::json!({"jobs": list, "count": list.len()}));
    }

    if req.path == "/v1/queues" && req.method == "GET" {
        match ctx.db.list_queues() {
            Ok(q) => {
                let list: Vec<serde_json::Value> = q
                    .iter()
                    .map(|x| serde_json::json!({
                        "class": x.class,
                        "max_concurrent": x.max_concurrent,
                        "weight": x.weight,
                        "description": x.description,
                    }))
                    .collect();
                return Response::json(200, serde_json::json!({"queues": list}));
            }
            Err(e) => return Response::error(500, e),
        }
    }

    if req.path == "/v1/definitions" && req.method == "GET" {
        match ctx.db.list_definitions() {
            Ok(defs) => {
                let list: Vec<serde_json::Value> = defs
                    .iter()
                    .map(|d| serde_json::json!({
                        "id": d.def_id,
                        "path": d.path,
                        "valid": d.valid,
                        "validation_error": d.validation_error,
                        "updated_at": d.updated_at,
                    }))
                    .collect();
                return Response::json(200, serde_json::json!({"definitions": list}));
            }
            Err(e) => return Response::error(500, e),
        }
    }

    if req.path == "/v1/jobs" && req.method == "POST" {
        if !principal.role.allows_submit() {
            return Response::error(403, "role view may not submit");
        }
        let body = match std::str::from_utf8(&req.body) {
            Ok(b) => b,
            Err(_) => return Response::error(400, "body must be UTF-8"),
        };
        // Accept raw YAML or {"yaml": "..."} so a JSON-only client can submit
        // without a YAML encoder.
        let text = if body.trim_start().starts_with('{') {
            match serde_json::from_str::<serde_json::Value>(body) {
                Ok(v) => match v.get("yaml").and_then(|y| y.as_str()) {
                    Some(y) => y.to_string(),
                    None => return Response::error(400, "JSON body needs a string field 'yaml'"),
                },
                Err(e) => return Response::error(400, format!("invalid JSON: {}", e)),
            }
        } else {
            body.to_string()
        };
        let spec = match yaml::parse_with_extends(
            &text,
            "",
            &ctx.catalog_dir,
            Some(&ctx.db),
            Some(&ctx.root),
        ) {
            Ok(s) => s,
            Err(e) => return Response::error(400, format!("invalid definition: {}", e)),
        };
        // Secrets are operator files, not tenant files: a submit token may
        // only reference the ones listed in its token-entry `secrets` array
        // (admin tokens are unrestricted).  Without this check any CI token
        // could print every secret in --secrets-dir from its container.
        if !principal.role.is_admin() {
            for step in &spec.steps {
                for reference in step.secrets.values() {
                    if !principal.secrets.iter().any(|s| s == reference) {
                        return Response::error(
                            403,
                            format!(
                                "secret '{}' is not enabled for token '{}'",
                                reference, principal.name
                            ),
                        );
                    }
                }
            }
        }
        let extra = if ctx.policy.user_images_allowed {
            ctx.db.list_allowed_images().unwrap_or_default()
        } else {
            Vec::new()
        };
        if let Err(e) = ctx.policy.validate_spec(&spec, &extra) {
            return Response::error(400, format!("policy: {}", e));
        }
        let actor = format!("api:{}", principal.name);
        let opts = SubmitOpts {
            definition_id: None,
            trigger: Trigger::Manual,
            schedule_run: None,
            actor: &actor,
            sched_overlap_hold: false,
            allow_dead_deps: false,
        };
        match submit::submit_spec_as(&ctx.db, &spec, &opts, &principal.name, 0) {
            Ok(ids) => {
                ctx.wake.store(true, Ordering::SeqCst);
                Response::json(201, serde_json::json!({"ids": ids}))
            }
            Err(e) => Response::error(500, e),
        }
    } else if req.path.starts_with("/v1/jobs/") {
        let rest = &req.path["/v1/jobs/".len()..];
        let (id, action) = match rest.split_once('/') {
            Some((id, action)) => (id, Some(action)),
            None => (rest, None),
        };
        if id.is_empty() {
            return Response::error(404, "missing job id");
        }
        let job = match ctx.db.get_job(id) {
            Ok(Some(j)) => j,
            Ok(None) => return Response::error(404, "no such job"),
            Err(e) => return Response::error(500, e),
        };
        match (req.method.as_str(), action) {
            ("GET", None) => Response::json(200, job_json(&job)),
            ("POST", Some("cancel")) => {
                if !principal.role.allows_submit() {
                    return Response::error(403, "role view may not cancel");
                }
                if !can_manage(&principal, &job) {
                    return Response::error(403, "not the owner");
                }
                match exec::kill_job(&ctx.db, &ctx.cfg, id, &format!("api:{}", principal.name)) {
                    Ok(()) => {
                        ctx.wake.store(true, Ordering::SeqCst);
                        Response::json(200, serde_json::json!({"job_id": id, "state": "A", "exit_status": 130}))
                    }
                    Err(e) => Response::error(409, e),
                }
            }
            ("POST", Some("rerun")) => {
                if !principal.role.allows_submit() {
                    return Response::error(403, "role view may not rerun");
                }
                if !can_manage(&principal, &job) {
                    return Response::error(403, "not the owner");
                }
                match submit::rerun_job(&ctx.db, id, &format!("api:{}", principal.name)) {
                    Ok(()) => {
                        ctx.wake.store(true, Ordering::SeqCst);
                        Response::json(200, serde_json::json!({"job_id": id, "state": "Q"}))
                    }
                    Err(e) => Response::error(409, e),
                }
            }
            ("GET", Some("audit")) => {
                let limit = req
                    .query
                    .get("limit")
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(200)
                    .min(1000);
                match ctx.db.audit_rows(Some("jobs"), Some(id), None) {
                    Ok(rows) => {
                        let list: Vec<serde_json::Value> = rows
                            .iter()
                            .rev()
                            .take(limit)
                            .map(|r| serde_json::json!({
                                "at": r.at, "actor": r.actor, "action": r.action, "detail": r.detail
                            }))
                            .collect();
                        Response::json(200, serde_json::json!({"audit": list}))
                    }
                    Err(e) => Response::error(500, e),
                }
            }
            _ => Response::error(405, "method not allowed"),
        }
    } else {
        Response::error(404, "not found")
    }
}

fn serve_conn(mut stream: TcpStream, ctx: Arc<HttpCtx>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let deadline = Instant::now() + REQUEST_TIMEOUT;
    let req = match read_request(&mut stream, deadline) {
        Ok(r) => r,
        Err(e) => {
            let resp = Response::error(400, e);
            let _ = write_response(&mut stream, &resp);
            return;
        }
    };
    let resp = route(&ctx, &req);
    let _ = write_response(&mut stream, &resp);
}

fn write_response(stream: &mut TcpStream, resp: &Response) -> std::io::Result<()> {
    let reason = match resp.status {
        200 => "OK",
        201 => "Created",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Error",
    };
    let head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\n\r\n",
        resp.status,
        reason,
        resp.content_type,
        resp.body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(&resp.body)?;
    stream.flush()
}

/// Validate `--api-token-file` before the daemon reports ready. An invalid or
/// overly permissive token file must stop startup, not just the API thread.
pub fn validate_token_file(path: &str) -> Result<()> {
    load_tokens(path).map(|_| ())
}

/// Blocking HTTP server. Bind loopback unless the operator explicitly allowed
/// a public bind; TLS is expected to be terminated by a proxy in that case.
pub fn serve(listen: &str, allow_public: bool, ctx: Arc<HttpCtx>) -> Result<()> {
    let addr: SocketAddr = listen
        .parse()
        .map_err(|e| format!("invalid --http-listen {}: {}", listen, e))?;
    if !addr.ip().is_loopback() && !allow_public {
        return Err(format!(
            "refusing non-loopback HTTP bind {}; pass --allow-public-api to accept the risk",
            addr
        ));
    }
    // Fail at startup, not on the first request, when the token file is broken.
    load_tokens(&ctx.token_file)?;
    let listener = TcpListener::bind(addr).map_err(|e| format!("bind {}: {}", addr, e))?;
    for conn in listener.incoming() {
        let stream = match conn {
            Ok(s) => s,
            Err(e) => {
                eprintln!("jobqd: HTTP accept: {}", e);
                continue;
            }
        };
        let ctx = Arc::clone(&ctx);
        // Refuse rather than spawn an unbounded number of pre-auth threads.
        if ACTIVE_CONNECTIONS.fetch_add(1, Ordering::SeqCst) >= MAX_CONNECTIONS {
            ACTIVE_CONNECTIONS.fetch_sub(1, Ordering::SeqCst);
            let mut stream = stream;
            let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));
            let _ = write_response(&mut stream, &Response::error(503, "too many connections"));
            continue;
        }
        let spawned = std::thread::Builder::new()
            .name("jobq-http".into())
            .spawn(move || {
                let _guard = ConnGuard;
                serve_conn(stream, ctx);
            });
        if let Err(e) = spawned {
            // The guard lives inside the thread; decrement here when no
            // thread was started.
            ACTIVE_CONNECTIONS.fetch_sub(1, Ordering::SeqCst);
            eprintln!("jobqd: HTTP client thread: {}", e);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constant_time_comparison_rejects_length_and_content() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
    }

    #[test]
    fn target_and_query_are_decoded() {
        let (p, q) = split_target("/v1/jobs?state=Q%2CR&class=batch&owner=a+b");
        assert_eq!(p, "/v1/jobs");
        assert_eq!(q.get("state").map(String::as_str), Some("Q,R"));
        assert_eq!(q.get("owner").map(String::as_str), Some("a b"));
    }

    #[test]
    fn roles_are_strict() {
        assert!(!Role::View.allows_submit());
        assert!(Role::Submit.allows_submit());
        assert!(Role::Admin.is_admin());
        assert!(Role::parse("root").is_none());
    }
}
