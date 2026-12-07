//! `freelane.toml` loading, preset merging and credential resolution.
//!
//! Configuration is read once at startup. Every credential reference is
//! resolved here, not on the request path.

use std::collections::{BTreeMap, HashMap};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use axum::http::{HeaderMap, HeaderName, HeaderValue};
use serde::Deserialize;

use crate::presets::{self, PresetAuth, PresetFree};
use crate::secret::{SecretError, SecretRef};
use crate::spec::{AuthStrategy, FreeRule, HeaderLimits, Limits, ProviderSpec};

pub const DEFAULT_PORT: u16 = 8787;
pub const DEFAULT_BIND: &str = "127.0.0.1";
pub const DEFAULT_HEDGE_AFTER_MS: u64 = 900;
pub const DEFAULT_MAX_ATTEMPTS: u32 = 3;
pub const DEFAULT_STICKY_TTL_MINUTES: u64 = 30;

#[derive(Debug, Clone)]
pub struct Config {
    pub server: ServerConfig,
    pub router: RouterConfig,
    pub providers: Vec<ProviderSpec>,
    pub quality: HashMap<String, f64>,
}

#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub port: u16,
    pub bind: String,
}

#[derive(Debug, Clone)]
pub struct RouterConfig {
    pub hedge_after_ms: u64,
    pub max_attempts: u32,
    pub sticky_ttl_minutes: u64,
    /// 0.0 means paid models are never eligible.
    pub max_cost: f64,
}

impl Config {
    /// Load a file and apply `FREELANE_*` overrides.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let text = fs::read_to_string(path).map_err(|source| ConfigError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        let mut config = Self::parse(&text)?;
        config.apply_env()?;
        Ok(config)
    }

    /// Parse configuration text. Used by tests and by `load`.
    pub fn parse(text: &str) -> Result<Self, ConfigError> {
        let document: toml::Value = toml::from_str(text)?;

        let server = match document.get("server") {
            Some(value) => value
                .clone()
                .try_into::<RawServer>()
                .map_err(|err| ConfigError::Invalid(format!("invalid `[server]` table: {err}")))?,
            None => RawServer::default(),
        };

        let router = match document.get("router") {
            Some(value) => value
                .clone()
                .try_into::<RawRouter>()
                .map_err(|err| ConfigError::Invalid(format!("invalid `[router]` table: {err}")))?,
            None => RawRouter::default(),
        };

        if !router.max_cost.is_finite() || router.max_cost < 0.0 {
            return Err(ConfigError::Invalid(format!(
                "router.max_cost must be a finite, non-negative number (got {})",
                router.max_cost
            )));
        }

        let quality = match document.get("quality") {
            Some(value) => value
                .clone()
                .try_into::<HashMap<String, f64>>()
                .map_err(|err| ConfigError::Invalid(format!("invalid `[quality]` table: {err}")))?,
            None => HashMap::new(),
        };

        let providers = parse_providers(document.get("providers"))?;

        Ok(Self {
            server: ServerConfig {
                port: server.port,
                bind: server.bind,
            },
            router: RouterConfig {
                hedge_after_ms: router.hedge_after_ms,
                max_attempts: router.max_attempts,
                sticky_ttl_minutes: router.sticky_ttl_minutes,
                max_cost: router.max_cost,
            },
            providers,
            quality,
        })
    }

    pub fn apply_env(&mut self) -> Result<(), ConfigError> {
        if let Some(value) = env_optional("FREELANE_PORT")? {
            self.server.port = value.parse::<u16>().map_err(|err| {
                ConfigError::Invalid(format!("FREELANE_PORT must be a port number: {err}"))
            })?;
        }
        if let Some(value) = env_optional("FREELANE_BIND")? {
            self.server.bind = value;
        }
        if let Some(value) = env_optional("FREELANE_MAX_COST")? {
            let parsed = value.parse::<f64>().map_err(|err| {
                ConfigError::Invalid(format!("FREELANE_MAX_COST must be a number: {err}"))
            })?;
            if !parsed.is_finite() || parsed < 0.0 {
                return Err(ConfigError::Invalid(
                    "FREELANE_MAX_COST must be finite and non-negative".to_owned(),
                ));
            }
            self.router.max_cost = parsed;
        }
        Ok(())
    }
}

fn env_optional(name: &str) -> Result<Option<String>, ConfigError> {
    match env::var(name) {
        Ok(value) if !value.trim().is_empty() => Ok(Some(value)),
        Ok(_) => Ok(None),
        Err(env::VarError::NotPresent) => Ok(None),
        Err(env::VarError::NotUnicode(_)) => Err(ConfigError::Invalid(format!(
            "environment variable `{name}` is not valid Unicode"
        ))),
    }
}

/// Resolve the config path: explicit flag, `FREELANE_CONFIG`, project file,
/// then the user config directory.
pub fn resolve_config_path(explicit: Option<PathBuf>) -> Result<PathBuf, ConfigError> {
    if let Some(path) = explicit {
        return Ok(path);
    }
    if let Ok(value) = env::var("FREELANE_CONFIG") {
        if !value.trim().is_empty() {
            return Ok(PathBuf::from(value));
        }
    }

    let mut searched = Vec::new();
    if let Ok(cwd) = env::current_dir() {
        let project = cwd.join("freelane.toml");
        if project.is_file() {
            return Ok(project);
        }
        searched.push(project.display().to_string());
    }

    if let Some(config_home) = user_config_dir() {
        let user = config_home.join("freelane").join("freelane.toml");
        if user.is_file() {
            return Ok(user);
        }
        searched.push(user.display().to_string());
    }

    Err(ConfigError::NotFound {
        searched: searched.join(", "),
    })
}

fn user_config_dir() -> Option<PathBuf> {
    if let Some(xdg) = env::var_os("XDG_CONFIG_HOME") {
        return Some(PathBuf::from(xdg));
    }
    env::var_os("HOME").map(|home| PathBuf::from(home).join(".config"))
}

fn parse_providers(value: Option<&toml::Value>) -> Result<Vec<ProviderSpec>, ConfigError> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };

    match value {
        toml::Value::Table(table) => {
            let mut providers = Vec::with_capacity(table.len());
            for (id, block) in table {
                let raw = raw_provider(id, block)?;
                if let Some(spec) = build_provider(raw, Some(id))? {
                    providers.push(spec);
                }
            }
            Ok(providers)
        }
        toml::Value::Array(items) => {
            let mut providers = Vec::with_capacity(items.len());
            for (index, block) in items.iter().enumerate() {
                let raw = block.clone().try_into::<RawProvider>().map_err(|err| {
                    ConfigError::Invalid(format!("invalid provider at index {index}: {err}"))
                })?;
                if let Some(spec) = build_provider(raw, None)? {
                    providers.push(spec);
                }
            }
            Ok(providers)
        }
        _ => Err(ConfigError::Invalid(
            "`providers` must be a table (`[providers.<id>]`) or an array (`[[providers]]`)"
                .to_owned(),
        )),
    }
}

fn raw_provider(id: &str, value: &toml::Value) -> Result<RawProvider, ConfigError> {
    value
        .clone()
        .try_into::<RawProvider>()
        .map_err(|err| ConfigError::Invalid(format!("invalid provider `{id}`: {err}")))
}

fn build_provider(
    raw: RawProvider,
    table_id: Option<&str>,
) -> Result<Option<ProviderSpec>, ConfigError> {
    if raw.enabled == Some(false) {
        return Ok(None);
    }

    let preset = match raw.preset.as_deref() {
        Some(name) => Some(
            presets::get(name).ok_or_else(|| ConfigError::UnknownPreset {
                name: name.to_owned(),
                available: presets::names().collect::<Vec<_>>().join(", "),
            })?,
        ),
        None => None,
    };

    if let (Some(table), Some(explicit)) = (table_id, raw.id.as_deref()) {
        if table != explicit {
            return Err(ConfigError::Invalid(format!(
                "provider table `{table}` declares a different id `{explicit}`"
            )));
        }
    }

    let id = raw
        .id
        .clone()
        .or_else(|| table_id.map(str::to_owned))
        .or_else(|| preset.map(|preset| preset.name.to_owned()))
        .ok_or_else(|| {
            ConfigError::Invalid(
                "provider needs an id (use `[providers.<id>]` or `id = \"...\"`)".to_owned(),
            )
        })?;

    let base_url = raw
        .base_url
        .clone()
        .or_else(|| preset.map(|preset| preset.base_url.to_owned()))
        .ok_or_else(|| {
            ConfigError::Invalid(format!(
                "provider `{id}` needs `base_url` or a known `preset`"
            ))
        })?;
    validate_base_url(&id, &base_url)?;
    let base_url = base_url.trim_end_matches('/').to_owned();

    let auth = match (raw.auth, raw.key) {
        (Some(_), Some(_)) => {
            return Err(ConfigError::Invalid(format!(
                "provider `{id}` sets both `key` and `auth`; choose one"
            )));
        }
        (Some(auth_config), None) => auth_config.into_strategy(&id)?,
        (None, Some(key)) => {
            AuthStrategy::Bearer(
                SecretRef::parse(&key).map_err(|source| ConfigError::Secret {
                    provider: id.clone(),
                    field: "key".to_owned(),
                    source,
                })?,
            )
        }
        (None, None) => match preset.map(|preset| preset.auth) {
            Some(PresetAuth::None) | None => AuthStrategy::None,
            Some(PresetAuth::Env(variable)) => {
                let reference = SecretRef::parse(&format!("env:{variable}")).map_err(|source| {
                    ConfigError::Secret {
                        provider: id.clone(),
                        field: "preset auth".to_owned(),
                        source,
                    }
                })?;
                AuthStrategy::Bearer(reference)
            }
            Some(PresetAuth::GitHubCopilot) => {
                let token = SecretRef::parse("gh:cli").map_err(|source| ConfigError::Secret {
                    provider: id.clone(),
                    field: "preset auth".to_owned(),
                    source,
                })?;
                AuthStrategy::GitHubCopilot { token }
            }
        },
    };

    let free = match raw.free {
        Some(free) => free.into_rule(),
        None => preset
            .map(|preset| match preset.free {
                PresetFree::PricingZero => FreeRule::PricingZero,
                PresetFree::All => FreeRule::All,
                PresetFree::Allow(models) => {
                    FreeRule::Allow(models.iter().map(|model| (*model).to_owned()).collect())
                }
                PresetFree::None => FreeRule::None,
            })
            .unwrap_or(FreeRule::None),
    };

    let mut limits = preset
        .map(|preset| Limits {
            rpm: preset.limits.rpm,
            rpd: preset.limits.rpd,
            monthly: preset.limits.monthly,
            reset: None,
            headers: HeaderLimits::default(),
        })
        .unwrap_or_default();

    if let Some(raw_limits) = raw.limits {
        if raw_limits.rpm.is_some() {
            limits.rpm = raw_limits.rpm;
        }
        if raw_limits.rpd.is_some() {
            limits.rpd = raw_limits.rpd;
        }
        if raw_limits.monthly.is_some() {
            limits.monthly = raw_limits.monthly;
        }
        if raw_limits.reset.is_some() {
            limits.reset = raw_limits.reset;
        }
        if let Some(headers) = raw_limits.headers {
            if headers.remaining.is_some() {
                limits.headers.remaining = headers.remaining;
            }
            if headers.reset.is_some() {
                limits.headers.reset = headers.reset;
            }
        }
    }

    let mut headers = HeaderMap::new();
    if let Some(raw_headers) = raw.headers {
        for (name, value) in raw_headers {
            let header_name = HeaderName::from_bytes(name.as_bytes()).map_err(|err| {
                ConfigError::Invalid(format!(
                    "provider `{id}` has an invalid header name `{name}`: {err}"
                ))
            })?;
            let header_value = HeaderValue::from_str(&value).map_err(|err| {
                ConfigError::Invalid(format!(
                    "provider `{id}` has an invalid value for header `{name}`: {err}"
                ))
            })?;
            headers.insert(header_name, header_value);
        }
    }

    Ok(Some(ProviderSpec {
        id,
        base_url,
        auth,
        free,
        limits,
        headers,
    }))
}

fn validate_base_url(id: &str, value: &str) -> Result<(), ConfigError> {
    let url = url::Url::parse(value).map_err(|err| {
        ConfigError::Invalid(format!("provider `{id}` has an invalid base_url: {err}"))
    })?;
    match url.scheme() {
        "http" | "https" | "stdio" => Ok(()),
        scheme => Err(ConfigError::Invalid(format!(
            "provider `{id}` uses unsupported scheme `{scheme}`; expected http, https or stdio"
        ))),
    }
}

#[derive(Debug, Deserialize)]
#[serde(default)]
struct RawServer {
    port: u16,
    bind: String,
}

impl Default for RawServer {
    fn default() -> Self {
        Self {
            port: DEFAULT_PORT,
            bind: DEFAULT_BIND.to_owned(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(default)]
struct RawRouter {
    hedge_after_ms: u64,
    max_attempts: u32,
    sticky_ttl_minutes: u64,
    max_cost: f64,
}

impl Default for RawRouter {
    fn default() -> Self {
        Self {
            hedge_after_ms: DEFAULT_HEDGE_AFTER_MS,
            max_attempts: DEFAULT_MAX_ATTEMPTS,
            sticky_ttl_minutes: DEFAULT_STICKY_TTL_MINUTES,
            max_cost: 0.0,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
struct RawProvider {
    id: Option<String>,
    preset: Option<String>,
    base_url: Option<String>,
    key: Option<String>,
    auth: Option<RawAuth>,
    free: Option<RawFree>,
    limits: Option<RawLimits>,
    headers: Option<BTreeMap<String, String>>,
    enabled: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum RawAuth {
    None,
    Bearer { key: String },
    Header { headers: BTreeMap<String, String> },
    GithubCopilot { token: String },
}

impl RawAuth {
    fn into_strategy(self, provider: &str) -> Result<AuthStrategy, ConfigError> {
        match self {
            Self::None => Ok(AuthStrategy::None),
            Self::Bearer { key } => {
                let reference = SecretRef::parse(&key).map_err(|source| ConfigError::Secret {
                    provider: provider.to_owned(),
                    field: "auth.key".to_owned(),
                    source,
                })?;
                Ok(AuthStrategy::Bearer(reference))
            }
            Self::Header { headers } => {
                if headers.is_empty() {
                    return Err(ConfigError::Invalid(format!(
                        "provider `{provider}` uses auth.type=header but sets no headers"
                    )));
                }
                let mut map = HeaderMap::new();
                for (name, value) in headers {
                    let header_name = HeaderName::from_bytes(name.as_bytes()).map_err(|err| {
                        ConfigError::Invalid(format!(
                            "provider `{provider}` has an invalid header name `{name}`: {err}"
                        ))
                    })?;
                    let reference =
                        SecretRef::parse(&value).map_err(|source| ConfigError::Secret {
                            provider: provider.to_owned(),
                            field: format!("auth.headers.{name}"),
                            source,
                        })?;
                    let header_value =
                        HeaderValue::from_str(reference.expose()).map_err(|err| {
                            ConfigError::Invalid(format!(
                                "provider `{provider}` has an invalid value for header `{name}`: {err}"
                            ))
                        })?;
                    map.insert(header_name, header_value);
                }
                Ok(AuthStrategy::Header(map))
            }
            Self::GithubCopilot { token } => {
                let reference = SecretRef::parse(&token).map_err(|source| ConfigError::Secret {
                    provider: provider.to_owned(),
                    field: "auth.token".to_owned(),
                    source,
                })?;
                Ok(AuthStrategy::GitHubCopilot { token: reference })
            }
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum RawFree {
    PricingZero,
    IdSuffix { value: String },
    Allow { models: Vec<String> },
    All,
    None,
}

impl RawFree {
    fn into_rule(self) -> FreeRule {
        match self {
            Self::PricingZero => FreeRule::PricingZero,
            Self::IdSuffix { value } => FreeRule::IdSuffix(value),
            Self::Allow { models } => FreeRule::Allow(models),
            Self::All => FreeRule::All,
            Self::None => FreeRule::None,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawLimits {
    rpm: Option<u32>,
    rpd: Option<u32>,
    monthly: Option<u32>,
    reset: Option<String>,
    headers: Option<RawHeaderLimits>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawHeaderLimits {
    remaining: Option<String>,
    reset: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("failed to read config `{path}`: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("invalid TOML: {0}")]
    Toml(#[from] toml::de::Error),

    #[error("invalid config: {0}")]
    Invalid(String),

    #[error("unknown preset `{name}`; available presets: {available}")]
    UnknownPreset { name: String, available: String },

    #[error("provider `{provider}` (`{field}`): {source}")]
    Secret {
        provider: String,
        field: String,
        #[source]
        source: SecretError,
    },

    #[error(
        "no freelane config found (looked at {searched}); create one from examples/freelane.example.toml"
    )]
    NotFound { searched: String },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_and_array_provider_forms_parse() {
        let table = Config::parse(
            r#"
            [providers.local]
            base_url = "http://127.0.0.1:9999/v1"
            auth = { type = "none" }
            free = { kind = "all" }
            "#,
        )
        .expect("table form");
        assert_eq!(table.providers.len(), 1);
        assert_eq!(table.providers[0].id, "local");
        assert_eq!(table.providers[0].free, FreeRule::All);

        let array = Config::parse(
            r#"
            [[providers]]
            id = "one"
            base_url = "http://127.0.0.1:9999/v1"
            auth = { type = "none" }
            free = { kind = "id_suffix", value = ":free" }
            "#,
        )
        .expect("array form");
        assert_eq!(array.providers.len(), 1);
        assert_eq!(
            array.providers[0].free,
            FreeRule::IdSuffix(":free".to_owned())
        );
    }

    #[test]
    fn preset_fills_base_url_auth_free_and_limits() {
        let config = Config::parse(
            r#"
            [providers.local]
            preset = "ollama"
            "#,
        )
        .expect("preset");
        let provider = &config.providers[0];
        assert_eq!(provider.base_url, "http://127.0.0.1:11434/v1");
        assert!(matches!(provider.auth, AuthStrategy::None));
        assert_eq!(provider.free, FreeRule::All);
        assert!(provider.limits.rpm.is_none());
    }

    #[test]
    fn user_fields_override_a_preset() {
        let config = Config::parse(
            r#"
            [providers.mine]
            preset = "groq"
            base_url = "http://127.0.0.1:9999/v1"
            auth = { type = "none" }
            free = { kind = "allow", models = ["a"] }
            limits = { rpm = 1, rpd = 2 }
            "#,
        )
        .expect("merged preset");
        let provider = &config.providers[0];
        assert_eq!(provider.id, "mine");
        assert_eq!(provider.base_url, "http://127.0.0.1:9999/v1");
        assert!(matches!(provider.auth, AuthStrategy::None));
        assert_eq!(provider.free, FreeRule::Allow(vec!["a".to_owned()]));
        assert_eq!(provider.limits.rpm, Some(1));
        assert_eq!(provider.limits.rpd, Some(2));
    }

    #[test]
    fn preset_credential_is_resolved_at_load() {
        let error = Config::parse(
            r#"
            [providers.groq]
            preset = "groq"
            "#,
        )
        .expect_err("test environments do not have GROQ_API_KEY");
        match error {
            ConfigError::Secret { source, .. } => {
                assert!(matches!(source, SecretError::MissingEnv { .. }));
            }
            other => panic!("expected a missing env error, got {other:?}"),
        }
    }

    #[test]
    fn literal_key_is_rejected_with_the_documented_fix() {
        let error = Config::parse(
            r#"
            [providers.openrouter]
            base_url = "https://openrouter.ai/api/v1"
            auth = { type = "bearer", key = "sk-or-v1-literal-secret" }
            free = { kind = "pricing_zero" }
            "#,
        )
        .expect_err("literal keys must be rejected");

        let message = error.to_string();
        assert!(message.contains("literal secret"), "{message}");
        assert!(message.contains("freelane providers add"), "{message}");
        assert!(!message.contains("sk-or-v1-literal-secret"), "{message}");
    }

    #[test]
    fn defaults_match_the_documented_values() {
        let config = Config::parse("").expect("empty config");
        assert_eq!(config.server.port, 8787);
        assert_eq!(config.server.bind, "127.0.0.1");
        assert_eq!(config.router.hedge_after_ms, 900);
        assert_eq!(config.router.max_attempts, 3);
        assert_eq!(config.router.sticky_ttl_minutes, 30);
        assert_eq!(config.router.max_cost, 0.0);
        assert!(config.providers.is_empty());
    }

    #[test]
    fn quality_table_is_loaded_but_unused() {
        let config = Config::parse(
            r#"
            [quality]
            "glm" = 0.88
            "qwen" = 0.80
            "#,
        )
        .expect("quality");
        assert_eq!(config.quality.get("glm"), Some(&0.88));
        assert_eq!(config.quality.len(), 2);
    }

    #[test]
    fn unknown_preset_lists_the_alternatives() {
        let error = Config::parse(
            r#"
            [providers.x]
            preset = "does-not-exist"
            "#,
        )
        .expect_err("unknown preset");
        let message = error.to_string();
        assert!(message.contains("openrouter"), "{message}");
    }
}
