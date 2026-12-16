//! CLI argument definitions shared by the three binaries.
use clap::{Parser, Subcommand};
use crate::model::{DEFAULT_CATALOG, DEFAULT_DB, DEFAULT_METRICS, DEFAULT_ROOT, DEFAULT_SOCK, VERSION};

/// L1: clap has no ranged parser for f64; validate --poll-interval ourselves.
fn parse_poll_interval(s: &str) -> std::result::Result<f64, String> {
    let v: f64 = s.parse().map_err(|_| format!("--poll-interval out of range 0.2..60: {}", s))?;
    if !(0.2f64..=60.0f64).contains(&v) {
        return Err(format!("--poll-interval out of range 0.2..60: {}", s));
    }
    Ok(v)
}

fn parse_dep_scan_interval(s: &str) -> std::result::Result<f64, String> {
    let v: f64 = s.parse().map_err(|_| format!("--dep-scan-interval out of range 0.2..3600: {}", s))?;
    if !(0.2f64..=3600.0f64).contains(&v) {
        return Err(format!("--dep-scan-interval out of range 0.2..3600: {}", s));
    }
    Ok(v)
}

#[derive(Parser, Debug)]
#[command(name = "jobqd", version = VERSION, about = "jobque scheduler / worker daemon")]
pub struct DaemonArgs {
    #[arg(long, default_value = DEFAULT_DB)] pub db: String,
    #[arg(long, default_value = DEFAULT_SOCK)] pub socket: String,
    #[arg(long = "admin-uid")] pub admin_uid: Vec<u32>,
    #[arg(long = "poll-interval", default_value_t = 1.0,
          value_parser = parse_poll_interval)]
    pub poll_interval: f64,
    #[arg(long = "drain-timeout", default_value_t = 300,
          value_parser = clap::value_parser!(i64).range(1i64..=86400i64))]
    pub drain_timeout: i64,
    #[arg(long = "busy-timeout", default_value_t = 5000,
          value_parser = clap::value_parser!(i64).range(0i64..=600000i64))]
    pub busy_timeout: i64,
    #[arg(long, default_value = DEFAULT_METRICS)] pub metrics: String,
    #[arg(long = "catalog-dir", default_value = DEFAULT_CATALOG)] pub catalog_dir: String,
    #[arg(long = "allowed-root")] pub allowed_root: Vec<String>,
    #[arg(long)] pub persist_cursor: bool,
    #[arg(long = "audit-days", default_value_t = 90)] pub audit_days: i64,
    /// Permit the local test runner (JOBQUE_RUNNER=local); off by default.
    #[arg(long = "allow-local-runner", default_value_t = false)] pub allow_local_runner: bool,
    #[arg(long = "allowed-image")] pub allowed_image: Vec<String>,
    #[arg(long = "image-allowlist")] pub image_allowlist: Option<String>,
    #[arg(long = "allow-public-ports", default_value_t = false)] pub allow_public_ports: bool,
    /// Disable runtime image allowlist additions made via `jobqtop image add`.
    #[arg(long = "no-user-images", default_value_t = false)] pub no_user_images: bool,
    #[arg(long = "container-uid")] pub container_uid: Option<u32>,
    #[arg(long = "container-gid")] pub container_gid: Option<u32>,
    #[arg(long = "allow-root", default_value_t = false)] pub allow_root: bool,
    /// HTTP API listen address (e.g. 127.0.0.1:8765). Disabled when omitted.
    #[arg(long = "http-listen")] pub http_listen: Option<String>,
    /// JSON token file used by the HTTP API. Required with --http-listen.
    #[arg(long = "api-token-file")] pub api_token_file: Option<String>,
    /// Permit binding the HTTP API to a non-loopback address (use a TLS proxy).
    #[arg(long = "allow-public-api", default_value_t = false)] pub allow_public_api: bool,
    /// POST terminal-state notifications here (Slack-compatible JSON body).
    #[arg(long = "notify-webhook")] pub notify_webhook: Option<String>,
    /// Send terminal-state notifications by mail through sendmail(8).
    #[arg(long = "notify-email")] pub notify_email: Option<String>,
    /// Comma-separated events: success,failure (default failure).
    #[arg(long = "notify-on", default_value = "failure")] pub notify_on: String,
    /// Max running jobs per owner (0 = unlimited).
    #[arg(long = "max-running-per-owner", default_value_t = 0,
          value_parser = clap::value_parser!(i64).range(0i64..=1000000i64))]
    pub max_running_per_owner: i64,
    /// Max active jobs (running + queued) per owner (0 = unlimited).
    #[arg(long = "max-active-per-owner", alias = "max-queued-per-owner", default_value_t = 0,
          value_parser = clap::value_parser!(i64).range(0i64..=1000000i64))]
    pub max_active_per_owner: i64,
    /// Directory of secret files referenced by `steps[].secrets`.
    #[arg(long = "secrets-dir")] pub secrets_dir: Option<String>,
    /// How often the daemon evaluates dependency edges (seconds).
    #[arg(long = "dep-scan-interval", default_value_t = 5.0,
          value_parser = parse_dep_scan_interval)]
    pub dep_scan_interval: f64,
    /// Grace period before a dead `after` edge is finalized (seconds).
    #[arg(long = "dep-grace-seconds", default_value_t = 30,
          value_parser = clap::value_parser!(i64).range(0i64..=86400i64))]
    pub dep_grace_seconds: i64,
    /// Report dependency dead edges but never finalize a waiting job.
    #[arg(long = "no-dep-auto-fail", default_value_t = false)]
    pub no_dep_auto_fail: bool,
}

/// The former jobqctl subcommands. With no subcommand jobqtop starts the TUI;
/// with one it runs the same control operation as a plain CLI.
#[derive(Subcommand, Debug)]
pub enum CtlCmd {
    /// Validate and submit a YAML definition
    Submit {
        file: String,
        #[arg(long = "def-id")] def_id: Option<String>,
        /// Allow `after` to name an already failed/cancelled job.
        #[arg(long = "allow-dead-deps", default_value_t = false)] allow_dead_deps: bool,
    },
    /// List jobs
    List { #[arg(long)] state: Option<String>, #[arg(long)] class: Option<String> },
    /// Show scheduling explanation for a job, or validate a definition
    Explain {
        job_id: Option<String>,
        #[arg(long = "dry-run", value_name = "YAML")]
        dry_run: Option<String>,
    },
    /// Validate a definition without inserting anything
    DryRun { file: String },
    /// Show audit history for a job or definition
    History { target: String, #[arg(long)] def: bool },
    /// Copy the DB after a WAL checkpoint
    Backup { path: Option<String> },
    /// Restore a backup (requires jobqd stopped)
    Restore { path: String },
    /// List classes and their limits
    Queues,
    /// Show jobs waiting on dependency edges and any dependency cycles
    Deps,
    /// Manage user-added image allowlist entries
    Image { #[command(subcommand)] op: ImageOp },
}

#[derive(Subcommand, Debug)]
pub enum ImageOp {
    /// List the user-added entries
    List,
    /// Allow an image (docker reference like `ubuntu:22.04`, or `repo:*`)
    Add { image: String },
    /// Revoke a user-added entry
    Remove { image: String },
}

#[derive(Parser, Debug)]
#[command(name = "jobqtop", version = VERSION, about = "jobque terminal UI and control CLI")]
pub struct TopArgs {
    // Global so `--db`, `--allowed-root` and friends work on either side of a
    // control subcommand, as they did with the standalone control CLI.
    #[arg(short = 'd', long = "delay", default_value_t = 10, global = true,
          value_parser = clap::value_parser!(i32).range(1i64..=100i64))]
    pub delay: i32,
    #[arg(short = 'C', long = "no-color", global = true)] pub no_color: bool,
    #[arg(long, global = true)] pub readonly: bool,
    #[arg(short = 'f', long = "file", global = true)] pub file: Option<String>,
    #[arg(long = "catalog-dir", global = true, default_value = DEFAULT_CATALOG)] pub catalog_dir: String,
    #[arg(long, global = true, default_value = DEFAULT_DB)] pub db: String,
    #[arg(long, global = true, default_value = DEFAULT_SOCK)] pub socket: String,
    #[arg(long = "allowed-root", global = true, default_value = DEFAULT_ROOT)] pub allowed_root: Vec<String>,
    #[arg(long = "allowed-image", global = true)] pub allowed_image: Vec<String>,
    #[arg(long = "image-allowlist", global = true)] pub image_allowlist: Option<String>,
    #[arg(long = "allow-public-ports", global = true, default_value_t = false)] pub allow_public_ports: bool,
    /// Match jobqd's --no-user-images policy when validating.
    #[arg(long = "no-user-images", global = true, default_value_t = false)] pub no_user_images: bool,
    #[command(subcommand)] pub cmd: Option<CtlCmd>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn top_allowed_root_defaults_to_home_srv() {
        let a = TopArgs::try_parse_from(["jobqtop"]).expect("parse");
        assert_eq!(a.allowed_root, vec![DEFAULT_ROOT.to_string()]);
    }

    #[test]
    fn top_allowed_root_override_replaces_default() {
        let a = TopArgs::try_parse_from(["jobqtop", "--allowed-root", "/tmp/root"]).expect("parse");
        assert_eq!(a.allowed_root, vec!["/tmp/root".to_string()]);
        // The default must not be appended next to a subcommand either.
        let b = TopArgs::try_parse_from(["jobqtop", "--allowed-root", "/tmp/root", "list"]).expect("parse");
        assert_eq!(b.allowed_root, vec!["/tmp/root".to_string()]);
    }
}
