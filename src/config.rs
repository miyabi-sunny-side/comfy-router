//! Declarative YAML configuration for `comfy-router`.
use serde::Deserialize;
use std::collections::HashSet;

pub const DEFAULT_TIMEOUT_MS: u64 = 30_000;
pub const MIN_TIMEOUT_MS: u64 = 1_000;
pub const DEFAULT_RAM_WAIT_SECONDS: u64 = 120;

#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub backends: Vec<BackendConfig>,
    pub routes: Vec<RouteRule>,
    pub default_backend: String,
    pub timeout_ms: u64,
    pub ram_wait_seconds: u64,
}

impl Config {
    #[must_use]
    pub fn backend(&self, id: &str) -> Option<&BackendConfig> {
        self.backends.iter().find(|b| b.id == id)
    }

    /// Returns the default backend configuration.
    ///
    /// # Panics
    /// Cannot panic on configs returned by [`parse`], which validates `default_backend`.
    #[must_use]
    pub fn default_backend_config(&self) -> &BackendConfig {
        self.backend(&self.default_backend)
            .expect("validated config always contains default_backend")
    }
    /// Returns all backends belonging to `group`, or all backends when `group == "all"`.
    #[must_use]
    pub fn backends_in_group(&self, group: &str) -> Vec<&BackendConfig> {
        if group == crate::lease::ALL_GROUP {
            self.backends.iter().collect()
        } else {
            self.backends
                .iter()
                .filter(|b| b.effective_gpu_group() == group)
                .collect()
        }
    }

    /// Returns the largest `min_free_ram_gb` required among backends in `group`.
    #[must_use]
    pub fn group_min_free_ram_gb(&self, group: &str) -> f64 {
        self.backends_in_group(group)
            .into_iter()
            .map(|b| b.min_free_ram_gb)
            .fold(0.0_f64, f64::max)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct BackendConfig {
    pub id: String,
    pub url: String,
    pub gpu_group: Option<String>,
    pub manage_models: bool,
    pub free_after_job: bool,
    pub receive_uploads: bool,
    pub min_free_ram_gb: f64,
}

impl BackendConfig {
    /// Returns the configured `gpu_group`, falling back to the backend's own `id`.
    #[must_use]
    pub fn effective_gpu_group(&self) -> &str {
        self.gpu_group.as_deref().unwrap_or(&self.id)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteRule {
    pub name: String,
    pub class_types: Vec<String>,
    pub inputs_contain: Vec<String>,
    pub backend: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    backends: Vec<RawBackend>,
    #[serde(default)]
    routes: Vec<RawRoute>,
    default_backend: String,
    timeout_ms: Option<u64>,
    ram_wait_seconds: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawBackend {
    id: String,
    url: String,
    #[serde(default)]
    gpu_group: Option<String>,
    #[serde(default = "default_true")]
    manage_models: bool,
    #[serde(default)]
    free_after_job: bool,
    #[serde(default = "default_true")]
    receive_uploads: bool,
    #[serde(default)]
    min_free_ram_gb: f64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRoute {
    name: String,
    #[serde(default)]
    class_types: Vec<String>,
    #[serde(default)]
    inputs_contain: Vec<String>,
    backend: String,
}

const fn default_true() -> bool {
    true
}

pub(crate) fn validate_id(id: &str, what: &str) -> Result<(), String> {
    let mut chars = id.chars();
    let ok = chars
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_');
    if ok {
        Ok(())
    } else {
        Err(format!(
            "{what} id {id:?} must contain only lower-case letters, digits, '-' or '_'"
        ))
    }
}

pub(crate) fn validate_http_url(url: &str, what: &str) -> Result<String, String> {
    let trimmed = url.trim_end_matches('/');
    let rest = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"));
    if rest.is_some_and(|tail| !tail.is_empty() && !tail.chars().any(char::is_whitespace)) {
        Ok(trimmed.to_owned())
    } else {
        Err(format!("{what} {url:?} must be an http:// or https:// URL"))
    }
}

/// Parses and validates a `router.yaml` document.
///
/// # Errors
/// Returns a descriptive error naming the invalid backend, route, or setting.
pub fn parse(yaml: &str) -> Result<Config, String> {
    let raw: RawConfig = serde_norway::from_str(yaml).map_err(|e| e.to_string())?;
    if raw.backends.is_empty() {
        return Err("backends: the file needs at least one backend".into());
    }

    let mut seen_backends = HashSet::new();
    let mut backends = Vec::with_capacity(raw.backends.len());
    for (i, rb) in raw.backends.into_iter().enumerate() {
        let ctx = format!("backends[{i}]");
        validate_id(&rb.id, &ctx)?;
        if !seen_backends.insert(rb.id.clone()) {
            return Err(format!("backend {:?} is listed twice", rb.id));
        }
        let url = validate_http_url(&rb.url, &format!("{ctx}.url"))?;
        if let Some(group) = rb.gpu_group.as_deref() {
            validate_id(group, &format!("{ctx}.gpu_group"))?;
            if group == crate::lease::ALL_GROUP {
                return Err(format!("{ctx}.gpu_group {group:?} is reserved"));
            }
        }
        if !rb.min_free_ram_gb.is_finite() || rb.min_free_ram_gb < 0.0 {
            return Err(format!(
                "{ctx}.min_free_ram_gb must be a non-negative number"
            ));
        }
        backends.push(BackendConfig {
            id: rb.id,
            url,
            gpu_group: rb.gpu_group,
            manage_models: rb.manage_models,
            free_after_job: rb.free_after_job,
            receive_uploads: rb.receive_uploads,
            min_free_ram_gb: rb.min_free_ram_gb,
        });
    }

    if !backends.iter().any(|b| b.receive_uploads) {
        return Err("backends: at least one backend must have receive_uploads enabled".into());
    }
    if !seen_backends.contains(&raw.default_backend) {
        return Err(format!(
            "default_backend {:?} does not match any backend",
            raw.default_backend
        ));
    }

    let mut routes = Vec::with_capacity(raw.routes.len());
    for (i, rr) in raw.routes.into_iter().enumerate() {
        let ctx = format!("routes[{i}]");
        if rr.name.trim().is_empty() {
            return Err(format!("{ctx}.name must not be empty"));
        }
        if !seen_backends.contains(&rr.backend) {
            return Err(format!(
                "{ctx}.backend {:?} does not match any backend",
                rr.backend
            ));
        }
        let class_types: Vec<String> = rr
            .class_types
            .into_iter()
            .filter(|s| !s.trim().is_empty())
            .collect();
        let inputs_contain: Vec<String> = rr
            .inputs_contain
            .into_iter()
            .filter(|s| !s.trim().is_empty())
            .collect();
        if class_types.is_empty() && inputs_contain.is_empty() {
            return Err(format!(
                "{ctx} ({:?}): specify at least one of class_types or inputs_contain",
                rr.name
            ));
        }
        routes.push(RouteRule {
            name: rr.name,
            class_types,
            inputs_contain,
            backend: rr.backend,
        });
    }

    let timeout_ms = raw
        .timeout_ms
        .unwrap_or(DEFAULT_TIMEOUT_MS)
        .max(MIN_TIMEOUT_MS);
    let ram_wait_seconds = raw.ram_wait_seconds.unwrap_or(DEFAULT_RAM_WAIT_SECONDS);

    Ok(Config {
        backends,
        routes,
        default_backend: raw.default_backend,
        timeout_ms,
        ram_wait_seconds,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r"
backends:
  - id: gpu0
    url: http://127.0.0.1:8188/
    manage_models: true
    free_after_job: false
  - id: gpu1
    url: http://127.0.0.1:8189
    manage_models: true
    free_after_job: true
    receive_uploads: false
    min_free_ram_gb: 6
routes:
  - name: sr-2x
    class_types: [UpscaleModelLoader, ImageUpscaleWithModel]
    backend: gpu1
  - name: seedvr2-3b
    class_types: [SeedVR2Conditioning]
    inputs_contain: [seedvr2_3b]
    backend: gpu1
default_backend: gpu0
";

    #[test]
    fn parses_valid_router_config() {
        let cfg = parse(SAMPLE).expect("valid config");
        assert_eq!(cfg.backends.len(), 2, "two backends");
        assert_eq!(
            cfg.backends[0].url, "http://127.0.0.1:8188",
            "trailing slash stripped"
        );
        assert!(cfg.backends[0].receive_uploads, "default receive_uploads");
        assert!(!cfg.backends[1].receive_uploads, "explicit false");
        assert!(cfg.backends[1].free_after_job, "free_after_job enabled");
        assert_eq!(cfg.routes.len(), 2, "two routes");
        assert_eq!(cfg.default_backend, "gpu0", "default backend");
    }

    #[test]
    fn parses_gpu_groups_and_computes_group_ram_requirement() {
        let cfg = parse(
            r"
backends:
  - id: gpu0
    url: http://127.0.0.1:8188
  - id: gpu1
    url: http://127.0.0.1:8189
    gpu_group: rtx3060
    min_free_ram_gb: 4
  - id: gpu1_alt
    url: http://127.0.0.1:8190
    gpu_group: rtx3060
    min_free_ram_gb: 6
default_backend: gpu0
",
        )
        .expect("valid gpu_group config");
        assert_eq!(
            cfg.backends[0].effective_gpu_group(),
            "gpu0",
            "absent gpu_group falls back to backend id"
        );
        assert_eq!(
            cfg.backends[1].effective_gpu_group(),
            "rtx3060",
            "explicit gpu_group preserved"
        );
        let rtx3060: Vec<&str> = cfg
            .backends_in_group("rtx3060")
            .into_iter()
            .map(|b| b.id.as_str())
            .collect();
        assert_eq!(rtx3060, vec!["gpu1", "gpu1_alt"], "group members listed");
        assert_eq!(
            cfg.backends_in_group("all").len(),
            3,
            "all group returns every backend"
        );
        assert!(
            (cfg.group_min_free_ram_gb("rtx3060") - 6.0).abs() < f64::EPSILON,
            "group RAM requirement takes the max in group"
        );
        assert!(
            (cfg.group_min_free_ram_gb("all") - 6.0).abs() < f64::EPSILON,
            "all group RAM requirement takes the global max"
        );
    }

    #[test]
    fn rejects_invalid_configs() {
        for (yaml, needle) in [
            ("backends: []\ndefault_backend: gpu0", "at least one"),
            (
                "backends: [{id: a, url: 'http://x:1'}, {id: a, url: 'http://x:2'}]\ndefault_backend: a",
                "listed twice",
            ),
            (
                "backends: [{id: a, url: 'ftp://x:1'}]\ndefault_backend: a",
                "http://",
            ),
            (
                "backends: [{id: a, url: 'http://x:1'}]\ndefault_backend: missing",
                "default_backend",
            ),
            (
                "backends: [{id: a, url: 'http://x:1', receive_uploads: false}]\ndefault_backend: a",
                "receive_uploads",
            ),
            (
                "backends: [{id: a, url: 'http://x:1'}]\nroutes: [{name: r, class_types: [X], backend: nope}]\ndefault_backend: a",
                "does not match",
            ),
            (
                "backends: [{id: a, url: 'http://x:1'}]\nroutes: [{name: r, backend: a}]\ndefault_backend: a",
                "at least one",
            ),
            (
                "backends: [{id: a, url: 'http://x:1', min_free_ram_gb: -1}]\ndefault_backend: a",
                "non-negative",
            ),
            (
                "backends: [{id: a, url: 'http://x:1', gpu_group: 'BAD GROUP'}]\ndefault_backend: a",
                "gpu_group",
            ),
            (
                "backends: [{id: a, url: 'http://x:1', gpu_group: all}]\ndefault_backend: a",
                "reserved",
            ),
        ] {
            let err = parse(yaml).expect_err(yaml);
            assert!(err.contains(needle), "{yaml} => {err}");
        }
    }
}
