//! YAML definition parsing, schema validation and `spec.extends` merge.
use std::collections::{BTreeMap, HashSet};

use serde_yaml::{Mapping, Value};

use crate::db::Db;
use crate::docker_run;
use crate::model::*;
use crate::util;

fn err(path: impl Into<String>, message: impl Into<String>) -> ValidationError {
    ValidationError::new(path, message)
}

// Resource-exhaustion guards for untrusted YAML definitions.
const MAX_STEPS: usize = 64;
const MAX_DS: usize = 64;
const MAX_PORTS: usize = 64;
const MAX_VOLUMES: usize = 32;
const MAX_ENV_ENTRIES: usize = 100;
const MAX_ENV_KEY_LEN: usize = 256;
const MAX_ENV_VALUE_LEN: usize = 4096;
const MAX_ENV_TOTAL: usize = 64 * 1024;
const MAX_COMMAND_ARGS: usize = 1024;
const MAX_ARG_LEN: usize = 4096;
const MAX_COMMAND_TOTAL: usize = 1024 * 1024;
// `spec.extends` reads parent files from the catalog. Bound the chain and the
// file size, and never follow a symlink out of the catalog.
const MAX_EXTENDS_DEPTH: usize = 32;
const MAX_EXTENDS_BYTES: u64 = 1024 * 1024;

fn is_image_component(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Strictly validate a container image reference before it is ever handed to
/// the docker CLI. This is the primary defense against docker option
/// injection: an image such as `--privileged` or `alpine --privileged` is
/// rejected here (leading `-`, whitespace and shell metacharacters are all
/// refused). Accepted forms are `name[:tag]`, `name@sha256:<64 hex>` and
/// `registry-host[:port]/name[:tag]`.
pub(crate) fn validate_image(image: &str) -> Result<(), String> {
    if image.is_empty() { return Err("must be a non-empty string".into()); }
    if image.starts_with('-') { return Err("image must not start with '-'".into()); }
    if image.len() > 512 { return Err("image reference is too long".into()); }
    // The only characters legal in a docker reference. This excludes every
    // whitespace character, all shell metacharacters and control characters.
    if !image.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'/' | b':' | b'@')) {
        return Err("image contains invalid characters".into());
    }
    let (name, has_digest) = match image.find('@') {
        Some(i) => {
            let digest = &image[i + 1..];
            let name = &image[..i];
            let Some(hex) = digest.strip_prefix("sha256:") else {
                return Err("digest must be sha256:<hex>".into());
            };
            if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err("digest must be sha256:<64 hex digits>".into());
            }
            (name, true)
        }
        None => (image, false),
    };
    if name.is_empty() { return Err("image name is empty".into()); }
    if name.contains('@') { return Err("image has more than one '@'".into()); }
    let segments: Vec<&str> = name.split('/').collect();
    let (last, prefix) = segments.split_last().expect("split always yields one segment");
    let (repo, has_tag) = match last.rfind(':') {
        Some(i) => {
            let tag = &last[i + 1..];
            if tag.is_empty() || !tag.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-')) {
                return Err("invalid image tag".into());
            }
            (&last[..i], true)
        }
        None => (*last, false),
    };
    if has_digest && has_tag { return Err("image may not have both a tag and a digest".into()); }
    if !is_image_component(repo) { return Err("invalid image repository name".into()); }
    for (i, comp) in prefix.iter().enumerate() {
        if i == 0 {
            // First component may be a registry host with a numeric port.
            if let Some(j) = comp.rfind(':') {
                let host = &comp[..j];
                let port = &comp[j + 1..];
                if !is_image_component(host) || port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
                    return Err("invalid registry host:port".into());
                }
            } else if !is_image_component(comp) {
                return Err("invalid registry host".into());
            }
        } else if !is_image_component(comp) {
            return Err("invalid image path component".into());
        }
    }
    Ok(())
}

/// Job display names are free-form (Japanese, spaces), but they must not carry
/// control characters: the name is written into mail Subject headers and the
/// plain-text jobqtop tables.  CR/LF there is a header-injection vector, and
/// other controls break the table layout.
fn validate_job_name(name: &str) -> Result<(), String> {
    if name.chars().count() > 256 {
        return Err("name must be at most 256 characters".into());
    }
    if name
        .chars()
        .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
    {
        return Err("name must not contain control characters or line separators".into());
    }
    Ok(())
}

/// Environment keys must be portable shell identifiers and must not collide
/// with the `JOBQUE_*` variables injected by the submission layer.
fn validate_env_key(key: &str) -> Result<(), String> {
    if key.is_empty() { return Err("environment key is empty".into()); }
    let mut bytes = key.bytes();
    if !(bytes.next().unwrap().is_ascii_alphabetic() || key.as_bytes()[0] == b'_') {
        return Err("environment key must start with a letter or '_'".into());
    }
    if !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return Err("environment key may only contain [A-Za-z0-9_]".into());
    }
    if key.to_ascii_uppercase().starts_with("JOBQUE_") {
        return Err("environment key may not use the reserved JOBQUE_ prefix".into());
    }
    Ok(())
}

fn as_mapping<'a>(v: &'a Value, path: &str) -> Result<&'a Mapping, ValidationError> {
    v.as_mapping().ok_or_else(|| err(path, "must be a map"))
}

fn opt_string(map: &Mapping, key: &str, path: &str) -> Result<Option<String>, ValidationError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(err(path, "must be a string")),
    }
}

fn string_or(map: &Mapping, key: &str, path: &str, default: &str) -> Result<String, ValidationError> {
    Ok(opt_string(map, key, path)?.unwrap_or_else(|| default.to_string()))
}

fn scalar_string(v: &Value, path: &str) -> Result<String, ValidationError> {
    match v {
        Value::String(s) => Ok(s.clone()),
        Value::Number(n) => Ok(n.to_string()),
        Value::Bool(b) => Ok(b.to_string()),
        Value::Null => Ok(String::new()),
        _ => Err(err(path, "must be a scalar")),
    }
}

fn opt_i64(map: &Mapping, key: &str, path: &str) -> Result<Option<i64>, ValidationError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n.as_i64().map(Some).ok_or_else(|| err(path, "must be an integer")),
        Some(_) => Err(err(path, "must be an integer")),
    }
}

fn i64_or(map: &Mapping, key: &str, path: &str, default: i64) -> Result<i64, ValidationError> {
    Ok(opt_i64(map, key, path)?.unwrap_or(default))
}

fn bool_or(map: &Mapping, key: &str, path: &str, default: bool) -> Result<bool, ValidationError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(err(path, "must be a boolean")),
    }
}

/// Read a required integer from a map and constrain it to `min..=max`.
fn required_int_in(map: &Mapping, key: &str, path: &str, min: i64, max: i64) -> Result<i64, ValidationError> {
    match opt_i64(map, key, path)? {
        Some(n) if (min..=max).contains(&n) => Ok(n),
        Some(_) => Err(err(path, format!("must be {min}..{max}"))),
        None => Err(err(path, "is required and must be an integer")),
    }
}

fn parse_disp(v: Option<&Value>, path: &str) -> Result<Option<Disp>, ValidationError> {
    let s = match v {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::String(s)) => s.to_ascii_uppercase(),
        Some(_) => return Err(err(path, "must be SHR, OLD, NEW or MOD")),
    };
    match s.as_str() {
        "SHR" => Ok(Some(Disp::Shr)),
        "OLD" => Ok(Some(Disp::Old)),
        "NEW" => Ok(Some(Disp::New)),
        "MOD" => Ok(Some(Disp::Mod)),
        _ => Err(err(path, "must be SHR, OLD, NEW or MOD")),
    }
}

pub(crate) fn validate_secret_ref(name: &str) -> Result<(), String> {
    if name.is_empty() || name.len() > 128 {
        return Err("secret reference must be 1..128 characters".into());
    }
    if name.contains('/') || name.contains("..") || name.starts_with('.') {
        return Err("secret reference must be a plain file name".into());
    }
    if !name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-')) {
        return Err("secret reference contains invalid characters".into());
    }
    Ok(())
}

fn parse_secrets(m: &Mapping, base: &str) -> Result<BTreeMap<String, String>, ValidationError> {
    let mut out = BTreeMap::new();
    let sm = match m.get("secrets") {
        None | Some(Value::Null) => return Ok(out),
        Some(Value::Mapping(sm)) => sm,
        Some(_) => return Err(err(format!("{base}.secrets"), "must be a map")),
    };
    if sm.len() > 32 {
        return Err(err(format!("{base}.secrets"), "at most 32 entries"));
    }
    for (k, v) in sm {
        let key = scalar_string(k, &format!("{base}.secrets"))?;
        let reference = scalar_string(v, &format!("{base}.secrets.{key}"))?;
        validate_env_key(&key).map_err(|e| err(format!("{base}.secrets"), e))?;
        validate_secret_ref(&reference)
            .map_err(|e| err(format!("{base}.secrets.{key}"), e))?;
        out.insert(key, reference);
    }
    Ok(out)
}

fn parse_ds(v: &Value, path: &str, allowed_root: Option<&str>) -> Result<Ds, ValidationError> {
    let m = as_mapping(v, path)?;
    let name = string_or(m, "name", &format!("{path}.name"), "")?;
    let dsn = string_or(m, "dsn", &format!("{path}.dsn"), "")?;
    util::validate_dsn_template(&dsn)
        .map_err(|e| err(format!("{path}.dsn"), e))?;
    // The internal scratch namespace is never a valid user path, even when
    // no allowed-root was supplied (M25).
    if util::uses_reserved_namespace(&dsn) {
        return Err(err(format!("{path}.dsn"), "path is not allowed"));
    }
    if let Some(root) = allowed_root {
        if !util::path_allowed(root, &dsn) {
            return Err(err(format!("{path}.dsn"), "path is not allowed"));
        }
    }
    let disp = parse_disp(m.get("disp"), &format!("{path}.disp"))?;
    Ok(Ds { name, dsn, disp })
}

/// A list of ids (`dependsOn` / `after`), capped to keep a bad definition from
/// making the scheduler scan an unbounded edge set.
fn parse_id_array(map: &Mapping, key: &str, path: &str) -> Result<Vec<String>, ValidationError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Sequence(seq)) => {
            if seq.len() > 64 {
                return Err(err(path, "at most 64 entries"));
            }
            let mut out = Vec::with_capacity(seq.len());
            for (i, v) in seq.iter().enumerate() {
                let s = match v {
                    Value::String(s) => s.clone(),
                    _ => return Err(err(format!("{path}[{i}]"), "must be a string")),
                };
                util::validate_id(&s)
                    .map_err(|e| err(format!("{path}[{i}]"), e))?;
                out.push(s);
            }
            Ok(out)
        }
        Some(_) => Err(err(path, "must be an array")),
    }
}

fn parse_ds_array(map: &Mapping, key: &str, path: &str, allowed_root: Option<&str>) -> Result<Vec<Ds>, ValidationError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Sequence(seq)) => {
            if seq.len() > MAX_DS { return Err(err(path, format!("at most {MAX_DS} entries"))); }
            seq.iter().enumerate()
                .map(|(i, v)| parse_ds(v, &format!("{path}[{i}]"), allowed_root))
                .collect()
        }
        Some(_) => Err(err(path, "must be an array")),
    }
}

/// Parse `steps[].ports`: scalars go through util::port_canonical, maps are
/// validated field by field. Both produce the same normalized PortSpec.
fn parse_ports(v: &Value, path: &str) -> Result<Vec<PortSpec>, ValidationError> {
    let seq = v.as_sequence().ok_or_else(|| err(path, "must be an array"))?;
    if seq.len() > MAX_PORTS { return Err(err(path, format!("at most {MAX_PORTS} entries"))); }
    let mut out = Vec::with_capacity(seq.len());
    for (i, item) in seq.iter().enumerate() {
        let p = format!("{path}[{i}]");
        let port = match item {
            Value::String(s) => util::port_canonical(s).map_err(|e| err(&p, e))?,
            Value::Mapping(m) => {
                let host = required_int_in(m, "host", &format!("{p}.host"), 1, 65535)?;
                let container = required_int_in(m, "container", &format!("{p}.container"), 1, 65535)?;
                let bind = match opt_string(m, "bind", &format!("{p}.bind"))? {
                    None => "127.0.0.1".to_string(),
                    Some(b) => match b.as_str() {
                        "127.0.0.1" | "localhost" => "127.0.0.1".to_string(),
                        "0.0.0.0" => b,
                        _ => return Err(err(format!("{p}.bind"), "bind must be 127.0.0.1, localhost or 0.0.0.0")),
                    },
                };
                let protocol = opt_string(m, "protocol", &format!("{p}.protocol"))?
                    .unwrap_or_else(|| "tcp".to_string()).to_ascii_lowercase();
                if protocol != "tcp" && protocol != "udp" {
                    return Err(err(format!("{p}.protocol"), "protocol must be tcp or udp"));
                }
                // Both ports were range-checked to 1..=65535 above.
                PortSpec { bind, host: host as u16, container: container as u16, protocol }
            }
            _ => return Err(err(&p, "must be a scalar or a map")),
        };
        out.push(port);
    }
    Ok(out)
}

/// Parse `steps[].volumes`: named-volume mounts in the same
/// `NAME:CONTAINER[:ro|rw]` form as a named `run -v`. A raw `run` line passes
/// its own `-v` to docker unchanged (host paths included); this array stays
/// named-volume only so a declaration cannot silently reach a host path.
fn parse_volumes(v: &Value, path: &str) -> Result<Vec<String>, ValidationError> {
    let seq = v.as_sequence().ok_or_else(|| err(path, "must be an array"))?;
    if seq.len() > MAX_VOLUMES { return Err(err(path, format!("at most {MAX_VOLUMES} entries"))); }
    let mut out = Vec::with_capacity(seq.len());
    for (i, item) in seq.iter().enumerate() {
        let p = format!("{path}[{i}]");
        match item {
            Value::String(s) => out.push(docker_run::parse_volume(s).map_err(|e| err(&p, e))?),
            _ => return Err(err(&p, "must be a string")),
        }
    }
    Ok(out)
}

fn parse_step(v: &Value, index: usize, allowed_root: Option<&str>) -> Result<Step, ValidationError> {
    let base = format!("spec.steps[{index}]");
    let m = as_mapping(v, &base)?;

    let name = string_or(m, "name", &format!("{base}.name"), "")?;
    let image_field = opt_string(m, "image", &format!("{base}.image"))?;
    let run_line = opt_string(m, "run", &format!("{base}.run"))?;
    let command_field = match m.get("command") {
        None | Some(Value::Null) => None,
        Some(Value::Sequence(seq)) => {
            if seq.len() > MAX_COMMAND_ARGS {
                return Err(err(format!("{base}.command"), format!("at most {MAX_COMMAND_ARGS} arguments")));
            }
            let mut args = Vec::with_capacity(seq.len());
            let mut total = 0usize;
            for a in seq {
                match a.as_str() {
                    Some(s) => {
                        if s.len() > MAX_ARG_LEN {
                            return Err(err(format!("{base}.command"), "argument is too long"));
                        }
                        total = total.saturating_add(s.len());
                        if total > MAX_COMMAND_TOTAL {
                            return Err(err(format!("{base}.command"), "command is too large"));
                        }
                        args.push(s.to_string());
                    }
                    None => return Err(err(format!("{base}.command"), "must be an array of strings")),
                }
            }
            Some(args)
        }
        Some(_) => return Err(err(format!("{base}.command"), "must be an array")),
    };

    // `run` is an optional raw docker run argument line. It may carry the
    // image and command itself; when it does not, the `image`/`command`
    // fields are used. Conflicting values are an error, not a silent choice.
    // The command is optional: as with `docker run <image>`, omitting it runs
    // the image's ENTRYPOINT/CMD (a run `--entrypoint` replaces the
    // entrypoint and leaves it with no argv).
    let (image, command) = match run_line.as_deref() {
        None => (
            image_field.ok_or_else(|| err(format!("{base}.image"), "must be a non-empty string"))?,
            command_field.unwrap_or_default(),
        ),
        Some(line) => {
            let parsed = docker_run::parse(&line).map_err(|e| err(format!("{base}.run"), e))?;
            // `-i` and `-t` may be combined (`-it`) for any job: for a
            // non-detached job the runner hands the docker CLI a pty so its
            // "input device is not a TTY" check passes (spec §5.1).
            let image = match (parsed.image.as_deref(), image_field.as_deref()) {
                (Some(run_image), Some(field)) if run_image != field => {
                    return Err(err(format!("{base}.run"), "image is set both in run and image; keep one"));
                }
                (Some(run_image), _) => run_image.to_string(),
                (None, Some(field)) => field.to_string(),
                (None, None) => {
                    return Err(err(format!("{base}.image"), "must be a non-empty string (or give it in run)"))
                }
            };
            let command = if parsed.command.is_empty() {
                command_field.unwrap_or_default()
            } else {
                match &command_field {
                    Some(field) if field != &parsed.command => {
                        return Err(err(format!("{base}.run"), "command is set both in run and command; keep one"));
                    }
                    _ => parsed.command,
                }
            };
            (image, command)
        }
    };
    validate_image(&image).map_err(|e| err(format!("{base}.image"), e))?;

    let pull_policy = match opt_string(m, "pullPolicy", &format!("{base}.pullPolicy"))?
        .unwrap_or_else(|| "ifNotPresent".to_string()).as_str() {
        "ifNotPresent" => PullPolicy::IfNotPresent,
        "always" => PullPolicy::Always,
        "never" => PullPolicy::Never,
        _ => return Err(err(format!("{base}.pullPolicy"), "must be ifNotPresent, always or never")),
    };
    let network = match opt_string(m, "network", &format!("{base}.network"))?
        .unwrap_or_else(|| "none".to_string()).as_str() {
        "none" => NetworkMode::None,
        "bridge" => NetworkMode::Bridge,
        _ => return Err(err(format!("{base}.network"), "must be none or bridge")),
    };
    let working_dir = string_or(m, "workingDir", &format!("{base}.workingDir"), "/work")?;

    let resources = match m.get("resources") {
        None | Some(Value::Null) => Resources::default(),
        Some(v) => {
            let rm = as_mapping(v, &format!("{base}.resources"))?;
            let cpu = i64_or(rm, "cpu", &format!("{base}.resources.cpu"), 0)?;
            if cpu < 0 { return Err(err(format!("{base}.resources.cpu"), "must be >= 0")); }
            let memory = string_or(rm, "memory", &format!("{base}.resources.memory"), "")?;
            if !memory.is_empty() && util::parse_memory(&memory).is_none() {
                return Err(err(format!("{base}.resources.memory"), "invalid memory value"));
            }
            let gpu = i64_or(rm, "gpu", &format!("{base}.resources.gpu"), 0)?;
            if gpu < 0 { return Err(err(format!("{base}.resources.gpu"), "must be >= 0")); }
            Resources { cpu, memory, gpu }
        }
    };

    let environment = match m.get("environment") {
        None | Some(Value::Null) => BTreeMap::new(),
        Some(v) => {
            let em = as_mapping(v, &format!("{base}.environment"))?;
            if em.len() > MAX_ENV_ENTRIES {
                return Err(err(format!("{base}.environment"), format!("at most {MAX_ENV_ENTRIES} entries")));
            }
            let mut env = BTreeMap::new();
            let mut total = 0usize;
            for (k, val) in em {
                let key = scalar_string(k, &format!("{base}.environment"))?;
                let value = scalar_string(val, &format!("{base}.environment.{key}"))?;
                validate_env_key(&key).map_err(|e| err(format!("{base}.environment"), e))?;
                if key.len() > MAX_ENV_KEY_LEN { return Err(err(format!("{base}.environment"), "key is too long")); }
                if value.len() > MAX_ENV_VALUE_LEN { return Err(err(format!("{base}.environment.{key}"), "value is too long")); }
                total = total.saturating_add(key.len().saturating_add(value.len()));
                if total > MAX_ENV_TOTAL { return Err(err(format!("{base}.environment"), "environment is too large")); }
                env.insert(key, value);
            }
            env
        }
    };

    let secrets = parse_secrets(m, &base)?;
    let inputs = parse_ds_array(m, "inputs", &format!("{base}.inputs"), allowed_root)?;
    let outputs = parse_ds_array(m, "outputs", &format!("{base}.outputs"), allowed_root)?;
    let volumes = match m.get("volumes") {
        None | Some(Value::Null) => Vec::new(),
        Some(v) => parse_volumes(v, &format!("{base}.volumes"))?,
    };
    let condition = match m.get("condition") {
        None | Some(Value::Null) => None,
        Some(v) => Some(scalar_string(v, &format!("{base}.condition"))?),
    };

    let ports = match m.get("ports") {
        None | Some(Value::Null) => Vec::new(),
        Some(v) => parse_ports(v, &format!("{base}.ports"))?,
    };
    if !ports.is_empty() && network != NetworkMode::Bridge {
        return Err(err(format!("{base}.network"), "must be bridge when ports are specified"));
    }

    Ok(Step {
        name, image, pull_policy, network, working_dir, command, resources, environment, secrets,
        inputs, outputs, ports, condition, run: run_line, volumes,
    })
}

fn parse_schedule(m: &Mapping) -> Result<ScheduleSpec, ValidationError> {
    let enabled = bool_or(m, "enabled", "spec.schedule.enabled", true)?;
    let timezone = match opt_string(m, "timezone", "spec.schedule.timezone")? {
        Some(tz) if !tz.is_empty() => {
            if !util::tz_valid(&tz) {
                return Err(err("spec.schedule.timezone", "invalid timezone"));
            }
            util::tz_name_or_local(&tz)
        }
        _ => util::tz_name_or_local(""),
    };
    let freq = match opt_string(m, "freq", "spec.schedule.freq")?
        .and_then(|s| Freq::from_str(&s)) {
        Some(f) => f,
        None => return Err(err("spec.schedule.freq", "must be daily, weekly or monthly")),
    };
    let interval = i64_or(m, "interval", "spec.schedule.interval", 1)?;
    if interval < 1 { return Err(err("spec.schedule.interval", "must be >= 1")); }
    if interval > 31_536_000 { return Err(err("spec.schedule.interval", "must be <= 31536000")); }
    let time = opt_string(m, "time", "spec.schedule.time")?
        .filter(|s| util::parse_hhmm(s).is_some())
        .ok_or_else(|| err("spec.schedule.time", "must be HH:MM"))?;

    // Day-of-week/month-day values are validated but never rejected merely for
    // not matching `freq`; the scheduler ignores the irrelevant ones (spec 4.1).
    let byweekday = match m.get("byweekday") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Sequence(seq)) => {
            let mut out = Vec::with_capacity(seq.len());
            for (i, v) in seq.iter().enumerate() {
                let day = v.as_str().ok_or_else(|| err("spec.schedule.byweekday", "must be an array of day names"))?;
                if util::weekday_name(day).is_none() {
                    return Err(err(format!("spec.schedule.byweekday[{i}]"), "must be mon, tue, wed, thu, fri, sat or sun"));
                }
                out.push(day.to_ascii_lowercase());
            }
            out
        }
        Some(_) => return Err(err("spec.schedule.byweekday", "must be an array of day names")),
    };
    let bymonthday = match m.get("bymonthday") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Sequence(seq)) => {
            let mut out = Vec::with_capacity(seq.len());
            for (i, v) in seq.iter().enumerate() {
                let n = v.as_i64().ok_or_else(|| err(format!("spec.schedule.bymonthday[{i}]"), "must be an integer"))?;
                if !(1..=31).contains(&n) {
                    return Err(err(format!("spec.schedule.bymonthday[{i}]"), "must be 1..31"));
                }
                out.push(n);
            }
            out
        }
        Some(_) => return Err(err("spec.schedule.bymonthday", "must be an array of integers")),
    };

    let start_on = opt_string(m, "startOn", "spec.schedule.startOn")?;
    if let Some(s) = &start_on {
        if util::parse_date(s).is_none() {
            return Err(err("spec.schedule.startOn", "must be YYYY-MM-DD"));
        }
    }
    let end_on = opt_string(m, "endOn", "spec.schedule.endOn")?;
    if let Some(s) = &end_on {
        if util::parse_date(s).is_none() {
            return Err(err("spec.schedule.endOn", "must be YYYY-MM-DD"));
        }
    }
    if let (Some(a), Some(b)) = (&start_on, &end_on) {
        if a > b {
            return Err(err("spec.schedule.startOn", "must be <= endOn"));
        }
    }
    let max_runs = match opt_i64(m, "maxRuns", "spec.schedule.maxRuns")? {
        Some(n) if (1..=100_000).contains(&n) => Some(n),
        Some(_) => return Err(err("spec.schedule.maxRuns", "must be 1..100000")),
        None => None,
    };
    let overlap = match opt_string(m, "overlap", "spec.schedule.overlap")?
        .unwrap_or_else(|| "skip".to_string()).as_str() {
        "skip" => Overlap::Skip,
        "queue" => Overlap::Queue,
        "allow" => Overlap::Allow,
        _ => return Err(err("spec.schedule.overlap", "must be skip, queue or allow")),
    };
    let catch_up = bool_or(m, "catchUp", "spec.schedule.catchUp", false)?;

    Ok(ScheduleSpec {
        enabled, timezone, freq, interval, time, byweekday, bymonthday,
        start_on, end_on, max_runs, overlap, catch_up,
    })
}

fn parse_array(m: &Mapping) -> Result<ArraySpec, ValidationError> {
    let count = required_int_in(m, "count", "spec.array.count", 1, 10_000)?;
    let start = i64_or(m, "start", "spec.array.start", 1)?;
    if start < 0 { return Err(err("spec.array.start", "must be >= 0")); }
    let step = i64_or(m, "step", "spec.array.step", 1)?;
    if step < 1 { return Err(err("spec.array.step", "must be >= 1")); }
    // Reject an index range that would overflow i64 at expansion time. The
    // largest index is start + (count - 1) * step.
    let last = (count - 1).checked_mul(step)
        .and_then(|delta| start.checked_add(delta))
        .ok_or_else(|| err("spec.array", "array index range overflows"))?;
    let _ = last;
    // 0 means unbounded (no per-array concurrency cap), matching the C port.
    let max_concurrent = match opt_i64(m, "maxConcurrent", "spec.array.maxConcurrent")? {
        Some(n) if n >= 0 => if n == 0 { None } else { Some(n) },
        Some(_) => return Err(err("spec.array.maxConcurrent", "must be >= 0")),
        None => None,
    };
    let on_failure = match opt_string(m, "onFailure", "spec.array.onFailure")?
        .unwrap_or_else(|| "continue".to_string()).as_str() {
        "continue" => ArrayOnFailure::Continue,
        "fail-fast" => ArrayOnFailure::FailFast,
        _ => return Err(err("spec.array.onFailure", "must be continue or fail-fast")),
    };
    let barrier = bool_or(m, "barrier", "spec.array.barrier", false)?;
    Ok(ArraySpec { count, start, step, max_concurrent, on_failure, barrier })
}

/// Validate and build a JobSpec from an already parsed YAML value.
/// Field order is fixed so the first reported error is deterministic.
fn parse_value(root: &Value, db: Option<&Db>, allowed_root: Option<&str>) -> Result<JobSpec, ValidationError> {
    let api_version = match root.get("apiVersion") {
        Some(Value::String(s)) if s == "jobque/v1" => s.clone(),
        _ => return Err(err("apiVersion", "must be 'jobque/v1'")),
    };
    let kind = match root.get("kind") {
        Some(Value::String(s)) if s == "Job" => s.clone(),
        _ => return Err(err("kind", "must be 'Job'")),
    };
    let spec_v = root.get("spec").ok_or_else(|| err("spec", "is required and must be a map"))?;
    let s = as_mapping(spec_v, "spec")?;

    let name = match root.get("metadata") {
        None | Some(Value::Null) => String::new(),
        Some(v) => string_or(as_mapping(v, "metadata")?, "name", "metadata.name", "")?,
    };
    if !name.is_empty() {
        validate_job_name(&name).map_err(|e| err("metadata.name", e))?;
    }

    let class = string_or(s, "class", "spec.class", "batch")?;
    if let Some(db) = db {
        if !db.class_exists(&class) {
            return Err(err("spec.class", format!("unknown class: {class}")));
        }
    }
    let priority = i64_or(s, "priority", "spec.priority", 0)?;

    let execution_time = opt_string(s, "executionTime", "spec.executionTime")?;
    if execution_time.is_some() && s.get("schedule").is_some() && !s.get("schedule").unwrap().is_null() {
        return Err(err("spec", "executionTime and schedule are mutually exclusive"));
    }

    let retry_limit = i64_or(s, "retryLimit", "spec.retryLimit", 0)?;
    if !(0..=100).contains(&retry_limit) { return Err(err("spec.retryLimit", "must be 0..100")); }
    let timeout_seconds = match opt_i64(s, "timeoutSeconds", "spec.timeoutSeconds")? {
        Some(n) if n > 0 && n <= 2_592_000 => Some(n),
        Some(0) | None => None,
        Some(_) => return Err(err("spec.timeoutSeconds", "must be 0 or 1..2592000")),
    };
    let max_runtime_seconds = match opt_i64(s, "maxRuntimeSeconds", "spec.maxRuntimeSeconds")? {
        Some(n) if n > 0 && n <= 2_592_000 => Some(n),
        Some(0) | None => None,
        Some(_) => return Err(err("spec.maxRuntimeSeconds", "must be 0 or 1..2592000")),
    };
    let dependency_timeout_seconds = match opt_i64(s, "dependencyTimeoutSeconds", "spec.dependencyTimeoutSeconds")? {
        Some(n) if n > 0 && n <= 2_592_000 => Some(n),
        Some(0) | None => None,
        Some(_) => return Err(err("spec.dependencyTimeoutSeconds", "must be 0 or 1..2592000")),
    };
    let on_dependency_failure = opt_string(s, "onDependencyFailure", "spec.onDependencyFailure")?
        .unwrap_or_else(|| "wait".to_string())
        .to_ascii_lowercase();
    if on_dependency_failure != "wait" && on_dependency_failure != "fail" {
        return Err(err("spec.onDependencyFailure", "must be wait or fail"));
    }
    let rerunable = bool_or(s, "rerunable", "spec.rerunable", true)?;
    let hold = bool_or(s, "hold", "spec.hold", false)?;

    let output = opt_string(s, "output", "spec.output")?;
    if let Some(p) = &output {
        util::validate_dsn_template(p).map_err(|e| err("spec.output", e))?;
    }
    if output.as_deref().map(util::uses_reserved_namespace).unwrap_or(false) {
        return Err(err("spec.output", "path is not allowed"));
    }
    if let (Some(root), Some(path)) = (allowed_root, &output) {
        if !util::path_allowed(root, path) {
            return Err(err("spec.output", "path is not allowed"));
        }
    }
    let error = opt_string(s, "error", "spec.error")?;
    if let Some(p) = &error {
        util::validate_dsn_template(p).map_err(|e| err("spec.error", e))?;
    }
    if error.as_deref().map(util::uses_reserved_namespace).unwrap_or(false) {
        return Err(err("spec.error", "path is not allowed"));
    }
    if let (Some(root), Some(path)) = (allowed_root, &error) {
        if !util::path_allowed(root, path) {
            return Err(err("spec.error", "path is not allowed"));
        }
    }
    let join = opt_string(s, "join", "spec.join")?;
    let service = bool_or(s, "service", "spec.service", false)?;
    let extends = opt_string(s, "extends", "spec.extends")?;
    let depends_on = parse_id_array(s, "dependsOn", "spec.dependsOn")?;
    let after = parse_id_array(s, "after", "spec.after")?;

    let steps_v = s.get("steps").ok_or_else(|| err("spec.steps", "must be a non-empty array"))?;
    let steps_seq = steps_v.as_sequence()
        .filter(|seq| !seq.is_empty())
        .ok_or_else(|| err("spec.steps", "must be a non-empty array"))?;
    if steps_seq.len() > MAX_STEPS { return Err(err("spec.steps", format!("at most {MAX_STEPS} steps"))); }
    let steps = steps_seq.iter().enumerate()
        .map(|(i, v)| parse_step(v, i, allowed_root))
        .collect::<Result<Vec<_>, _>>()?;

    // A run line with -d/--detach asks docker for a background container.
    // jobque can only track, attach to and stop such a container as a service
    // job, so the definition is promoted to one instead of leaving an
    // untracked container behind (the run line keeps its -d; jobqd also adds
    // its own -d for services).
    let service = service
        || steps.iter().any(|st| {
            st.run
                .as_deref()
                .map(|r| docker_run::parse(r).map(|p| p.detach).unwrap_or(false))
                .unwrap_or(false)
        });

    // `service: true` does not require a published port: a detached,
    // long-running worker is a service too. Ports, when present, still
    // require `network: bridge` (checked per step).

    let schedule = match s.get("schedule") {
        None | Some(Value::Null) => None,
        Some(v) => Some(parse_schedule(as_mapping(v, "spec.schedule")?)?),
    };
    let array = match s.get("array") {
        None | Some(Value::Null) => None,
        Some(v) => Some(parse_array(as_mapping(v, "spec.array")?)?),
    };

    Ok(JobSpec {
        api_version, kind, name, class, priority, execution_time, retry_limit, timeout_seconds,
        max_runtime_seconds, dependency_timeout_seconds, on_dependency_failure,
        rerunable, hold, output, error, join, service, extends, depends_on, after, steps, schedule, array,
    })
}

/// Parse and validate one definition's text into a typed JobSpec.
pub fn parse_definition(text: &str, db: Option<&Db>, allowed_root: Option<&str>) -> Result<JobSpec, ValidationError> {
    let root: Value = serde_yaml::from_str(text)
        .map_err(|e| err("", format!("invalid YAML: {e}")))?;
    parse_value(&root, db, allowed_root)
}

fn extends_of(root: &Value) -> Option<String> {
    root.get("spec")
        .and_then(|s| s.get("extends"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
}

/// Read a base definition, preferring `.yaml` over `.yml`.
///
/// A parent is still untrusted input: validate its id, refuse symlinks, bound
/// its size, and verify the resolved file stays inside the catalog directory.
fn read_base(catalog_dir: &str, base_id: &str) -> Result<String, String> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;

    util::validate_id(base_id)
        .map_err(|e| format!("invalid extends id '{}': {}", base_id, e))?;
    let dir = if catalog_dir.trim().is_empty() {
        ".".to_string()
    } else {
        util::home_expand(catalog_dir)
    };
    let dir_meta = std::fs::symlink_metadata(&dir)
        .map_err(|e| format!("stat extends catalog {}: {}", dir, e))?;
    if !dir_meta.is_dir() {
        return Err(format!("extends catalog {} is not a directory", dir));
    }
    let canonical_dir = std::fs::canonicalize(&dir)
        .map_err(|e| format!("canonicalize extends catalog {}: {}", dir, e))?;

    for ext in ["yaml", "yml"] {
        let path = canonical_dir.join(format!("{}.{}", base_id, ext));
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("stat extends {}: {}", path.display(), e)),
        };
        if meta.file_type().is_symlink() {
            return Err(format!(
                "extends {} is a symlink; symlinks are not allowed",
                path.display()
            ));
        }
        if !meta.is_file() {
            return Err(format!("extends {} is not a regular file", path.display()));
        }
        if meta.len() > MAX_EXTENDS_BYTES {
            return Err(format!(
                "extends {} is too large ({} bytes, limit {} bytes)",
                path.display(),
                meta.len(),
                MAX_EXTENDS_BYTES
            ));
        }
        let f = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
            .map_err(|e| format!("open extends {}: {}", path.display(), e))?;
        let real = std::fs::canonicalize(&path)
            .map_err(|e| format!("canonicalize extends {}: {}", path.display(), e))?;
        if !real.starts_with(&canonical_dir) {
            return Err(format!(
                "extends {} escapes the catalog directory {}",
                path.display(),
                canonical_dir.display()
            ));
        }
        let mut text = String::new();
        f.take(MAX_EXTENDS_BYTES + 1)
            .read_to_string(&mut text)
            .map_err(|e| format!("read extends {}: {}", path.display(), e))?;
        if text.len() as u64 > MAX_EXTENDS_BYTES {
            return Err(format!(
                "extends {} is too large (limit {} bytes)",
                path.display(),
                MAX_EXTENDS_BYTES
            ));
        }
        return Ok(text);
    }
    Err(format!(
        "cannot read {}.yaml or {}.yml under {}",
        base_id,
        base_id,
        canonical_dir.display()
    ))
}

/// Deep merge two YAML values: maps merge recursively, everything else is
/// replaced wholesale by the child (spec 4.7.1).
fn deep_merge(base: &mut Value, child: &Value) {
    if let (Value::Mapping(bm), Value::Mapping(cm)) = (&mut *base, child) {
        for (k, v) in cm {
            match bm.get_mut(k) {
                Some(bv) => deep_merge(bv, v),
                None => { bm.insert(k.clone(), v.clone()); }
            }
        }
    } else {
        *base = child.clone();
    }
}

/// Resolve the whole extends chain into one YAML value. `seen` holds the
/// definition ids already visited, including the definition being parsed.
fn load_merged(text: &str, def_id: &str, catalog_dir: &str, seen: &mut HashSet<String>) -> Result<Value, ValidationError> {
    if seen.len() > MAX_EXTENDS_DEPTH {
        return Err(err(
            "spec.extends",
            format!("extends chain is too deep (max {MAX_EXTENDS_DEPTH})"),
        ));
    }
    let root: Value = serde_yaml::from_str(text)
        .map_err(|e| err("", format!("invalid YAML: {e}")))?;
    let base_id = match extends_of(&root) {
        Some(id) => id,
        None => return Ok(root),
    };
    if seen.contains(&base_id) {
        return Err(err("spec.extends", format!("cyclic extends: {def_id} -> {base_id}")));
    }
    let base_text = read_base(catalog_dir, &base_id)
        .map_err(|e| err("spec.extends", e))?;
    seen.insert(base_id.clone());
    let mut base = load_merged(&base_text, &base_id, catalog_dir, seen)?;
    deep_merge(&mut base, &root);
    Ok(base)
}

/// Parse with `spec.extends` resolved from the catalog directory (deep merge,
/// arrays replaced by the child, cycle detection).
pub fn parse_with_extends(text: &str, def_id: &str, catalog_dir: &str, db: Option<&Db>, allowed_root: Option<&str>) -> Result<JobSpec, ValidationError> {
    let mut seen = HashSet::new();
    seen.insert(def_id.to_string());
    let merged = load_merged(text, def_id, catalog_dir, &mut seen)?;
    parse_value(&merged, db, allowed_root)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINIMAL: &str = r#"
apiVersion: jobque/v1
kind: Job
metadata:
  name: smoke
spec:
  steps:
    - name: one
      image: busybox
      command: ["echo", "hi"]
"#;

    const VALID_BASE: &str = r#"apiVersion: jobque/v1
kind: Job
metadata: { name: v }
spec:
  steps:
    - name: s
      image: alpine
      command: ["/bin/true"]
"#;

    #[test]
    fn parses_minimal_definition() {
        let spec = parse_definition(MINIMAL, None, None).expect("valid definition");
        assert_eq!(spec.api_version, "jobque/v1");
        assert_eq!(spec.kind, "Job");
        assert_eq!(spec.name, "smoke");
        assert_eq!(spec.class, "batch");
        assert_eq!(spec.priority, 0);
        assert!(spec.rerunable);
        assert!(!spec.hold);
        assert_eq!(spec.steps.len(), 1);
        assert_eq!(spec.steps[0].name, "one");
        assert_eq!(spec.steps[0].image, "busybox");
        assert_eq!(spec.steps[0].command, vec!["echo".to_string(), "hi".to_string()]);
        assert_eq!(spec.steps[0].network, NetworkMode::None);
        assert_eq!(spec.steps[0].working_dir, "/work");
    }

    #[test]
    fn rejects_bad_api_version() {
        let text = MINIMAL.replace("jobque/v1", "jobque/v2");
        let e = parse_definition(&text, None, None).expect_err("bad apiVersion must fail");
        assert_eq!(e.path, "apiVersion");
    }

    #[test]
    fn parses_service_ports_and_requires_bridge() {
        let text = r#"
apiVersion: jobque/v1
kind: Job
spec:
  service: true
  steps:
    - image: busybox
      network: bridge
      command: ["sleep", "infinity"]
      ports:
        - "8080:8080"
        - host: 9000
          container: 8081
          bind: localhost
          protocol: udp
"#;
        let spec = parse_definition(text, None, None).expect("valid service");
        assert!(spec.service);
        let ports = &spec.steps[0].ports;
        assert_eq!(ports.len(), 2);
        assert_eq!(ports[0].canonical(), "127.0.0.1:8080:8080/tcp");
        assert_eq!(ports[1].canonical(), "127.0.0.1:9000:8081/udp");

        let bad = text.replace("network: bridge", "network: none");
        let e = parse_definition(&bad, None, None).expect_err("bridge required");
        assert_eq!(e.path, "spec.steps[0].network");

        // A service does not need to publish a port: a detached long-running
        // worker is valid with the default network: none.
        let no_ports = r#"
apiVersion: jobque/v1
kind: Job
metadata: { name: worker }
spec:
  service: true
  steps:
    - image: busybox
      command: ["sleep", "infinity"]
"#;
        let spec = parse_definition(no_ports, None, None).expect("service without ports is valid");
        assert!(spec.service);
        assert!(spec.steps[0].ports.is_empty());
        assert_eq!(spec.steps[0].network, crate::model::NetworkMode::None);
    }

    #[test]
    fn rejects_forbidden_paths_and_mixed_triggers() {
        let bad_path = MINIMAL.replace(
            "      command: [\"echo\", \"hi\"]\n",
            "      command: [\"echo\", \"hi\"]\n      inputs:\n        - name: in\n          dsn: /.jobque/scratch/other\n          disp: SHR\n",
        );
        let e = parse_definition(&bad_path, None, Some("/srv/jobque"))
            .expect_err(".jobque namespace must be rejected");
        assert_eq!(e.path, "spec.steps[0].inputs[0].dsn");

        let mixed = MINIMAL.replace(
            "spec:\n",
            "spec:\n  executionTime: \"2026-12-01T00:00:00Z\"\n  schedule:\n    freq: daily\n    time: \"22:00\"\n",
        );
        let e = parse_definition(&mixed, None, None).expect_err("triggers are exclusive");
        assert_eq!(e.path, "spec");
        assert_eq!(e.message, "executionTime and schedule are mutually exclusive");
    }

    #[test]
    fn extends_deep_merge_and_cycle_detection() {
        let dir = std::env::temp_dir().join(format!("jobque_yaml_extends_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let base = dir.join("base.yaml");
        let child = dir.join("child.yaml");
        std::fs::write(&base, r#"
apiVersion: jobque/v1
kind: Job
spec:
  priority: 3
  steps:
    - image: busybox
      command: ["echo", "base"]
      environment:
        A: "1"
        B: "2"
"#).unwrap();
        let child_text = r#"
apiVersion: jobque/v1
kind: Job
spec:
  extends: base
  priority: 9
"#;
        std::fs::write(&child, child_text).unwrap();
        let cat = dir.to_string_lossy();
        let spec = parse_with_extends(child_text, "child", &cat, None, None).expect("merged definition");
        assert_eq!(spec.priority, 9);
        assert_eq!(spec.steps.len(), 1);
        assert_eq!(spec.steps[0].environment.get("A").map(String::as_str), Some("1"));

        let cyclic = "apiVersion: jobque/v1\nkind: Job\nspec:\n  extends: child\n";
        std::fs::write(&base, cyclic).unwrap();
        let e = parse_with_extends(child_text, "child", &cat, None, None).expect_err("cycle");
        assert_eq!(e.path, "spec.extends");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn image_validation_blocks_docker_option_injection() {
        for good in ["busybox", "busybox:1.36", "alpine:latest", "registry.example.com:5000/team/img:v1",
            "library/ubuntu", "img@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"] {
            let text = MINIMAL.replace("image: busybox", &format!("image: \"{good}\""));
            assert!(parse_definition(&text, None, None).is_ok(), "should accept image {good}");
        }
        for bad in ["--privileged", "-v", "/etc", "busybox --privileged", "busybox;rm -rf /",
            "busybox$(id)", "busybox`id`", "busybox|sh", "busybox&", "busybox\nsh", "busybox:",
            "img@sha256:deadbeef", "img:tag@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"] {
            let text = MINIMAL.replace("image: busybox", &format!("image: \"{}\"", bad.replace('\n', "\\n")));
            assert!(parse_definition(&text, None, None).is_err(), "should reject image {bad}");
        }
        // Empty image is rejected too.
        let text = MINIMAL.replace("image: busybox", "image: \"\"");
        assert!(parse_definition(&text, None, None).is_err());
    }

    #[test]
    fn environment_keys_are_validated_and_reserved() {
        let good = MINIMAL.replace("command: [\"echo\", \"hi\"]",
            "command: [\"echo\", \"hi\"]\n      environment:\n        GOOD_KEY: \"1\"\n        _x9: \"2\"");
        assert!(parse_definition(&good, None, None).is_ok());
        for (key, label) in [("JOBQUE_JOB_ID", "reserved"), ("jobque_class", "reserved lowercase"),
            ("9BAD", "leading digit"), ("A-B", "dash"), ("A B", "space")] {
            let text = MINIMAL.replace("command: [\"echo\", \"hi\"]",
                &format!("command: [\"echo\", \"hi\"]\n      environment:\n        \"{key}\": \"1\""));
            let e = parse_definition(&text, None, None).expect_err(label);
            assert_eq!(e.path, "spec.steps[0].environment");
        }
    }

    #[test]
    fn volumes_field_is_validated_like_run_v() {
        let text = MINIMAL.replace(
            "      command: [\"echo\", \"hi\"]",
            "      command: [\"echo\", \"hi\"]\n      volumes:\n        - data:/data\n        - cache:/cache:ro",
        );
        let spec = parse_definition(&text, None, None).expect("valid volumes");
        assert_eq!(
            spec.steps[0].volumes,
            vec!["data:/data".to_string(), "cache:/cache:ro".to_string()]
        );

        for bad in ["/host:/data", "./rel:/data", "~:/data", "name:relative", "name:/data:wo", "n@me:/data"] {
            let text = MINIMAL.replace(
                "      command: [\"echo\", \"hi\"]",
                &format!("      command: [\"echo\", \"hi\"]\n      volumes:\n        - \"{bad}\""),
            );
            let e = parse_definition(&text, None, None).expect_err(bad);
            assert_eq!(e.path, "spec.steps[0].volumes[0]", "reject {bad}");
        }

        let text = MINIMAL.replace(
            "      command: [\"echo\", \"hi\"]",
            "      command: [\"echo\", \"hi\"]\n      volumes: data:/data",
        );
        let e = parse_definition(&text, None, None).expect_err("must be an array");
        assert_eq!(e.path, "spec.steps[0].volumes");
    }

    #[test]
    fn run_line_supplies_image_and_command() {
        let text = MINIMAL.replace(
            "      image: busybox\n      command: [\"echo\", \"hi\"]",
            "      run: \"-t -v vol:/vol2 imagen bash -c 'echo hi'\"",
        );
        let spec = parse_definition(&text, None, None).expect("valid");
        assert_eq!(spec.steps[0].image, "imagen");
        assert_eq!(spec.steps[0].command, vec!["bash".to_string(), "-c".to_string(), "echo hi".to_string()]);
        assert_eq!(spec.steps[0].run.as_deref(), Some("-t -v vol:/vol2 imagen bash -c 'echo hi'"));
    }

    #[test]
    fn run_line_can_supply_only_options() {
        let text = MINIMAL.replace(
            "      image: busybox\n      command: [\"echo\", \"hi\"]",
            "      image: busybox\n      command: [\"echo\", \"hi\"]\n      run: \"-t -v vol:/vol2\"",
        );
        let spec = parse_definition(&text, None, None).expect("valid");
        assert_eq!(spec.steps[0].image, "busybox");
        assert_eq!(spec.steps[0].command, vec!["echo".to_string(), "hi".to_string()]);
        assert_eq!(spec.steps[0].run.as_deref(), Some("-t -v vol:/vol2"));
    }

    #[test]
    fn command_is_optional_and_run_may_omit_it() {
        // A step with an image and no command runs the image's ENTRYPOINT/CMD,
        // as `docker run <image>` does.
        let text = MINIMAL.replace("      command: [\"echo\", \"hi\"]\n", "");
        let spec = parse_definition(&text, None, None).expect("image-only step is valid");
        assert!(spec.steps[0].command.is_empty());

        // The `docker run -it --rm --entrypoint <shell> <image>` shape: the
        // run line supplies the image and entrypoint, with no argv at all.
        let text = MINIMAL.replace(
            "      image: busybox\n      command: [\"echo\", \"hi\"]",
            "      run: \"-it --rm --entrypoint /usr/bin/bash imagen\"",
        );
        let spec = parse_definition(&text, None, None).expect("run line without a command is valid");
        assert_eq!(spec.steps[0].image, "imagen");
        assert!(spec.steps[0].command.is_empty());

        // An explicit empty array means the same as omitting the field.
        let text = MINIMAL.replace("command: [\"echo\", \"hi\"]", "command: []");
        let spec = parse_definition(&text, None, None).expect("empty command array is valid");
        assert!(spec.steps[0].command.is_empty());
    }

    #[test]
    fn run_detach_is_passed_through() {
        let service = r#"
apiVersion: jobque/v1
kind: Job
metadata: { name: svc }
spec:
  service: true
  steps:
    - image: busybox
      network: bridge
      run: "-itd"
      command: ["sleep", "infinity"]
      ports: ["8080:8080"]
"#;
        let spec = parse_definition(service, None, None).expect("service -itd is valid");
        assert!(spec.service);
        assert_eq!(spec.steps[0].run.as_deref(), Some("-itd"));

        // -i and -t together are ordinary docker and valid for a one-shot job
        // too: jobqd gives the docker CLI a pty for the client-side TTY check.
        let attached = r#"
apiVersion: jobque/v1
kind: Job
metadata: { name: att }
spec:
  steps:
    - image: busybox
      run: "-it"
      command: ["echo", "hi"]
"#;
        let spec = parse_definition(attached, None, None).expect("non-service -it is valid");
        assert_eq!(spec.steps[0].run.as_deref(), Some("-it"));

        // -d is a docker option like any other, and it promotes the
        // definition to a service job so the container is tracked and
        // attachable.
        for detaching in [
            attached.replace(r#""-it""#, r#""-itd""#),
            attached.replace(r#""-it""#, r#""-d""#),
        ] {
            let spec = parse_definition(&detaching, None, None).expect("detach is passed through");
            assert!(spec.steps[0].run.is_some());
            assert!(spec.service, "detach must promote the job to a service");
        }
        // A non-detached one-shot run line stays non-service.
        let spec = parse_definition(attached, None, None).expect("attached run");
        assert!(!spec.service);
    }

    #[test]
    fn run_line_conflicts_are_rejected() {
        for bad in [
            "image: busybox\n      command: [\"echo\", \"hi\"]\n      run: \"other imagen echo x\"",
            "image: busybox\n      command: [\"echo\", \"hi\"]\n      run: \"busybox echo no\"",
        ] {
            let text = MINIMAL.replace("      image: busybox\n      command: [\"echo\", \"hi\"]", bad);
            assert!(parse_definition(&text, None, None).is_err());
        }
    }

    #[test]
    fn run_line_accepts_ordinary_docker_options() {
        for flag in [
            "--env FOO=bar",
            "--hostname web",
            "--entrypoint /bin/sh",
            "-w /work",
            "--cap-drop NET_RAW",
            "-v data:/data:ro",
        ] {
            let text = MINIMAL.replace(
                "      image: busybox\n      command: [\"echo\", \"hi\"]",
                &format!("      image: busybox\n      run: \"{flag}\"", ),
            );
            let spec = parse_definition(&text, None, None)
                .unwrap_or_else(|e| panic!("{flag}: {e:?}"));
            assert_eq!(spec.steps[0].image, "busybox", "image for {flag}");
            assert_eq!(spec.steps[0].run.as_deref(), Some(flag));
        }
    }

    #[test]
    fn run_line_rejects_injection_options() {
        for flag in [
            "--privileged",
            "--cap-add SYS_ADMIN",
            "--security-opt seccomp=unconfined",
            "--network host",
            "--mount type=bind,src=/etc,dst=/etc",
            "-p 80:80",
            "-v /etc:/etc",
            "--device /dev/sda",
            "--env-file /etc/passwd",
            "-u 0:0",
            "--gpus all",
            "--restart always",
        ] {
            let text = MINIMAL.replace(
                "      image: busybox\n      command: [\"echo\", \"hi\"]",
                &format!("      image: busybox\n      run: \"{flag}\"", ),
            );
            let e = parse_definition(&text, None, None).expect_err(flag);
            assert_eq!(e.path, "spec.steps[0].run", "reject {flag}");
        }
    }

    #[test]
    fn dependency_policy_fields_and_array_barrier_parse() {
        let text = VALID_BASE.replace(
            "  steps:\n",
            "  dependencyTimeoutSeconds: 3600\n  onDependencyFailure: fail\n  array:\n    count: 2\n    barrier: true\n  steps:\n",
        );
        let spec = parse_definition(&text, None, None).expect("valid dependency policy");
        assert_eq!(spec.dependency_timeout_seconds, Some(3600));
        assert_eq!(spec.on_dependency_failure, "fail");
        assert!(spec.array.as_ref().unwrap().barrier);
        let default = parse_definition(VALID_BASE, None, None).unwrap();
        assert_eq!(default.dependency_timeout_seconds, None);
        assert_eq!(default.on_dependency_failure, "wait");
        assert!(default.array.is_none());

        let bad = VALID_BASE.replace(
            "  steps:\n",
            "  onDependencyFailure: sometimes\n  steps:\n",
        );
        assert_eq!(
            parse_definition(&bad, None, None).unwrap_err().path,
            "spec.onDependencyFailure"
        );
        let bad = VALID_BASE.replace(
            "  steps:\n",
            "  dependencyTimeoutSeconds: 2592001\n  steps:\n",
        );
        assert_eq!(
            parse_definition(&bad, None, None).unwrap_err().path,
            "spec.dependencyTimeoutSeconds"
        );
        let bad = VALID_BASE.replace(
            "  steps:\n",
            "  array:\n    count: 2\n    barrier: sometimes\n  steps:\n",
        );
        assert_eq!(
            parse_definition(&bad, None, None).unwrap_err().path,
            "spec.array.barrier"
        );
    }


    #[test]
    fn max_runtime_seconds_parses_and_zero_means_unlimited() {
        let text = VALID_BASE.replace(
            "  steps:\n",
            "  maxRuntimeSeconds: 3600\n  steps:\n",
        );
        assert_eq!(parse_definition(&text, None, None).unwrap().max_runtime_seconds, Some(3600));
        let text = VALID_BASE.replace(
            "  steps:\n",
            "  maxRuntimeSeconds: 0\n  steps:\n",
        );
        assert_eq!(parse_definition(&text, None, None).unwrap().max_runtime_seconds, None);
        let text = VALID_BASE.replace(
            "  steps:\n",
            "  maxRuntimeSeconds: -1\n  steps:\n",
        );
        assert_eq!(parse_definition(&text, None, None).unwrap_err().path, "spec.maxRuntimeSeconds");
    }

    #[test]
    fn resource_caps_are_enforced() {
        let cases: [(&str, &str, &str); 7] = [
            ("  retryLimit: 101\n", "spec.retryLimit", "retry"),
            ("  timeoutSeconds: 2592001\n", "spec.timeoutSeconds", "timeout"),
            ("  maxRuntimeSeconds: 2592001\n", "spec.maxRuntimeSeconds", "max runtime"),
            ("  array:\n    count: 10001\n", "spec.array.count", "array count"),
            ("  schedule:\n    freq: daily\n    time: \"00:00\"\n    interval: 31536001\n", "spec.schedule.interval", "interval"),
            ("  schedule:\n    freq: daily\n    time: \"00:00\"\n    maxRuns: 100001\n", "spec.schedule.maxRuns", "maxRuns"),
            ("  array:\n    count: 2\n    start: 9223372036854775807\n", "spec.array", "overflow"),
        ];
        for (insert, path, label) in cases {
            let text = VALID_BASE.replace("  steps:\n", &format!("{insert}  steps:\n"));
            let e = parse_definition(&text, None, None).expect_err(label);
            assert_eq!(e.path, path, "wrong path for {label}");
        }
        // steps / ds / ports caps
        let mut many_steps = String::from("apiVersion: jobque/v1\nkind: Job\nspec:\n  steps:\n");
        for _ in 0..65 { many_steps.push_str("    - image: alpine\n      command: [\"/bin/true\"]\n"); }
        assert_eq!(parse_definition(&many_steps, None, None).unwrap_err().path, "spec.steps");
    }

    #[test]
    fn dependencies_and_dsn_templates_are_parsed() {
        let text = r#"
apiVersion: jobque/v1
kind: Job
metadata: { name: child }
spec:
  dependsOn: [base, etl]
  after: ["3.jobque.local"]
  output: /out/{index}/{date}.log
  steps:
    - image: alpine
      command: ["/bin/true"]
      outputs:
        - name: result
          dsn: /out/{job_id}-{attempt}.json
          disp: NEW
"#;
        let spec = parse_definition(text, None, None).expect("valid dependency job");
        assert_eq!(spec.depends_on, vec!["base", "etl"]);
        assert_eq!(spec.after, vec!["3.jobque.local"]);
        assert_eq!(spec.output.as_deref(), Some("/out/{index}/{date}.log"));
        assert_eq!(spec.steps[0].outputs[0].dsn, "/out/{job_id}-{attempt}.json");

        let bad = text.replace("/out/{index}/{date}.log", "/out/{nope}.log");
        let e = parse_definition(&bad, None, None).expect_err("unknown placeholder");
        assert_eq!(e.path, "spec.output");

        let bad_dep = text.replace("dependsOn: [base, etl]", "dependsOn: [\"../escape\"]");
        let e = parse_definition(&bad_dep, None, None).expect_err("bad dependency id");
        assert_eq!(e.path, "spec.dependsOn[0]");
    }

    #[test]
    fn secrets_are_references_not_values() {
        let text = r#"
apiVersion: jobque/v1
kind: Job
metadata: { name: secret-job }
spec:
  steps:
    - image: alpine
      command: ["/bin/true"]
      secrets:
        API_TOKEN: api_token
        DB_PASSWORD: db/password
"#;
        let e = parse_definition(text, None, None).expect_err("slash in reference");
        assert_eq!(e.path, "spec.steps[0].secrets.DB_PASSWORD");
        let good = text.replace("db/password", "db_password");
        let spec = parse_definition(&good, None, None).expect("valid secret refs");
        assert_eq!(spec.steps[0].secrets.get("API_TOKEN").map(String::as_str), Some("api_token"));
        assert_eq!(spec.steps[0].secrets.get("DB_PASSWORD").map(String::as_str), Some("db_password"));
        let bad_key = good.replace("API_TOKEN", "JOBQUE_TOKEN");
        let e = parse_definition(&bad_key, None, None).expect_err("reserved key");
        assert_eq!(e.path, "spec.steps[0].secrets");
    }

    #[test]
    fn extends_rejects_traversal_symlink_oversize_and_depth() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "jobque_extends_security_{}_{}",
            std::process::id(),
            nanos
        ));
        let cat = dir.join("cat");
        std::fs::create_dir_all(&cat).expect("catalog dir");
        let cat_s = cat.to_string_lossy().to_string();

        fn definition(extends: Option<&str>) -> String {
            let ext = extends
                .map(|id| format!("  extends: {}\n", id))
                .unwrap_or_default();
            format!(
                "apiVersion: jobque/v1\nkind: Job\nmetadata: {{ name: ext }}\nspec:\n{}  steps:\n    - name: s\n      image: alpine\n      command: [\"/bin/true\"]\n",
                ext
            )
        }

        let outside = dir.join("outside.yaml");
        std::fs::write(&outside, definition(None)).expect("outside definition");

        // A base id must be a plain id; `..` is rejected before any read.
        let child = definition(Some("../outside"));
        let e = parse_with_extends(&child, "child", &cat_s, None, None)
            .expect_err("traversal must be rejected");
        assert_eq!(e.path, "spec.extends");

        // A symlinked parent is refused even if it points inside the catalog.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, cat.join("linkbase.yaml")).expect("symlink");
            let child = definition(Some("linkbase"));
            let e = parse_with_extends(&child, "child", &cat_s, None, None)
                .expect_err("symlink must be rejected");
            assert!(e.message.contains("symlink"), "{}", e.message);
        }

        // Oversized parents are refused before parsing.
        std::fs::write(
            cat.join("big.yaml"),
            "x".repeat(MAX_EXTENDS_BYTES as usize + 1),
        )
        .expect("oversize base");
        let child = definition(Some("big"));
        let e = parse_with_extends(&child, "child", &cat_s, None, None)
            .expect_err("oversize must be rejected");
        assert!(e.message.contains("too large"), "{}", e.message);

        // The extends chain is bounded.
        for i in 0..(MAX_EXTENDS_DEPTH + 1) {
            let next = if i + 1 < MAX_EXTENDS_DEPTH + 1 {
                Some(format!("d{}", i + 1))
            } else {
                None
            };
            std::fs::write(
                cat.join(format!("d{}.yaml", i)),
                definition(next.as_deref()),
            )
            .expect("chain file");
        }
        let child = definition(Some("d0"));
        let e = parse_with_extends(&child, "child", &cat_s, None, None)
            .expect_err("deep chain must be rejected");
        assert!(e.message.contains("too deep"), "{}", e.message);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn job_names_are_single_line_and_bounded() {
        assert!(validate_job_name("日本語 job").is_ok());
        assert!(validate_job_name("a\nb").is_err());
        assert!(validate_job_name("a\rb").is_err());
        assert!(validate_job_name("a\u{1b}b").is_err());
        assert!(validate_job_name(&"x".repeat(257)).is_err());
        // The name is written into a mail Subject; a CR/LF must be rejected
        // at parse time, not only escaped by the notifier.
        let text = MINIMAL.replace(
            "name: smoke",
            "name: \"evil\\nBcc: attacker@example.com\"",
        );
        let e = parse_definition(&text, None, None).unwrap_err();
        assert_eq!(e.path, "metadata.name");
        assert!(e.message.contains("control"), "{}", e.message);
    }
}
