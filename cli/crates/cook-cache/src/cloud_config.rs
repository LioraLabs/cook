//! Parse `.cook/cloud.toml` — the project-level cloud config.
//!
//! Spec §9. The file is optional; if missing or empty, defaults apply.

use std::path::Path;
use std::time::Duration;

use crate::backend::BackendConfig;
use serde::Deserialize;

// COOK-421. The size grammar and its accepted-forms vocabulary are law with
// two consumers — this file and `cook cache gc --max-size` — so they live in
// `cook_contracts::size`. Imported rather than re-exported: a courier is how
// `cook-cli` came to read them as `cook_engine::cook_cache::parse_size`.
use cook_contracts::size::{parse_size, SIZE_LITERAL_HELP};

/// Env var that turns publishing off for one invocation (and for the audit
/// sandbox's child cook). Its one home: the CLI reads it, the sandbox sets it.
pub const NO_PUBLISH_ENV: &str = "COOK_NO_PUBLISH";

/// serde default for `CloudSection::publish` — absent key means "publish".
fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct CloudConfig {
    #[serde(default)]
    pub cloud: CloudSection,
    #[serde(default)]
    pub cache: CacheSection,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CloudSection {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub endpoint: Option<String>,
    #[serde(default)]
    pub project: Option<String>,

    // CS-0057 backend tunables. All optional; absent values fall back to
    // `BackendConfig::default()`. Honoured by `LocalBackend` for
    // `max_artifact_bytes` only; the timeout / retry / backoff knobs are
    // honoured by `CloudBackend` (CS-0058).
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    #[serde(default)]
    pub max_retries: Option<u32>,
    #[serde(default)]
    pub backoff_initial_ms: Option<u64>,
    #[serde(default)]
    pub backoff_max_ms: Option<u64>,
    #[serde(default)]
    pub max_artifact_mib: Option<u64>,
    /// COOK-168. When `false`, this client operates in read-only mode:
    /// cache lookups still work, but no artifacts are uploaded to the
    /// shared store. Defaults to `true` (publish enabled) when absent.
    /// Unlike a one-off `--no-publish`, it covers every invocation, so the
    /// entries recorded locally are never promoted by a later publishing run.
    #[serde(default = "default_true")]
    pub publish: bool,
    /// When `false`, a run skips its `GET /v1/health` probe: for a caller
    /// that has just checked the store itself. Defaults to `true`.
    #[serde(default = "default_true")]
    pub health_check: bool,
}

impl Default for CloudSection {
    fn default() -> Self {
        Self {
            enabled: false,
            endpoint: None,
            project: None,
            timeout_secs: None,
            max_retries: None,
            backoff_initial_ms: None,
            backoff_max_ms: None,
            max_artifact_mib: None,
            publish: true,
            health_check: true,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct CacheSection {
    #[serde(default)]
    pub ignore_env: Vec<String>,
    #[serde(default)]
    pub cache_dir: Option<String>,
    /// COOK-232. `[cache] max_size = "20GB"` — the CAS budget consumed by
    /// `cook cache du`'s over/under-budget line. Absent means "no budget,
    /// no warning" (today's behaviour). Stored as the raw literal; parsed
    /// on demand by `CloudConfig::max_size_bytes` so a bad literal is a
    /// deferred, nameable error rather than a load-time panic.
    #[serde(default)]
    pub max_size: Option<String>,
    /// `[cache] auto_gc = true` opts in to an automatic sweep
    /// down to the low-water mark when the CAS budget (`max_size`) is
    /// exceeded. Defaults to `false` (warn-only) — milestone decision D4:
    /// Cook's CAS is machine-global by default, so an automatic sweep
    /// could delete artifacts belonging to a project the user is not even
    /// building right now. Enforcement is opt-in; the default must never
    /// silently flip. Deliberately uncoupled from `max_size` at load
    /// time: `auto_gc = true` with no `max_size` set is not an error,
    /// it's just a no-op (no budget, no check, no sweep).
    #[serde(default)]
    pub auto_gc: bool,
    /// Maximum retained stdout/stderr bytes per unit observation.
    /// Defaults to 1 MiB.
    #[serde(default)]
    pub observation_max_bytes: Option<u64>,
}

#[derive(Debug)]
pub enum CloudConfigError {
    Io(std::io::Error),
    Parse(toml::de::Error),
    MissingProject,
    /// CS-0058. `cloud.enabled = true` but no endpoint configured. The
    /// engine cannot construct a `CloudBackend` without one. Distinct from
    /// `MissingProject` so the diagnostic names the right field.
    MissingEndpoint,
    /// CS-0058 / CS-0059. `cloud.enabled = true` but no API key was
    /// resolved from `COOK_CLOUD_API_KEY`. The engine refuses to construct a
    /// `CloudBackend` without a bearer token; no HTTP request is ever sent
    /// unauthenticated. Pre-CS-0059 a `[cloud] api_key` TOML field was a
    /// secondary source; that field was removed to close the
    /// secret-in-checked-in-config foot-gun.
    MissingApiKey,
    /// COOK-232. `[cache] max_size` was set but its literal did not parse
    /// as a decimal number with an optional unit suffix. Carries the
    /// offending literal verbatim so the message can name it.
    BadMaxSize(String),
}

impl std::fmt::Display for CloudConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "reading .cook/cloud.toml: {e}"),
            Self::Parse(e) => write!(f, "parsing .cook/cloud.toml: {e}"),
            Self::MissingProject => write!(
                f,
                "[cloud] enabled=true but [cloud] project is missing — \
                 set `project = \"...\"` in .cook/cloud.toml or set `enabled = false`"
            ),
            Self::MissingEndpoint => write!(
                f,
                "[cloud] enabled=true but [cloud] endpoint is missing — \
                 set `endpoint = \"https://...\"` in .cook/cloud.toml or set `enabled = false`"
            ),
            Self::MissingApiKey => write!(
                f,
                "[cloud] enabled=true but no API key resolved — \
                 export COOK_CLOUD_API_KEY=<your-token> \
                 (interactive `cook cloud login` is planned in a future release)"
            ),
            Self::BadMaxSize(lit) => write!(
                f,
                "[cache] max_size = {lit:?} is not a valid size — \
                 expected {SIZE_LITERAL_HELP}, e.g. \"20GB\" or \"512 MiB\""
            ),
        }
    }
}

impl std::error::Error for CloudConfigError {}

/// Cook's per-user cache root: `dirs::cache_dir()/cook` (honours
/// `XDG_CACHE_HOME`), else `std::env::temp_dir()/cook`. The one place that
/// decision is made; the artifact store and the verify sandbox both hang off it.
pub fn user_cache_root() -> std::path::PathBuf {
    dirs::cache_dir().unwrap_or_else(std::env::temp_dir).join("cook")
}

impl CloudConfig {
    /// Load `.cook/cloud.toml` from `project_root`. Returns `Default` if absent.
    /// Validates that `project` is set when `cloud.enabled = true`.
    pub fn load_or_default(project_root: &Path) -> Result<Self, CloudConfigError> {
        let path = project_root.join(".cook").join("cloud.toml");
        let cfg = if !path.exists() {
            Self::default()
        } else {
            let bytes = std::fs::read_to_string(&path).map_err(CloudConfigError::Io)?;
            toml::from_str::<Self>(&bytes).map_err(CloudConfigError::Parse)?
        };

        if cfg.cloud.enabled {
            if cfg.cloud.project.is_none() {
                return Err(CloudConfigError::MissingProject);
            }
            // CS-0058: cloud-enabled must have an endpoint and a resolvable
            // API key. Endpoint check is path-only (no URL parse) — keeping
            // the validator dependency-free; URL validity is the
            // CloudBackend constructor's concern (it surfaces a Transient
            // health-check failure if unreachable).
            if cfg.cloud.endpoint.is_none() {
                return Err(CloudConfigError::MissingEndpoint);
            }
            if cfg.resolved_api_key().is_none() {
                return Err(CloudConfigError::MissingApiKey);
            }
        }
        Ok(cfg)
    }

    /// CS-0058 / CS-0059. Resolve the bearer-token API key for
    /// `CloudBackend` requests from `COOK_CLOUD_API_KEY`. An empty env var
    /// (`COOK_CLOUD_API_KEY=""`) is treated as unset. Returns `None` when
    /// no key is available — `load_or_default` then surfaces
    /// `CloudConfigError::MissingApiKey` when `cloud.enabled = true`.
    /// CS-0059 dropped the secondary `[cloud] api_key` TOML form because
    /// that field encouraged committing secrets in shared repositories.
    pub fn resolved_api_key(&self) -> Option<String> {
        resolve_api_key()
    }

    /// CS-0196: the project identity that enters cache keys — exactly the
    /// configured `[cloud] project` value, or empty when unconfigured. Never
    /// derived from the checkout location: two clones of one repository under
    /// different directory names MUST share cache entries, and a
    /// directory-name segment in the key forecloses exactly that. (The old
    /// `project_id_or_fallback` put the checkout dir's name here; it was only
    /// ever safe because nothing wired it into registration.)
    pub fn project_id_for_keys(&self) -> String {
        self.cloud.project.clone().unwrap_or_default()
    }

    pub fn cache_ignore_env(&self) -> &[String] {
        &self.cache.ignore_env
    }

    pub fn cache_dir(&self) -> Option<&str> {
        self.cache.cache_dir.as_deref()
    }

    /// Resolve the local artifact-store directory with the same precedence
    /// `cook-engine::run::build_cache_ctx` uses to construct `LocalBackend`:
    /// `[cache] cache_dir` verbatim (as `PathBuf::from`, no join / canonicalize)
    /// if set, else `dirs::cache_dir()/cook/cloud`, else
    /// `std::env::temp_dir()/cook/cloud`.
    ///
    /// COOK-232: pulled out of `build_cache_ctx` so `cook cache du` reads the
    /// exact same directory the engine writes to — one implementation, no
    /// drift between the two callers.
    pub fn resolved_cache_dir(&self) -> std::path::PathBuf {
        self.cache_dir()
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| user_cache_root().join("cloud"))
    }

    /// COOK-232. `[cache] max_size` resolved to a byte budget. `None` when
    /// unset — "no budget, no warning" (today's behaviour). `Err` names the
    /// offending literal when set but unparseable; this never silently
    /// falls back to "no budget" on a typo. The warning that consumes this
    /// value (`cook cache du`'s over/under-budget line) and the `auto_gc`
    /// knob both belong to COOK-235, not here.
    pub fn max_size_bytes(&self) -> Result<Option<u64>, CloudConfigError> {
        match &self.cache.max_size {
            None => Ok(None),
            Some(lit) => parse_size(lit)
                .map(Some)
                .ok_or_else(|| CloudConfigError::BadMaxSize(lit.clone())),
        }
    }

    /// The raw `[cache] max_size` literal exactly as the user
    /// typed it, for echoing back in the `cook cache gc --max-size
    /// <literal>` remediation line. Returns the literal verbatim — even
    /// one `max_size_bytes()` would reject — so this is a raw echo, not a
    /// validated accessor; it never re-renders through a byte formatter,
    /// so `"20GB"` stays `"20GB"` rather than becoming `"20 GB"`.
    pub fn max_size_literal(&self) -> Option<&str> {
        self.cache.max_size.as_deref()
    }

    /// Whether an exceeded `[cache] max_size` budget triggers an
    /// automatic sweep to the low-water mark, versus warn-only. Defaults
    /// to `false` — see the field doc on `CacheSection::auto_gc` for the
    /// milestone-D4 rationale. Uncoupled from `max_size`: `true` with no
    /// budget configured means no check ever runs, not an error.
    pub fn auto_gc(&self) -> bool {
        self.cache.auto_gc
    }

    pub fn observation_max_bytes(&self) -> u64 {
        self.cache.observation_max_bytes.unwrap_or(1024 * 1024)
    }

    /// Whether this client publishes produced artifacts to the shared store.
    /// Defaults to `true`; a `[cloud] publish = false` makes the client
    /// read-only (fetch-by-key still works). Honoured globally by the
    /// executor's upload paths (COOK-168).
    pub fn publish(&self) -> bool {
        self.cloud.publish
    }

    /// Build a `BackendConfig` for this project (CS-0057). Starts from
    /// `BackendConfig::default()` and overrides each field that the
    /// `[cloud]` section in `.cook/cloud.toml` set. Unset fields keep
    /// their default; this is the cloud-toml-empty-or-absent identity.
    pub fn backend_config(&self) -> BackendConfig {
        let mut cfg = BackendConfig::default();
        if let Some(secs) = self.cloud.timeout_secs {
            cfg.timeout = Duration::from_secs(secs);
        }
        if let Some(n) = self.cloud.max_retries {
            cfg.max_retries = n;
        }
        if let Some(ms) = self.cloud.backoff_initial_ms {
            cfg.backoff_initial = Duration::from_millis(ms);
        }
        if let Some(ms) = self.cloud.backoff_max_ms {
            cfg.backoff_max = Duration::from_millis(ms);
        }
        if let Some(mib) = self.cloud.max_artifact_mib {
            cfg.max_artifact_bytes = mib.saturating_mul(1024 * 1024);
        }
        cfg
    }
}

#[cfg(test)]
#[path = "tests/cloud_config_tests.rs"]
mod tests;

/// The one token rule: `COOK_CLOUD_API_KEY`, with an empty value read as unset.
/// Shared by the cloud client and `cook cache serve`.
pub fn resolve_api_key() -> Option<String> {
    std::env::var(crate::cloud_backend::API_KEY_ENV)
        .ok()
        .filter(|v| !v.is_empty())
}
