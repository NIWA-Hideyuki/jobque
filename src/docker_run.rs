//! Parsing of the optional raw `docker run` argument line in a Job definition.
//!
//! The `run` field carries `docker run` arguments (without the `docker run`
//! prefix). Ordinary docker run options are passed to the docker CLI verbatim;
//! options that would let the definition escape jobque's sandbox or inject
//! host state are rejected by [`validate_options`] (privilege/capability
//! escalation, host namespaces, host mounts and host files, port publication,
//! root containers). The parser only does what jobque itself needs:
//!
//! * split the line into option tokens / image / command, so the image can be
//!   checked against the image allowlist and merged with the `image` and
//!   `command` fields;
//! * read `-i`/`--interactive`, `-t`/`--tty` and `-d`/`--detach`, because a
//!   non-detached `-it` job needs a pty on the docker CLI's stdin and a
//!   detached container must be tracked as a service job.
//!
//! Splitting needs the option arity (which options consume the next word), so
//! a table of docker run options is kept here. It is not a whitelist: an
//! unknown long option is treated as value-less unless written as
//! `--name=value`. The string is tokenized with shell-like quoting, but never
//! expanded: `$VAR`, backticks and `$(...)` are literal, and no shell is
//! involved. Error messages therefore only cover structural problems
//! (empty line, unterminated quote); semantic problems are reported by docker.

/// Parsed contents of a `run` line.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunLine {
    /// Option tokens exactly as written (a leading `docker run` is stripped).
    /// Emitted to docker unchanged, in this order.
    pub options: Vec<String>,
    /// Image when the line carries it (otherwise the `image` field is used).
    pub image: Option<String>,
    /// Command when the line carries it (otherwise the `command` field is used).
    pub command: Vec<String>,
    pub interactive: bool,
    pub tty: bool,
    /// Detach (`-d`/`--detach`). A step that detaches needs jobque to track
    /// the container, so the definition is promoted to a service job.
    pub detach: bool,
}

/// Long docker run options that consume the following word as their value.
/// Used only to locate the image token, not to accept or reject anything.
const LONG_WITH_VALUE: &[&str] = &[
    "add-host",
    "annotation",
    "attach",
    "blkio-weight",
    "blkio-weight-device",
    "cap-add",
    "cap-drop",
    "cgroup-parent",
    "cgroupns",
    "cidfile",
    "cpu-count",
    "cpu-percent",
    "cpu-period",
    "cpu-quota",
    "cpu-rt-period",
    "cpu-rt-runtime",
    "cpu-shares",
    "cpus",
    "cpuset-cpus",
    "cpuset-mems",
    "detach-keys",
    "device",
    "device-cgroup-rule",
    "device-read-bps",
    "device-read-iops",
    "device-write-bps",
    "device-write-iops",
    "dns",
    "dns-opt",
    "dns-option",
    "dns-search",
    "domainname",
    "entrypoint",
    "env",
    "env-file",
    "expose",
    "gpus",
    "group-add",
    "health-cmd",
    "health-interval",
    "health-retries",
    "health-start-interval",
    "health-start-period",
    "health-timeout",
    "hostname",
    "ip",
    "ip6",
    "ipc",
    "isolation",
    "kernel-memory",
    "label",
    "label-file",
    "link",
    "link-local-ip",
    "log-driver",
    "log-opt",
    "mac-address",
    "memory",
    "memory-reservation",
    "memory-swap",
    "memory-swappiness",
    "mount",
    "name",
    "network",
    "net",
    "net-alias",
    "network-alias",
    "oom-score-adj",
    "pid",
    "pids-limit",
    "platform",
    "publish",
    "pull",
    "restart",
    "runtime",
    "security-opt",
    "shm-size",
    "stop-signal",
    "stop-timeout",
    "storage-opt",
    "sysctl",
    "tmpfs",
    "ulimit",
    "user",
    "userns",
    "uts",
    "volume",
    "volume-driver",
    "volumes-from",
    "workdir",
];

/// Short docker run flags that take a value (`-e FOO=bar`, `-eFOO=bar`).
const SHORT_WITH_VALUE: &str = "acehlmpuvw";

/// Split a line into shell-like words. Single and double quotes group spaces;
/// backslash escapes the next character. No expansion is performed.
fn tokenize(input: &str) -> Result<Vec<String>, String> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum State {
        Plain,
        Single,
        Double,
    }

    let mut tokens: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut started = false;
    let mut state = State::Plain;
    let mut chars = input.chars().peekable();

    while let Some(c) = chars.next() {
        match state {
            State::Plain => match c {
                '\'' | '"' => {
                    state = if c == '\'' {
                        State::Single
                    } else {
                        State::Double
                    };
                    started = true;
                }
                '\\' => match chars.next() {
                    Some(escaped) => {
                        cur.push(escaped);
                        started = true;
                    }
                    None => {
                        cur.push('\\');
                        started = true;
                    }
                },
                ch if ch.is_whitespace() => {
                    if started {
                        tokens.push(std::mem::take(&mut cur));
                        started = false;
                    }
                }
                _ => {
                    cur.push(c);
                    started = true;
                }
            },
            State::Single => {
                if c == '\'' {
                    state = State::Plain;
                } else {
                    cur.push(c);
                }
            }
            State::Double => match c {
                '"' => state = State::Plain,
                '\\' => match chars.peek().copied() {
                    Some('"') | Some('\\') => {
                        cur.push(chars.next().unwrap());
                    }
                    _ => cur.push('\\'),
                },
                _ => cur.push(c),
            },
        }
    }

    if state != State::Plain {
        return Err("unterminated quote in run line".into());
    }
    if started {
        tokens.push(cur);
    }
    Ok(tokens)
}

/// Validate a named-volume spec for the `steps[].volumes` array and return it
/// unchanged.
///
/// Only named volumes are accepted (`NAME:CONTAINER[:ro|rw]`). This field
/// exists for operator-friendly declarations; a raw `run -v` is passed to
/// docker as written and may use a host path, exactly like `docker run`.
pub(crate) fn parse_volume(spec: &str) -> Result<String, String> {
    let parts: Vec<&str> = spec.split(':').collect();
    let (source, dest, mode) = match parts.as_slice() {
        [source, dest] => (*source, *dest, None),
        [source, dest, mode] => (*source, *dest, Some(*mode)),
        _ => {
            return Err(format!(
                "volume '{spec}' must be NAME:CONTAINER[:ro|rw] (use a run line for a host path)"
            ))
        }
    };
    if source.is_empty() || dest.is_empty() {
        return Err(format!(
            "volume '{spec}' has an empty name or container path"
        ));
    }
    if source.starts_with('/')
        || source.starts_with("./")
        || source.starts_with("../")
        || source.starts_with('~')
        || source.contains('\\')
        || source.contains('/')
    {
        return Err(format!(
            "volume '{spec}' uses a host path; `volumes` takes named volumes only (write a run line for a bind mount)"
        ));
    }
    let mut name_chars = source.chars();
    let first = name_chars.next().expect("checked non-empty");
    if !first.is_ascii_alphanumeric()
        || !name_chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
    {
        return Err(format!(
            "volume name '{source}' must start with an alphanumeric character and contain only [A-Za-z0-9_.-]"
        ));
    }
    if !dest.starts_with('/') {
        return Err(format!(
            "volume container path in '{spec}' must start with '/'"
        ));
    }
    if let Some(mode) = mode {
        if mode != "ro" && mode != "rw" {
            return Err(format!("volume mode in '{spec}' must be 'ro' or 'rw'"));
        }
    }
    Ok(spec.to_string())
}

/// Validate `-u`/`--user`: numeric `uid:gid`, uid 0 rejected. A raw option
/// list must not turn the container into root over jobque's mounts.
fn parse_user(spec: &str) -> Result<(), String> {
    let invalid = || format!("-u/--user '{spec}' must be a numeric uid:gid (e.g. 1000:1000)");
    let (uid, gid) = spec.split_once(':').ok_or_else(invalid)?;
    if gid.contains(':') {
        return Err(invalid());
    }
    let uid: u32 = uid.parse().map_err(|_| invalid())?;
    let _gid: u32 = gid.parse().map_err(|_| invalid())?;
    if uid == 0 {
        return Err(format!(
            "-u/--user '{spec}': uid 0 (root) is not allowed from a job definition; \
             set the container user on the jobqd side"
        ));
    }
    Ok(())
}

/// Validate `--env`: a literal `KEY=VALUE` assignment with the same key
/// rules as the `environment` field. `KEY` without `=` would copy the value
/// from the docker CLI's environment (the daemon's secrets).
fn validate_env_assignment(spec: &str) -> Result<(), String> {
    let (key, _) = spec
        .split_once('=')
        .ok_or_else(|| format!("-e/--env '{spec}' must be KEY=VALUE"))?;
    let mut chars = key.chars();
    let ok = matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
    if !ok {
        return Err(format!(
            "-e/--env key '{key}' must match [A-Za-z_][A-Za-z0-9_]*"
        ));
    }
    if key.starts_with("JOBQUE_") {
        return Err(format!(
            "-e/--env key '{key}' uses the reserved JOBQUE_ prefix"
        ));
    }
    Ok(())
}

/// Validate `--label`: jobque owns the lowercase `jobque.` namespace for its
/// container tracking labels (`jobque.job_id`, `jobque.attempt`). Docker keeps
/// the last value of a repeated label, and a definition's options are emitted
/// after jobque's, so an unchecked label would let a definition spoof its
/// identity to the orphan reaper and to label-based tooling.
fn validate_label_assignment(spec: &str) -> Result<(), String> {
    let key = spec.split_once('=').map(|(k, _)| k).unwrap_or(spec).trim();
    if key.to_ascii_lowercase().starts_with("jobque.") {
        return Err(format!(
            "--label '{spec}' uses the reserved 'jobque.' prefix (jobque owns the container tracking labels)"
        ));
    }
    Ok(())
}

/// Reject docker run options that would let a definition escape jobque's
/// sandbox or inject host state.
///
/// Ordinary options are allowed (`-e`, `-w`, `--hostname`, `--entrypoint`,
/// `--cap-drop`, a named `-v`, `--pull`, ...).
/// These are refused:
///
/// * privilege/capability escalation: `--privileged`, `--cap-add`,
///   `--security-opt`, `--device`, `--device-cgroup-rule`, `--group-add`,
///   `--runtime`
/// * host namespaces: `--network host` / `container:` / `service:`,
///   `--pid|--ipc|--uts|--cgroupns host`, any `--userns`
/// * host mounts and host file access: a `-v`/`--volume` host path,
///   `--mount`, `--volume-driver`, `--volumes-from`, `--env-file`,
///   `--label-file`, `--cidfile`, and `--use-api-socket` (it bind-mounts the
///   host Docker API socket into the container)
/// * cross-container namespace joins: `--pid container:` / `--ipc container:`
///   (and `--ipc shareable`, which makes the container a joinable donor)
/// * port publication (`-p`, `-P`, `--publish`): the `ports` field owns the
///   public-bind policy
/// * host-side log sinks (`--log-driver`, `--log-opt`) and tracking label
///   spoofing (`--label jobque.*`)
/// * root containers (`-u 0:0`), `--restart` (jobque owns the lifecycle) and
///   `--gpus` (use the step's `resources.gpu`)
///
/// The line is argv, never a shell, so shell metacharacters in values are
/// literal; this validation is about docker-level injection.
fn validate_options(options: &[String]) -> Result<(), String> {
    let mut i = 0;
    while i < options.len() {
        let token = &options[i];
        if let Some(rest) = token.strip_prefix("--") {
            let (name, inline) = match rest.split_once('=') {
                Some((n, v)) => (n, Some(v)),
                None => (rest, None),
            };
            let takes_value = LONG_WITH_VALUE.contains(&name);
            let value = inline.or_else(|| {
                if takes_value {
                    options.get(i + 1).map(String::as_str)
                } else {
                    None
                }
            });
            let flag = format!("--{name}");
            let deny = |why: &str| Err(format!("docker run option '{flag}' is not allowed: {why}"));
            match name {
                "privileged" | "cap-add" | "security-opt" | "device"
                | "device-cgroup-rule" | "group-add" | "runtime" => {
                    return deny("it can raise privileges or reach host devices (jobque keeps the sandbox)");
                }
                "mount" | "volume-driver" | "volumes-from" | "env-file" | "label-file"
                | "cidfile" => {
                    return deny("host paths and host files are not allowed (use a named volume or inputs/outputs dsn)");
                }
                // Docker 27+ bind-mounts the host Docker API socket into the
                // container; the socket is root-equivalent control of the
                // host, so it is a host file like any other bind mount.
                "use-api-socket" => {
                    return deny("the host Docker API socket is not allowed (host files are out of scope for a definition)");
                }
                // The log driver runs on the daemon side and writes to a sink
                // the definition would pick (unix socket, TCP/UDP syslog),
                // which is host state injection, not container configuration.
                "log-driver" | "log-opt" => {
                    return deny("host log drivers are not configurable from a definition");
                }
                "publish" | "publish-all" => {
                    return deny("port publication is controlled by the `ports` field (public bind policy)");
                }
                "restart" => return deny("jobque owns the container lifecycle"),
                "gpus" => return deny("use the step's `resources.gpu`"),
                // jobque applies mandatory resource limits; letting a run line
                // repeat them would win (docker keeps the last value) and
                // disable the caps (for example `--memory 0 --pids-limit -1`).
                "cpus" | "memory" | "memory-swap" | "pids-limit" | "storage-opt" => {
                    return deny("resource limits are controlled by the `resources` field and jobque's mandatory defaults");
                }
                "oom-kill-disable" => {
                    return deny("disabling the OOM killer would let a job hang the host");
                }
                "network" | "net" => {
                    if let Some(v) = value {
                        if v == "host" || v.starts_with("container:") || v.starts_with("service:") {
                            return deny("host/container network namespaces are not allowed; use `network: bridge`");
                        }
                    }
                }
                // Joining another container's PID namespace exposes its
                // processes and /proc/<pid>/root (container names are
                // predictable: jq_<seq>_<attempt>_<step>). Only the private
                // default is allowed.
                "pid" => {
                    if let Some(v) = value {
                        if v == "host" || v.starts_with("container:") {
                            return deny("host and other containers' PID namespaces are not allowed");
                        }
                    }
                }
                // `shareable` is the donor half of a cross-container IPC join,
                // so it is denied together with `container:`.
                "ipc" => {
                    if let Some(v) = value {
                        if v == "host" || v == "shareable" || v.starts_with("container:") {
                            return deny("host and other containers' IPC namespaces are not allowed");
                        }
                    }
                }
                "uts" | "cgroupns" => {
                    if value == Some("host") {
                        return deny("host namespaces are not allowed");
                    }
                }
                "userns" => return deny("user namespaces are not configurable from a definition"),
                "user" => {
                    let v = value.ok_or_else(|| "--user needs a value".to_string())?;
                    parse_user(v)?;
                }
                "volume" => {
                    let v = value.ok_or_else(|| "--volume needs a value".to_string())?;
                    parse_volume(v)?;
                }
                "env" => {
                    if let Some(v) = value {
                        validate_env_assignment(v)?;
                    }
                }
                "label" => {
                    let v = value.ok_or_else(|| "--label needs a value".to_string())?;
                    validate_label_assignment(v)?;
                }
                _ => {}
            }
            i += if inline.is_none() && takes_value { 2 } else { 1 };
            continue;
        }

        // Short options and clusters (-itd, -eFOO=bar, -p 80:80, ...).
        let mut consume_next = false;
        for (pos, ch) in token.char_indices().skip(1) {
            if ch == 'p' || ch == 'P' {
                return Err(
                    "docker run option '-p' is not allowed: port publication is controlled by the `ports` field"
                        .to_string(),
                );
            }
            if SHORT_WITH_VALUE.contains(ch) {
                let attached = &token[pos + ch.len_utf8()..];
                let value = if attached.is_empty() {
                    options.get(i + 1).map(String::as_str)
                } else {
                    Some(attached)
                };
                match ch {
                    'v' => {
                        let v = value.ok_or_else(|| "-v needs a NAME:CONTAINER value".to_string())?;
                        parse_volume(v)?;
                    }
                    'u' => {
                        let v = value.ok_or_else(|| "-u needs a numeric uid:gid value".to_string())?;
                        parse_user(v)?;
                    }
                    'e' => {
                        if let Some(v) = value {
                            validate_env_assignment(v)?;
                        }
                    }
                    _ => {}
                }
                consume_next = attached.is_empty();
                break;
            }
        }
        i += if consume_next { 2 } else { 1 };
    }
    Ok(())
}

/// Number of words an option token consumes (`1` or `2`), used only to find
/// where the option list ends and the image begins.
fn words_consumed(token: &str) -> usize {
    if let Some(rest) = token.strip_prefix("--") {
        if rest.contains('=') {
            return 1;
        }
        return if LONG_WITH_VALUE.contains(&rest) { 2 } else { 1 };
    }
    // Short cluster: scan letters until one takes a value. `-it`, `-dit`
    // stay one word; `-e FOO` and `-p 80:80` take the next one; `-eFOO=bar`
    // carries its value in the same word.
    for (pos, ch) in token.char_indices().skip(1) {
        if SHORT_WITH_VALUE.contains(ch) {
            return if pos + ch.len_utf8() == token.len() { 2 } else { 1 };
        }
    }
    1
}

/// Read the flags jobque reacts to (`-i`, `-t`, `-d`). Everything else is
/// passed through untouched.
fn read_flags(options: &[String]) -> (bool, bool, bool) {
    let (mut interactive, mut tty, mut detach) = (false, false, false);
    for token in options {
        if let Some(rest) = token.strip_prefix("--") {
            let (name, value) = match rest.split_once('=') {
                Some((n, v)) => (n, Some(v)),
                None => (rest, None),
            };
            let on = value.map(|v| v != "false").unwrap_or(true);
            match name {
                "interactive" => interactive = on,
                "tty" => tty = on,
                "detach" => detach = on,
                _ => {}
            }
            continue;
        }
        if token == "-" || !token.starts_with('-') {
            continue;
        }
        for ch in token[1..].chars() {
            match ch {
                'i' => interactive = true,
                't' => tty = true,
                'd' => detach = true,
                c if SHORT_WITH_VALUE.contains(c) => break,
                _ => {}
            }
        }
    }
    (interactive, tty, detach)
}

/// Parse a `docker run` argument line (the text after `docker run`).
///
/// Accepts an optional leading `docker run`, option words before the image,
/// and the image plus an optional command after them. Options are returned
/// verbatim in [`RunLine::options`] after the security check in
/// [`validate_options`].
pub fn parse(line: &str) -> Result<RunLine, String> {
    let tokens = tokenize(line)?;
    let start = if tokens.len() >= 2 && tokens[0] == "docker" && tokens[1] == "run" {
        2
    } else {
        0
    };
    if tokens.len() <= start {
        return Err("run line is empty".into());
    }

    let mut i = start;
    let mut options_end = tokens.len();
    loop {
        let Some(token) = tokens.get(i) else { break };
        if token == "--" {
            options_end = i;
            i += 1;
            break;
        }
        if token == "-" || !token.starts_with('-') {
            options_end = i;
            break;
        }
        i += words_consumed(token).min(tokens.len() - i).max(1);
    }

    let mut run = RunLine::default();
    run.options = tokens[start..options_end].to_vec();
    (run.interactive, run.tty, run.detach) = read_flags(&run.options);
    validate_options(&run.options)?;
    run.image = tokens.get(i).cloned();
    run.command = tokens.get(i + 1..).unwrap_or(&[]).to_vec();
    Ok(run)
}

#[cfg(test)]
mod tests {
    use super::parse;

    #[test]
    fn parses_combined_flags_image_and_command() {
        let r = parse("-i -v vol:/vol2 -v v3:/v4 imagen bash").unwrap();
        assert!(r.interactive);
        assert!(!r.tty);
        assert_eq!(
            r.options,
            vec![
                "-i".to_string(),
                "-v".to_string(),
                "vol:/vol2".to_string(),
                "-v".to_string(),
                "v3:/v4".to_string()
            ]
        );
        assert_eq!(r.image.as_deref(), Some("imagen"));
        assert_eq!(r.command, vec!["bash".to_string()]);
    }

    #[test]
    fn parses_itd_and_long_flags() {
        let r = parse("-itd alpine sleep infinity").unwrap();
        assert!(r.interactive && r.tty && r.detach);
        assert_eq!(r.options, vec!["-itd".to_string()]);
        assert_eq!(r.image.as_deref(), Some("alpine"));

        let r = parse("-i -t --detach alpine ls").unwrap();
        assert!(r.interactive && r.tty && r.detach);
        assert!(parse("--detach=false alpine ls").unwrap().detach == false);
    }

    #[test]
    fn accepts_docker_run_prefix_and_long_flags() {
        let r = parse("docker run --interactive --volume=data:/data:ro imagen ls -l").unwrap();
        assert!(r.interactive);
        assert!(!r.tty);
        assert_eq!(r.image.as_deref(), Some("imagen"));
        assert_eq!(r.command, vec!["ls".to_string(), "-l".to_string()]);
    }

    #[test]
    fn accepts_options_only_line() {
        let r = parse("-v name:/path").unwrap();
        assert!(r.image.is_none());
        assert!(r.command.is_empty());
        assert_eq!(r.options, vec!["-v".to_string(), "name:/path".to_string()]);
    }

    #[test]
    fn value_taking_options_do_not_swallow_the_wrong_token() {
        // The image follows the option value, not the option.
        let r = parse("--env FOO=bar --hostname web --entrypoint /bin/sh imagen ls").unwrap();
        assert_eq!(r.image.as_deref(), Some("imagen"));
        assert_eq!(r.command, vec!["ls".to_string()]);
        assert_eq!(r.options.len(), 6);

        // Attached short values stay in one word.
        let r = parse("-eFOO=bar -u1000:1000 imagen id").unwrap();
        assert_eq!(r.image.as_deref(), Some("imagen"));
        assert_eq!(r.command, vec!["id".to_string()]);

        // A cluster stops at the value-taking letter; the cluster is one word
        // and its value is the next word.
        let r = parse("-itw /work imagen sh").unwrap();
        assert!(r.interactive && r.tty);
        assert_eq!(r.image.as_deref(), Some("imagen"));
    }

    #[test]
    fn ordinary_docker_options_are_accepted() {
        let r = parse(
            "--env FOO=bar --hostname web --cap-drop NET_RAW \
             --network bridge --pull missing -v data:/data:ro -w /work imagen",
        )
        .unwrap();
        assert_eq!(r.image.as_deref(), Some("imagen"));
        assert_eq!(r.options.len(), 14);
    }

    #[test]
    fn injection_options_are_rejected() {
        // Privilege/capability escalation, host namespaces, host mounts and
        // host files, port publication, root containers, lifecycle and device
        // ownership all stay with jobque / the operator.
        for bad in [
            "--privileged",
            "--privileged=true",
            "--cap-add SYS_ADMIN",
            "--security-opt seccomp=unconfined",
            "--device /dev/sda",
            "--device-cgroup-rule c 1:3 rwm",
            "--group-add 0",
            "--runtime runc",
            "--network host",
            "--net=host",
            "--network container:abc",
            "--pid host",
            "--ipc=host",
            "--uts=host",
            "--cgroupns=host",
            "--userns=host",
            "--mount type=bind,src=/etc,dst=/etc",
            "--volume-driver local",
            "--volumes-from other",
            "--env-file /etc/passwd",
            "--label-file /etc/passwd",
            "--cidfile /tmp/x",
            "-p 80:80",
            "--publish 80:80",
            "-P",
            "--publish-all",
            "-v /host:/ctr",
            "-v ./rel:/ctr",
            "-v ~:/ctr",
            "--volume=/etc:/etc",
            "-u 0:0",
            "-u 0:1000",
            "--user=root:root",
            "-u 1000",
            "--restart always",
            "--gpus all",
            "--pids-limit -1",
            "--memory 0",
            "--memory-swap 0",
            "--cpus 8",
            "--storage-opt size=10g",
            "--oom-kill-disable",
            "-e NOVALUE",
            "-e 'JOBQUE_OUTPUT_PATH=/x'",
            "-e '1BAD=x'",
            "-ivt x:/y",
            // Host Docker API socket (root-equivalent) and host log sinks.
            "--use-api-socket",
            "--use-api-socket=true",
            "--log-driver syslog",
            "--log-opt syslog-address=unix:///dev/log",
            // Cross-container namespace joins. Jobque container names are
            // predictable (jq_<seq>_<attempt>_<step>).
            "--pid container:jq_1_1_0",
            "--pid=container:jq_1_1_0",
            "--ipc container:jq_1_1_0",
            "--ipc shareable",
            "--ipc=shareable",
            // Tracking labels are owned by jobque; docker keeps the last
            // occurrence, so a definition could spoof them.
            "--label jobque.job_id=1",
            "--label=jobque.attempt=2",
            "--label JOBQUE.JOB_ID=1",
            "--label jobque.job_id",
        ] {
            assert!(parse(bad).is_err(), "should reject: {bad}");
        }
        // Values are literal argv, not a shell.
        let r = parse(r#"-e "A=$(id)" imagen sh -c '$HOME'"#).unwrap();
        assert_eq!(r.command, vec!["sh".to_string(), "-c".to_string(), "$HOME".to_string()]);
    }

    #[test]
    fn ordinary_labels_and_private_namespaces_are_accepted() {
        let r = parse(
            "--label team=research --label=com.example.owner=ops --ipc private imagen",
        )
        .unwrap();
        assert_eq!(r.image.as_deref(), Some("imagen"));
        assert_eq!(r.options.len(), 5);
        // Only the jobque. namespace is reserved; other labels pass through.
        assert!(parse("--label jobqueXteam=ops imagen").is_ok());
        assert!(parse("--label myjobque.id=ops imagen").is_ok());
    }

    #[test]
    fn quoting_groups_spaces_and_keeps_dollar_literal() {
        let r = parse(r#"-i bash -c "echo a b" '$HOME'"#).unwrap();
        assert_eq!(r.image.as_deref(), Some("bash"));
        assert_eq!(
            r.command,
            vec![
                "-c".to_string(),
                "echo a b".to_string(),
                "$HOME".to_string()
            ]
        );
    }

    #[test]
    fn accepts_rm_as_a_noop_and_an_image_without_a_command() {
        // The shape of a pasted `docker run -it --rm --entrypoint ... <image>`
        // line: no command tokens means the entrypoint runs with no argv.
        let r = parse("docker run -it --rm --entrypoint /usr/bin/bash imagen").unwrap();
        assert!(r.interactive && r.tty);
        assert_eq!(r.image.as_deref(), Some("imagen"));
        assert!(r.command.is_empty());
        assert_eq!(r.options.len(), 4);

        // Both forms are passed through; jobque appends its own --rm.
        assert!(parse("--rm=true alpine ls").is_ok());
        assert!(parse("--rm=false alpine ls").is_ok());
    }

    #[test]
    fn double_dash_ends_the_option_list() {
        let r = parse("--env A=1 -- imagen -c").unwrap();
        assert_eq!(r.options, vec!["--env".to_string(), "A=1".to_string()]);
        assert_eq!(r.image.as_deref(), Some("imagen"));
        assert_eq!(r.command, vec!["-c".to_string()]);

        // A command word starting with '-' after the image is not an option.
        let r = parse("imagen -t").unwrap();
        assert!(r.options.is_empty());
        assert_eq!(r.image.as_deref(), Some("imagen"));
        assert_eq!(r.command, vec!["-t".to_string()]);
        assert!(!r.tty);
    }

    #[test]
    fn rejects_structurally_broken_lines_only() {
        assert!(parse("").is_err());
        assert!(parse("docker run").is_err());
        assert!(parse("\"unterminated").is_err());
        // A missing option value is docker's error, not a parse error.
        assert!(parse("--env").is_ok());
    }

    #[test]
    fn volume_names_and_modes_are_validated_for_the_volumes_field() {
        use super::parse_volume;
        assert!(parse_volume("v:/x").is_ok());
        assert!(parse_volume("a.b_c-d:/x:ro").is_ok());
        assert!(parse_volume("1:/x").is_ok());
        assert!(parse_volume("-bad:/x").is_err());
        assert!(parse_volume("na me:/x").is_err());
        assert!(parse_volume("name:notabsolute").is_err());
        assert!(parse_volume("name:/x:mode").is_err());
        assert!(parse_volume("/host:/x").is_err());
    }
}
