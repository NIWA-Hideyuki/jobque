//! Terminal-state notifications: generic webhook (Slack-compatible), email.
//!
//! Delivery is best effort and bounded: the worker calls this only after the
//! job reached a terminal state, so a slow endpoint cannot hold a queue slot.
//! A webhook URL is restricted to http/https; an email address is rejected if
//! it contains a header separator. The daemon logs the attempt to audit_log
//! under `notify`, but never puts the payload or a secret in the audit row.

use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::db::Db;
use crate::exec::RunnerConfig;
use crate::model::Job;
use crate::util::{epoch_now, iso_to};

fn event_enabled(cfg: &RunnerConfig, event: &str) -> bool {
    if event == "dependency" {
        // A dependency finalization is still a failure; `--notify-on failure`
        // keeps the historic default working.
        return cfg.notify_on.iter().any(|e| e == "dependency" || e == "failure");
    }
    cfg.notify_on.iter().any(|e| e == event)
}

fn valid_webhook(url: &str) -> bool {
    (url.starts_with("http://") || url.starts_with("https://"))
        && !url.bytes().any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
}

fn valid_email(addr: &str) -> bool {
    !addr.is_empty()
        && !addr.contains('\n')
        && !addr.contains('\r')
        && addr.contains('@')
        && addr.len() <= 320
}

/// Defense in depth for the Subject header: even if a name reached the store
/// before validation was tightened, never let it terminate the header line.
fn header_safe(value: &str, max_chars: usize) -> String {
    value
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(max_chars)
        .collect()
}

fn payload(job: &Job, event: &str, reason: &str) -> serde_json::Value {
    let duration = match (job.started_at.as_deref().and_then(iso_to), job.finished_at.as_deref().and_then(iso_to)) {
        (Some(a), Some(b)) => (b - a).max(0),
        _ => 0,
    };
    let verb = match event {
        "success" => "succeeded",
        "dependency" => "failed (dependency)",
        "stuck" => "is stuck",
        _ => "failed",
    };
    let text = format!(
        "[jobque] {} {} (job {}, class {}, exit {}, attempt {}){}",
        job.job_name,
        verb,
        job.job_id,
        job.class,
        job.exit_status.map(|s| s.to_string()).unwrap_or_else(|| "-".into()),
        job.attempt,
        if reason.is_empty() { String::new() } else { format!(": {}", reason) }
    );
    serde_json::json!({
        "text": text,
        "event": event,
        "job_id": job.job_id,
        "name": job.job_name,
        "owner": job.owner,
        "class": job.class,
        "state": job.state.code(),
        "exit_status": job.exit_status,
        "attempt": job.attempt,
        "reason": reason,
        "started_at": job.started_at,
        "finished_at": job.finished_at,
        "duration_seconds": duration,
        "definition_id": job.definition_id,
        "array_id": job.array_id,
        "array_index": job.array_index,
    })
}

fn post_webhook(url: &str, body: &str) -> Result<(), String> {
    if !valid_webhook(url) {
        return Err("webhook must be an http(s) URL without whitespace".into());
    }
    let mut child = Command::new("curl")
        .args([
            "-sS",
            "--max-time",
            "5",
            "-X",
            "POST",
            "-H",
            "Content-Type: application/json",
            "--data-binary",
            "@-",
            url,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("curl: {}", e))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(body.as_bytes()).map_err(|e| e.to_string())?;
        stdin.write_all(b"\n").map_err(|e| e.to_string())?;
    }
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

fn send_email(addr: &str, job: &Job, event: &str, body: &str) -> Result<(), String> {
    if !valid_email(addr) {
        return Err("invalid notification email address".into());
    }
    let verb = match event {
        "success" => "succeeded",
        "dependency" => "failed (dependency)",
        "stuck" => "is stuck",
        _ => "failed",
    };
    let subject = format!(
        "[jobque] {} {} ({})",
        header_safe(&job.job_name, 160),
        verb,
        job.job_id
    );
    let mut child = Command::new("sendmail")
        .arg("-t")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("sendmail: {}", e))?;
    if let Some(mut stdin) = child.stdin.take() {
        let mail = format!(
            "To: {}\nSubject: {}\nContent-Type: text/plain; charset=UTF-8\n\n{}\n",
            addr, subject, body
        );
        if let Err(e) = stdin.write_all(mail.as_bytes()) {
            drop(stdin);
            let _ = child.kill();
            let _ = child.wait();
            return Err(e.to_string());
        }
    }
    let status = {
        // sendmail can block forever (stuck MTA/queue); deps::scan calls this
        // synchronously from the daemon's main loop, so bound the wait.
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match child.try_wait() {
                Ok(Some(s)) => break s,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err("sendmail: timed out after 10s".into());
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(e) => return Err(format!("sendmail: {}", e)),
            }
        }
    };
    if status.success() {
        Ok(())
    } else {
        let mut err = String::new();
        if let Some(mut stderr) = child.stderr.take() {
            let _ = stderr.read_to_string(&mut err);
        }
        Err(err.trim().to_string())
    }
}

/// Dispatch every configured channel for one terminal transition. Returns one
/// line per attempted target for the audit detail. An endpoint failure never
/// changes the job state.
pub fn dispatch(
    db: &Db,
    cfg: &RunnerConfig,
    job: &Job,
    success: bool,
    reason: &str,
) -> Vec<String> {
    let event = if success { "success" } else { "failure" };
    dispatch_event(db, cfg, job, event, reason)
}

/// Dispatch a named event (`success`, `failure`, `dependency`, `stuck`).
pub fn dispatch_event(
    db: &Db,
    cfg: &RunnerConfig,
    job: &Job,
    event: &str,
    reason: &str,
) -> Vec<String> {
    if !event_enabled(cfg, event) {
        return Vec::new();
    }
    let value = payload(job, event, reason);
    let body = serde_json::to_string(&value).unwrap_or_else(|_| "{}".into());
    let mut notes = Vec::new();
    if let Some(url) = cfg.notify_webhook.as_deref().filter(|u| !u.is_empty()) {
        let target = url.split('?').next().unwrap_or(url).to_string();
        match post_webhook(url, &body) {
            Ok(()) => notes.push(format!("webhook {}: ok", target)),
            Err(e) => notes.push(format!("webhook {}: {}", target, e)),
        }
    }
    if let Some(addr) = cfg.notify_email.as_deref().filter(|a| !a.is_empty()) {
        match send_email(addr, job, event, &body) {
            Ok(()) => notes.push(format!("email {}: ok", addr)),
            Err(e) => notes.push(format!("email {}: {}", addr, e)),
        }
    }
    if !notes.is_empty() {
        let detail = serde_json::json!({
            "event": event,
            "at": epoch_now(),
            "results": notes,
        });
        let _ = db.audit("worker", "notify", "jobs", &job.job_id, &detail.to_string());
    }
    notes
}

#[cfg(test)]
mod tests {
    use super::header_safe;

    #[test]
    fn subject_header_stays_on_one_line() {
        assert_eq!(header_safe("evil\nBcc: attacker@example.com", 160), "evil Bcc: attacker@example.com");
        assert_eq!(header_safe("a\r\nb", 160), "a  b");
        let long = header_safe(&"x".repeat(500), 160);
        assert_eq!(long.chars().count(), 160);
    }
}
