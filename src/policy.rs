//! Runtime security policy: image allowlist, port exposure, container identity.
use std::fs;
use std::sync::Arc;
use crate::model::*;
use crate::yaml;

/// Conservative defaults: only images used by the documented examples.
pub const DEFAULT_ALLOWED_IMAGES: &[&str] = &[
    "alpine", "alpine:latest", "alpine:3.20", "python:3.12-alpine",
];
pub const DEFAULT_CONTAINER_UID: u32 = 65534;
pub const DEFAULT_CONTAINER_GID: u32 = 65534;

/// Per-image runtime overrides. Defaults keep jobque's hardened sandbox;
/// a profile must opt out explicitly (and an operator must add the image to
/// the allowlist separately -- a profile never grants allowlist access).
#[derive(Clone, Debug)]
pub struct ImageProfile {
    /// Docker `--entrypoint` override; None keeps the image's ENTRYPOINT.
    pub entrypoint: Option<String>,
    /// Docker `--user` override (e.g. "10000:10000"); None keeps the daemon default.
    pub user: Option<String>,
    /// Omit `--cap-drop ALL` when false. Default true.
    pub cap_drop: bool,
    /// Omit `--security-opt no-new-privileges` when false. Default true.
    pub no_new_privileges: bool,
    /// Extra container env vars; keys already in the job environment win.
    pub env: Vec<(String, String)>,
}

impl Default for ImageProfile {
    fn default() -> Self {
        Self {
            entrypoint: None,
            user: None,
            cap_drop: true,
            no_new_privileges: true,
            env: Vec::new(),
        }
    }
}

/// Operator-approved exceptions for images whose upstream entrypoint cannot
/// run inside jobque's hardened container sandbox. Keep this list explicit
/// and review it when the upstream image changes.
fn builtin_image_profiles() -> Vec<(String, ImageProfile)> {
    vec![(
        normalize_image("nousresearch/hermes-agent:latest"),
        ImageProfile {
            // The stock s6 overlay entrypoint needs root/CAP_CHOWN to repair
            // /run and supplementary groups, which jobque deliberately does
            // not grant. Run the Hermes CLI directly and point it at the
            // writable /work scratch instead of the image's root-owned
            // /opt/data. This keeps the default UID (daemon) and
            // --cap-drop ALL + no-new-privileges.
            entrypoint: Some("/opt/hermes/bin/hermes".into()),
            env: vec![
                ("HERMES_HOME".into(), "/work".into()),
                ("HOME".into(), "/work".into()),
            ],
            ..ImageProfile::default()
        },
    )]
}

#[derive(Clone, Debug)]
pub struct SecurityPolicy {
    pub allowed_images: Vec<String>,
    pub allow_public_ports: bool,
    pub container_uid: u32,
    pub container_gid: u32,
    pub allow_root: bool,
    /// Accept user-added allowlist entries from the DB (`jobqtop image add`).
    /// Disable with `--no-user-images` for a strict operator-only allowlist.
    pub user_images_allowed: bool,
    pub profiles: Vec<(String, ImageProfile)>,
}

impl Default for SecurityPolicy {
    fn default() -> Self {
        Self {
            allowed_images: DEFAULT_ALLOWED_IMAGES.iter().map(|s| s.to_string()).collect(),
            allow_public_ports: false,
            container_uid: DEFAULT_CONTAINER_UID,
            container_gid: DEFAULT_CONTAINER_GID,
            allow_root: false,
            user_images_allowed: true,
            profiles: builtin_image_profiles(),
        }
    }
}

/// Normalize an image reference for allowlist comparison:
/// `alpine` -> `alpine:latest`, digest part is kept for exact matching.
pub fn normalize_image(image: &str) -> String {
    let (name, digest) = match image.split_once('@') {
        Some((n, d)) => (n, format!("@{}", d)),
        None => (image, String::new()),
    };
    let has_tag = name.rsplit('/').next().unwrap_or(name).contains(':');
    if has_tag { format!("{}{}", name, digest) } else { format!("{}:latest{}", name, digest) }
}

/// Compare an allowlist pattern against an image reference. Both sides are
/// normalized first; a pattern ending in `:*` matches any tag of that
/// repository (`alpine:*` matches `alpine:3.21` but not `python:3`).
pub fn image_matches(pattern: &str, image: &str) -> bool {
    let n = normalize_image(image);
    if let Some(prefix) = pattern.strip_suffix(":*") {
        n.starts_with(prefix) && n[prefix.len()..].starts_with(':')
    } else {
        n == *pattern
    }
}

/// Validate a user-supplied allowlist entry. Accepts any valid docker image
/// reference plus the allowlist wildcard form `repo:*` (single `*` tag only;
/// digests cannot be combined with the wildcard).
pub fn validate_allowlist_entry(entry: &str) -> Result<(), String> {
    if let Some(base) = entry.strip_suffix(":*") {
        if base.is_empty() || base.contains('@') {
            return Err("allowlist wildcard must be a repository name (repo:*)".into());
        }
        yaml::validate_image(base).map_err(|e| format!("invalid allowlist entry: {}", e))?;
        return Ok(());
    }
    yaml::validate_image(entry).map_err(|e| format!("invalid allowlist entry: {}", e))
}

impl SecurityPolicy {
    pub fn build(
        images: &[String],
        allowlist_path: Option<&str>,
        allow_public_ports: bool,
        container_uid: Option<u32>,
        container_gid: Option<u32>,
        allow_root: bool,
        no_user_images: bool,
    ) -> Result<Arc<SecurityPolicy>, String> {
        let mut p = SecurityPolicy::default();
        p.allow_public_ports = allow_public_ports;
        p.container_uid = container_uid.unwrap_or_else(|| unsafe { libc::getuid() });
        p.container_gid = container_gid.unwrap_or_else(|| unsafe { libc::getgid() });
        p.allow_root = allow_root;
        p.user_images_allowed = !no_user_images;
        if let Some(path) = allowlist_path {
            let text = fs::read_to_string(crate::util::home_expand(path))
                .map_err(|e| format!("image-allowlist {}: {}", path, e))?;
            let mut v = Vec::new();
            for line in text.lines() {
                let line = line.trim();
                if line.is_empty() || line.starts_with('#') { continue; }
                v.push(normalize_image(line));
            }
            p.allowed_images = v;
        } else if !images.is_empty() {
            p.allowed_images = images.iter().map(|s| normalize_image(s)).collect();
        }
        if p.allowed_images.is_empty() {
            return Err("security policy has an empty image allowlist".into());
        }
        Ok(Arc::new(p))
    }

    pub fn image_allowed(&self, image: &str) -> bool {
        self.allowed_images.iter().any(|p| image_matches(p, image))
    }

    /// Check `image` against the base allowlist and the user-added entries
    /// passed in `extra` (read from the DB by the caller). When
    /// `user_images_allowed` is false the extra entries are ignored.
    pub fn image_allowed_with(&self, image: &str, extra: &[String]) -> bool {
        self.image_allowed(image)
            || (self.user_images_allowed && extra.iter().any(|p| image_matches(p, image)))
    }

    /// Look up the operator-approved runtime profile for an image. This is
    /// read after `image_allowed`; it never grants allowlist access.
    pub fn profile_for(&self, image: &str) -> Option<&ImageProfile> {
        let n = normalize_image(image);
        self.profiles.iter().find(|(pattern, _)| image_matches(pattern, &n)).map(|(_, p)| p)
    }

    /// Validate every step of a spec against the active policy, including the
    /// user-added allowlist entries in `extra`.
    pub fn validate_spec(&self, spec: &JobSpec, extra: &[String]) -> Result<(), String> {
        self.validate_steps(&spec.steps, extra)
    }

    pub fn validate_steps(&self, steps: &[Step], extra: &[String]) -> Result<(), String> {
        for (i, step) in steps.iter().enumerate() {
            if !self.image_allowed_with(&step.image, extra) {
                return Err(format!("spec.steps[{}].image: image '{}' is not in the allowlist", i, step.image));
            }
            if !self.allow_public_ports {
                for port in &step.ports {
                    if port.bind == "0.0.0.0" {
                        return Err(format!("spec.steps[{}].ports: publishing on 0.0.0.0 requires --allow-public-ports", i));
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hermes_profile_is_hardened_except_entrypoint() {
        let p = SecurityPolicy::default();
        let prof = p.profile_for("nousresearch/hermes-agent:latest").expect("hermes profile");
        assert_eq!(prof.entrypoint.as_deref(), Some("/opt/hermes/bin/hermes"));
        assert!(prof.cap_drop, "caps stay dropped by default");
        assert!(prof.no_new_privileges, "no-new-privileges stays on by default");
        assert!(prof.user.is_none(), "UID stays the daemon default");
        let env: std::collections::BTreeMap<_, _> = prof.env.iter().cloned().collect();
        assert_eq!(env.get("HERMES_HOME").map(String::as_str), Some("/work"));
        assert_eq!(env.get("HOME").map(String::as_str), Some("/work"));
    }

    #[test]
    fn profile_matches_tagless_reference() {
        let p = SecurityPolicy::default();
        assert!(p.profile_for("nousresearch/hermes-agent").is_some());
        assert!(p.profile_for("nousresearch/hermes-agent:dev").is_none());
    }

    #[test]
    fn profile_does_not_bypass_allowlist() {
        let mut p = SecurityPolicy::default();
        p.allowed_images = vec!["python:3.12-alpine".into()];
        assert!(p.profile_for("nousresearch/hermes-agent:latest").is_some());
        assert!(!p.image_allowed("nousresearch/hermes-agent:latest"));
    }

    #[test]
    fn profile_can_opt_out_of_hardening() {
        let prof = ImageProfile {
            cap_drop: false,
            no_new_privileges: false,
            user: Some("10000:10000".into()),
            ..ImageProfile::default()
        };
        assert!(!prof.cap_drop);
        assert!(!prof.no_new_privileges);
        assert_eq!(prof.user.as_deref(), Some("10000:10000"));
        let d = ImageProfile::default();
        assert!(d.cap_drop && d.no_new_privileges && d.user.is_none() && d.entrypoint.is_none());
    }

    #[test]
    fn wildcard_pattern_matches_any_tag_of_the_repo_only() {
        assert!(image_matches("alpine:*", "alpine:3.21"));
        assert!(image_matches("alpine:*", "alpine")); // :latest is still a tag
        assert!(!image_matches("alpine:*", "python:3.20"));
        assert!(image_matches("alpine:3.20", "alpine:3.20"));
        assert!(!image_matches("alpine:3.20", "alpine:3.21"));
    }

    #[test]
    fn user_images_extend_the_base_allowlist() {
        let p = SecurityPolicy::default();
        let extra = vec!["ubuntu:22.04".to_string()];
        assert!(p.image_allowed_with("ubuntu:22.04", &extra));
        assert!(!p.image_allowed_with("ubuntu:20.04", &extra));
        let mut strict = SecurityPolicy::default();
        strict.user_images_allowed = false;
        assert!(!strict.image_allowed_with("ubuntu:22.04", &extra));
        assert!(p.image_allowed("python:3.12-alpine"));
    }

    #[test]
    fn validate_allowlist_entry_accepts_references_and_wildcards() {
        assert!(validate_allowlist_entry("alpine:*").is_ok());
        assert!(validate_allowlist_entry("ubuntu:24.04").is_ok());
        assert!(validate_allowlist_entry("ghcr.io/org/img:tag").is_ok());
        assert!(validate_allowlist_entry("reg:5000/org/img").is_ok());
        assert!(validate_allowlist_entry(&format!("img@sha256:{}", "a".repeat(64))).is_ok());
        assert!(validate_allowlist_entry("--privileged").is_err());
        assert!(validate_allowlist_entry("img:*x*").is_err());
        assert!(validate_allowlist_entry("img@*").is_err());
        assert!(validate_allowlist_entry("*").is_err());
        assert!(validate_allowlist_entry("").is_err());
    }
}
