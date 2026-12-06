//! Configuration parsing and validation for arbstr.

use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::path::Path;

/// Root configuration structure.
#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    pub server: ServerConfig,
    pub database: Option<DatabaseConfig>,
    pub vault: Option<VaultConfig>,
    /// Optional tokenstats market feed (live quotes → dynamic providers).
    #[serde(default)]
    pub tokenstats: Option<TokenstatsConfig>,
    #[serde(default)]
    pub providers: Vec<ProviderConfig>,
    #[serde(default)]
    pub policies: PoliciesConfig,
    #[serde(default)]
    pub logging: LoggingConfig,
    #[serde(default)]
    pub routing: RoutingConfig,
}

/// HTTP server configuration.
#[derive(Debug, Clone, Deserialize)]
pub struct ServerConfig {
    /// Address to listen on (e.g., "127.0.0.1:8080"). A non-loopback
    /// address requires `auth_token` or `[vault]` — without either, anyone
    /// who can reach the port could route through your provider API keys,
    /// so startup fails (see `Config::validate`).
    #[serde(default = "default_listen")]
    pub listen: String,
    /// Global rate limit in requests per second (0 or absent = unlimited)
    #[serde(default)]
    pub rate_limit_rps: Option<u64>,
    /// Per-client rate limit in requests per second (0 or absent = off). A
    /// client is its bearer token, else its IP; each may burst up to this many
    /// requests. Applies on top of `rate_limit_rps`.
    #[serde(default)]
    pub client_rate_limit_rps: Option<u64>,
    /// Optional bearer token for proxy endpoint authentication.
    /// Supports `${VAR}` expansion like every other secret; a value that
    /// is (or expands to) empty is a config error — an unset auth_token
    /// means unauthenticated endpoints in free mode, so an empty one must
    /// fail closed at startup.
    pub auth_token: Option<ApiKey>,
    /// Bearer token for the analytics endpoints (/v1/stats, /v1/requests).
    /// Supports `${VAR}`; an empty value counts as unset. In free proxy mode
    /// `auth_token` is used when this is unset; in vault mode the endpoints
    /// refuse every request until it is set.
    #[serde(default)]
    pub operator_token: Option<ApiKey>,
}

fn default_listen() -> String {
    "127.0.0.1:8080".to_string()
}

/// Database configuration.
#[derive(Debug, Clone, Deserialize)]
pub struct DatabaseConfig {
    /// Path to SQLite database file
    #[serde(default = "default_db_path")]
    pub path: String,
}

fn default_db_path() -> String {
    "./arbstr.db".to_string()
}

impl Default for DatabaseConfig {
    fn default() -> Self {
        Self {
            path: default_db_path(),
        }
    }
}

/// API key wrapper that redacts in Debug/Display/Serialize and zeroizes on drop.
///
/// The inner `SecretString` ensures the key value is:
/// - Zeroized in memory when dropped
/// - Never exposed via Debug or Display
/// - Only accessible via `.expose_secret()` (grep-auditable)
#[derive(Clone)]
pub struct ApiKey(SecretString);

impl ApiKey {
    /// Access the raw key value. Every call site is auditable via `grep expose_secret`.
    pub fn expose_secret(&self) -> &str {
        self.0.expose_secret()
    }

    /// Return a masked representation showing a recognizable prefix.
    ///
    /// Format: first 6 characters + "...***" for keys >= 10 chars.
    /// For keys shorter than 10 characters, returns "[REDACTED]" to avoid
    /// revealing a significant portion.
    pub fn masked_prefix(&self) -> String {
        let secret = self.expose_secret();
        if secret.len() < 10 {
            return "[REDACTED]".to_string();
        }
        format!("{}...***", &secret[..6])
    }
}

impl std::fmt::Debug for ApiKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "[REDACTED]")
    }
}

impl std::fmt::Display for ApiKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "[REDACTED]")
    }
}

impl Serialize for ApiKey {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str("[REDACTED]")
    }
}

impl<'de> serde::Deserialize<'de> for ApiKey {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer).map(|s| ApiKey(SecretString::from(s)))
    }
}

impl From<String> for ApiKey {
    fn from(s: String) -> Self {
        ApiKey(SecretString::from(s))
    }
}

impl From<&str> for ApiKey {
    fn from(s: &str) -> Self {
        ApiKey(SecretString::from(s))
    }
}

/// How a provider's API key was resolved.
#[derive(Debug, Clone, PartialEq)]
pub enum KeySource {
    /// Key was a literal string in config (no ${} references)
    Literal,
    /// Key contained ${VAR} references expanded from environment
    EnvExpanded,
    /// Key was auto-discovered from convention env var (holds var name)
    Convention(String),
    /// No key available
    None,
}

impl std::fmt::Display for KeySource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            KeySource::Literal => write!(f, "config-literal"),
            KeySource::EnvExpanded => write!(f, "env-expanded"),
            KeySource::Convention(var) => write!(f, "convention ({})", var),
            KeySource::None => write!(f, "none"),
        }
    }
}

/// Provider tier for complexity-based routing.
///
/// Ordering: Local < Standard < Frontier. The router uses this ordering
/// to filter providers: a request at a given tier can route to that tier
/// or below (e.g., `provider.tier <= max_tier`).
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum Tier {
    Local,
    #[default]
    Standard,
    Frontier,
}

impl std::fmt::Display for Tier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Tier::Local => write!(f, "local"),
            Tier::Standard => write!(f, "standard"),
            Tier::Frontier => write!(f, "frontier"),
        }
    }
}

impl Tier {
    /// Return the next tier up, or None if already at Frontier.
    /// Escalation is one-way: Local -> Standard -> Frontier.
    pub fn escalate(&self) -> Option<Tier> {
        match self {
            Tier::Local => Some(Tier::Standard),
            Tier::Standard => Some(Tier::Frontier),
            Tier::Frontier => None,
        }
    }
}

/// Routing configuration for complexity-based tier selection.
#[derive(Debug, Clone, Deserialize)]
pub struct RoutingConfig {
    /// Requests scoring below this threshold route to local tier.
    /// Default: 0.4
    #[serde(default = "default_threshold_low")]
    pub complexity_threshold_low: f64,
    /// Requests scoring above this threshold may route to frontier tier.
    /// Default: 0.7
    #[serde(default = "default_threshold_high")]
    pub complexity_threshold_high: f64,
    /// Signal weights for the complexity scorer.
    #[serde(default)]
    pub complexity_weights: ComplexityWeightsConfig,
}

fn default_threshold_low() -> f64 {
    0.4
}
fn default_threshold_high() -> f64 {
    0.7
}

impl Default for RoutingConfig {
    fn default() -> Self {
        Self {
            complexity_threshold_low: default_threshold_low(),
            complexity_threshold_high: default_threshold_high(),
            complexity_weights: ComplexityWeightsConfig::default(),
        }
    }
}

/// Signal weights for the heuristic complexity scorer.
///
/// All weights default to 1.0 (equal weighting).
#[derive(Debug, Clone, Deserialize)]
pub struct ComplexityWeightsConfig {
    #[serde(default = "default_weight")]
    pub context_length: f64,
    #[serde(default = "default_weight")]
    pub code_blocks: f64,
    #[serde(default = "default_weight")]
    pub multi_file: f64,
    #[serde(default = "default_weight")]
    pub reasoning_keywords: f64,
    #[serde(default = "default_weight")]
    pub conversation_depth: f64,
    /// Additional keywords that boost the reasoning signal (user-extensible).
    #[serde(default)]
    pub extra_keywords: Vec<String>,
}

fn default_weight() -> f64 {
    1.0
}

impl Default for ComplexityWeightsConfig {
    fn default() -> Self {
        Self {
            context_length: default_weight(),
            code_blocks: default_weight(),
            multi_file: default_weight(),
            reasoning_keywords: default_weight(),
            conversation_depth: default_weight(),
            extra_keywords: Vec::new(),
        }
    }
}

/// Per-model rates in sats per 1M tokens (RIP-05 / tokenstats units).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelRates {
    /// Sats per 1M input tokens
    pub input_rate: f64,
    /// Sats per 1M output tokens
    pub output_rate: f64,
    /// Base fee per request in sats
    #[serde(default)]
    pub base_fee: f64,
}

impl ModelRates {
    pub fn new(input_rate: f64, output_rate: f64, base_fee: f64) -> Self {
        Self {
            input_rate,
            output_rate,
            base_fee,
        }
    }

    /// Blended rate for workload ratio r (output:input), default r=3.
    pub fn blended(&self, ratio: f64) -> f64 {
        let r = if ratio > 0.0 { ratio } else { 3.0 };
        (self.input_rate + r * self.output_rate) / (1.0 + r)
    }
}

/// tokenstats market feed configuration.
///
/// When present, arbstr polls tokenstats for live quotes and merges
/// routable providers (those with resolved API keys) into the router.
#[derive(Debug, Clone, Deserialize)]
pub struct TokenstatsConfig {
    /// Base URL for tokenstats (e.g. "https://tokenstats.ai" or "http://127.0.0.1:8080")
    pub url: String,
    /// Poll interval in seconds (default 60)
    #[serde(default = "default_tokenstats_poll")]
    pub poll_interval_secs: u64,
    /// Minimum node reliability [0.0, 1.0] to accept Routstr quotes (default 0.5)
    #[serde(default = "default_min_reliability")]
    pub min_reliability: f64,
    /// Drop quotes older than this many seconds (default 600)
    #[serde(default = "default_stale_after")]
    pub stale_after_secs: u64,
    /// Workload ratio for blended sort (default 3.0 → 1:3 in:out)
    #[serde(default = "default_blend_ratio")]
    pub blend_ratio: f64,
    /// Optional source filter (e.g. "routstr"). Empty/absent = all sources.
    pub source: Option<String>,
    /// API keys keyed by source name ("openrouter") or provider_id.
    /// Values may use ${ENV} expansion.
    #[serde(default)]
    pub keys: std::collections::HashMap<String, String>,
    /// Hosts that market endpoints from the feed may use (exact host or a
    /// subdomain of it, e.g. "openrouter.ai"). A new market endpoint receives
    /// one of `keys` only if it is https and its host is listed here. Empty
    /// (the default) = no new market endpoints; static providers are unaffected.
    #[serde(default)]
    pub allowed_hosts: Vec<String>,
    /// Quotes priced above this (sats per 1M tokens, input or output) are
    /// dropped, which also bounds how far the feed can raise reserves
    /// (default 1,000,000)
    #[serde(default = "default_max_price")]
    pub max_price_sats_per_1m: f64,
    /// Only route to Routstr nodes whose self-reported npub (tokenstats
    /// `/v1/info` probe) matches the Nostr key that announced them, i.e.
    /// tokenstats `identity_verified = true`. Default false.
    #[serde(default)]
    pub require_verified_identity: bool,
    /// Only route to endpoints tokenstats marks `healthy` (last catalog fetch
    /// OK, ≥ 90% 24h reliability, `/v1/info` probe not failing, quote fresh).
    /// Stricter than the default `min_reliability`. Quotes from a tokenstats
    /// that doesn't report `healthy` are unaffected. Default false.
    #[serde(default)]
    pub require_healthy: bool,
}

fn default_tokenstats_poll() -> u64 {
    60
}
fn default_min_reliability() -> f64 {
    0.5
}
fn default_stale_after() -> u64 {
    600
}
fn default_blend_ratio() -> f64 {
    3.0
}
fn default_max_price() -> f64 {
    1_000_000.0
}

/// Provider configuration.
#[derive(Debug, Clone, Deserialize)]
pub struct ProviderConfig {
    /// Unique name for this provider
    pub name: String,
    /// Base URL for the provider's API (e.g., "https://api.routstr.com/v1")
    pub url: String,
    /// Optional API key or Cashu token
    pub api_key: Option<ApiKey>,
    /// Models supported by this provider
    #[serde(default)]
    pub models: Vec<String>,
    /// Default input rate in sats per **1M** tokens (used when model not in model_rates)
    #[serde(default)]
    pub input_rate: f64,
    /// Default output rate in sats per **1M** tokens
    #[serde(default)]
    pub output_rate: f64,
    /// Default base fee per request in sats
    #[serde(default)]
    pub base_fee: f64,
    /// Per-model rate overrides (sats per 1M). Populated by tokenstats feed.
    #[serde(default, skip_serializing)]
    pub model_rates: std::collections::HashMap<String, ModelRates>,
    /// Provider tier for complexity-based routing (local/standard/frontier).
    /// Default: standard (backward compatible).
    #[serde(default)]
    pub tier: Tier,
    /// When true, poll /v1/models on startup to discover available models.
    /// Discovered models replace the static `models` list.
    /// If discovery fails, falls back to the static list (or empty).
    #[serde(default)]
    pub auto_discover: bool,
    /// Market source when from tokenstats: "openrouter", "routstr", etc. None = static config.
    #[serde(default)]
    pub source: Option<String>,
    /// Stable provider id from tokenstats (or static name).
    #[serde(default)]
    pub provider_id: Option<String>,
}

impl ProviderConfig {
    /// Resolve rates for a specific model (model_rates override defaults).
    pub fn rates_for(&self, model: &str) -> ModelRates {
        self.model_rates
            .get(model)
            .cloned()
            .unwrap_or_else(|| ModelRates::new(self.input_rate, self.output_rate, self.base_fee))
    }
}

/// Policies configuration.
#[derive(Debug, Clone, Deserialize, Default)]
pub struct PoliciesConfig {
    /// Default routing strategy
    #[serde(default = "default_strategy")]
    pub default_strategy: String,
    /// Policy rules
    #[serde(default)]
    pub rules: Vec<PolicyRule>,
}

fn default_strategy() -> String {
    "cheapest".to_string()
}

/// A single policy rule.
#[derive(Debug, Clone, Deserialize)]
pub struct PolicyRule {
    /// Policy name (matched via X-Arbstr-Policy header)
    pub name: String,
    /// Allowed models for this policy
    #[serde(default)]
    pub allowed_models: Vec<String>,
    /// Routing strategy: "lowest_cost", "lowest_latency", "round_robin"
    #[serde(default = "default_strategy")]
    pub strategy: String,
    /// Maximum cost in sats per 1M output tokens
    pub max_sats_per_1m_output: Option<f64>,
    /// Keywords for heuristic matching
    #[serde(default)]
    pub keywords: Vec<String>,
}

/// Vault treasury service configuration.
///
/// When present, arbstr core integrates with an arbstr vault instance
/// for per-agent billing via reserve/settle/release on each request.
/// When absent, arbstr runs in free proxy mode (no billing).
#[derive(Debug, Clone, Deserialize)]
pub struct VaultConfig {
    /// Base URL for the vault internal API (e.g., "http://localhost:3000")
    pub url: String,
    /// Shared secret for internal API authentication (X-Internal-Token header)
    pub internal_token: ApiKey,
    /// Default max output tokens for reserve ceiling when client doesn't set max_tokens.
    /// This caps financial exposure per request. Default: 4096.
    #[serde(default = "default_reserve_tokens")]
    pub default_reserve_tokens: u32,
    /// Maximum pending settlements before rejecting new paid requests (503).
    /// Default: 100.
    #[serde(default = "default_pending_threshold")]
    pub pending_threshold: u32,
}

fn default_reserve_tokens() -> u32 {
    4096
}

fn default_pending_threshold() -> u32 {
    100
}

/// Logging configuration.
#[derive(Debug, Clone, Deserialize)]
pub struct LoggingConfig {
    /// Log level
    #[serde(default = "default_log_level")]
    pub level: String,
    /// Whether to log requests to database
    #[serde(default = "default_true")]
    pub log_requests: bool,
}

fn default_log_level() -> String {
    "info".to_string()
}

fn default_true() -> bool {
    true
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            level: default_log_level(),
            log_requests: true,
        }
    }
}

/// Check if a config file has permissions more permissive than 0600.
///
/// Returns `Some((path_display, mode))` if overly permissive, `None` if OK.
/// On non-Unix platforms, always returns `None`.
#[cfg(unix)]
pub fn check_file_permissions(path: &std::path::Path) -> Option<(String, u32)> {
    use std::os::unix::fs::PermissionsExt;
    let metadata = std::fs::metadata(path).ok()?;
    let mode = metadata.permissions().mode() & 0o777;
    if mode & 0o177 != 0 {
        Some((path.display().to_string(), mode))
    } else {
        None
    }
}

#[cfg(not(unix))]
pub fn check_file_permissions(_path: &std::path::Path) -> Option<(String, u32)> {
    None
}

impl Config {
    /// Load configuration from a TOML file.
    pub fn from_file(path: impl AsRef<Path>) -> Result<Self, ConfigError> {
        let content = std::fs::read_to_string(path.as_ref()).map_err(|e| ConfigError::Io {
            path: path.as_ref().display().to_string(),
            source: e,
        })?;

        Self::parse_str(&content)
    }

    /// Parse configuration from a TOML string.
    pub fn parse_str(content: &str) -> Result<Self, ConfigError> {
        let config: Config = toml::from_str(content).map_err(ConfigError::Parse)?;
        config.validate()?;
        Ok(config)
    }

    /// Validate the config in depth: rates, tier thresholds, feed numbers,
    /// provider-name uniqueness, and that a non-loopback listen is
    /// authenticated. Called by the file-loading paths and again by
    /// [`run_server`](crate::proxy::run_server) — callers such as the
    /// `--listen` flag mutate `server.listen` after loading, and configs
    /// built through `from_raw_with_lookup` are never validated otherwise.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.providers.is_empty() {
            tracing::warn!("No providers configured - proxy will reject all requests");
        }

        // Provider names key routing, circuit breakers and stats: a
        // duplicate silently merges two providers' traffic under one name.
        let mut seen = std::collections::HashSet::with_capacity(self.providers.len());
        for provider in &self.providers {
            if !seen.insert(provider.name.as_str()) {
                return Err(ConfigError::Validation(format!(
                    "Duplicate provider name '{}': routing, circuit breakers and stats are \
                     keyed by name",
                    provider.name
                )));
            }
            if provider.url.is_empty() {
                return Err(ConfigError::Validation(format!(
                    "Provider '{}' has empty URL",
                    provider.name
                )));
            }
            // Rates must be finite and non-negative: a NaN rate makes every
            // cost computation NaN, which casts to 0 msats (free traffic),
            // and a negative base fee can drive actual cost below zero.
            check_rates(
                "provider",
                &provider.name,
                provider.input_rate,
                provider.output_rate,
                provider.base_fee,
            )?;
            for (model, rates) in &provider.model_rates {
                check_rates(
                    "model",
                    &format!("{}:{}", provider.name, model),
                    rates.input_rate,
                    rates.output_rate,
                    rates.base_fee,
                )?;
            }
        }

        // Complexity thresholds carve the tier bands; low >= high leaves no
        // middle band and inverts the escalation logic.
        let routing = &self.routing;
        if !routing.complexity_threshold_low.is_finite()
            || !routing.complexity_threshold_high.is_finite()
            || routing.complexity_threshold_low >= routing.complexity_threshold_high
        {
            return Err(ConfigError::Validation(format!(
                "routing.complexity_threshold_low ({}) must be finite and strictly less than \
                 routing.complexity_threshold_high ({})",
                routing.complexity_threshold_low, routing.complexity_threshold_high
            )));
        }

        if let Some(ts) = &self.tokenstats {
            if !ts.min_reliability.is_finite() || !(0.0..=1.0).contains(&ts.min_reliability) {
                return Err(ConfigError::Validation(format!(
                    "tokenstats.min_reliability ({}) must be within [0, 1]",
                    ts.min_reliability
                )));
            }
            if !ts.blend_ratio.is_finite() || ts.blend_ratio < 0.0 {
                return Err(ConfigError::Validation(format!(
                    "tokenstats.blend_ratio ({}) must be finite and >= 0",
                    ts.blend_ratio
                )));
            }
            if !ts.max_price_sats_per_1m.is_finite() || ts.max_price_sats_per_1m <= 0.0 {
                return Err(ConfigError::Validation(format!(
                    "tokenstats.max_price_sats_per_1m ({}) must be finite and > 0 — at 0 or \
                     below, every market quote is dropped",
                    ts.max_price_sats_per_1m
                )));
            }
            if ts.stale_after_secs == 0 {
                return Err(ConfigError::Validation(
                    "tokenstats.stale_after_secs must be > 0 — at 0, every quote is stale and \
                     the feed never routes"
                        .to_string(),
                ));
            }
        }

        // An unauthenticated proxy on a non-loopback interface lets anyone
        // who can reach the port route through YOUR provider API keys.
        // Without [vault] and without auth_token there is nothing checking
        // callers, so refuse to start; bind loopback or set a token. (The
        // always-open /providers route is a separate, known exposure — a
        // token does not close it — but the key-routing leak alone is
        // reason enough to fail closed here.)
        if self.vault.is_none()
            && self.server.auth_token.is_none()
            && !is_loopback_listen(&self.server.listen)
        {
            return Err(ConfigError::Validation(format!(
                "server.listen '{}' is not a loopback address but neither auth_token nor \
                 [vault] is set: anyone who can reach this port could route through your \
                 provider API keys. Set auth_token (or configure [vault]), or bind a \
                 loopback address such as 127.0.0.1",
                self.server.listen
            )));
        }

        Ok(())
    }

    /// Get database config with defaults.
    pub fn database(&self) -> DatabaseConfig {
        self.database.clone().unwrap_or_default()
    }
}

/// Check one set of rates: all must be finite and non-negative.
///
/// `kind`/`name` only shape the error message ("provider 'x'" / "model 'x:m'"").
fn check_rates(
    kind: &str,
    name: &str,
    input_rate: f64,
    output_rate: f64,
    base_fee: f64,
) -> Result<(), ConfigError> {
    for (label, value) in [
        ("input_rate", input_rate),
        ("output_rate", output_rate),
        ("base_fee", base_fee),
    ] {
        if !value.is_finite() || value < 0.0 {
            return Err(ConfigError::Validation(format!(
                "{kind} '{name}' has {label} = {value}: rates and fees must be finite and >= 0 \
                 (a NaN rate settles every request at 0 msats)"
            )));
        }
    }
    Ok(())
}

/// Whether a `host:port` listen address binds a loopback interface only.
///
/// The host is parsed as an IP address when it is one: `is_loopback()`
/// covers all of 127.0.0.0/8 and `::1`, while unspecified/wildcard and
/// v4-mapped addresses are not loopback and fail closed. Of hostnames,
/// only `localhost` is trusted — a name like `127.example` can resolve
/// off-box, so prefix matching would be unsafe. IPv6 hosts are expected
/// bracketed, as tokio requires for `host:port` strings.
fn is_loopback_listen(listen: &str) -> bool {
    let host = listen
        .rsplit_once(':')
        .map(|(h, _)| h)
        .unwrap_or(listen)
        .trim_matches(['[', ']']);
    match host.parse::<std::net::IpAddr>() {
        Ok(ip) => ip.is_loopback(),
        Err(_) => host.eq_ignore_ascii_case("localhost"),
    }
}

/// Configuration errors.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("Failed to read config file '{path}': {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },

    #[error("Failed to parse config: {0}")]
    Parse(#[from] toml::de::Error),

    #[error("Configuration validation error: {0}")]
    Validation(String),

    #[error("Environment variable '{var}' not set for provider '{provider}': {message}")]
    EnvVar {
        var: String,
        provider: String,
        message: String,
    },
}

/// Raw provider config deserialized directly from TOML.
/// api_key is `Option<String>` so it may contain `${VAR}` references not yet expanded.
#[derive(Deserialize)]
pub struct RawProviderConfig {
    name: String,
    url: String,
    api_key: Option<String>,
    #[serde(default)]
    models: Vec<String>,
    #[serde(default)]
    input_rate: f64,
    #[serde(default)]
    output_rate: f64,
    #[serde(default)]
    base_fee: f64,
    #[serde(default)]
    tier: Tier,
    #[serde(default)]
    auto_discover: bool,
}

/// Raw configuration deserialized directly from TOML.
/// Provider api_key values may contain `${VAR}` references not yet expanded.
#[derive(Deserialize)]
pub struct RawConfig {
    server: ServerConfig,
    database: Option<DatabaseConfig>,
    vault: Option<VaultConfig>,
    #[serde(default)]
    tokenstats: Option<TokenstatsConfig>,
    #[serde(default)]
    providers: Vec<RawProviderConfig>,
    #[serde(default)]
    policies: PoliciesConfig,
    #[serde(default)]
    logging: LoggingConfig,
    #[serde(default)]
    routing: RoutingConfig,
}

/// Expand all `${VAR}` references in a string using a custom lookup function.
///
/// The closure-based design makes this testable without touching global env state.
/// Supports multiple `${VAR}` in one string (e.g., `${SCHEME}://${HOST}/v1`).
/// Fails on first missing variable, unclosed `${`, or empty variable name.
fn expand_env_vars_with<F>(
    input: &str,
    provider_name: &str,
    lookup: F,
) -> Result<String, ConfigError>
where
    F: Fn(&str) -> Option<String>,
{
    if !input.contains("${") {
        return Ok(input.to_string());
    }

    let mut result = String::with_capacity(input.len());
    let mut rest = input;

    while let Some(start) = rest.find("${") {
        result.push_str(&rest[..start]);
        let after = &rest[start + 2..];

        let end = after.find('}').ok_or_else(|| ConfigError::EnvVar {
            var: "<unclosed>".to_string(),
            provider: provider_name.to_string(),
            message: format!("Unclosed '${{' in config value: {}", input),
        })?;

        let var_name = &after[..end];
        if var_name.is_empty() {
            return Err(ConfigError::EnvVar {
                var: "".to_string(),
                provider: provider_name.to_string(),
                message: "Empty variable name in '${}' reference".to_string(),
            });
        }

        let value = lookup(var_name).ok_or_else(|| ConfigError::EnvVar {
            var: var_name.to_string(),
            provider: provider_name.to_string(),
            message: format!(
                "Environment variable '{}' is not set (referenced in provider '{}')",
                var_name, provider_name
            ),
        })?;

        result.push_str(&value);
        rest = &after[end + 1..];
    }

    result.push_str(rest);
    Ok(result)
}

/// Derive the convention-based env var name for a provider.
///
/// Transforms provider name to `ARBSTR_<UPPER_SNAKE_NAME>_API_KEY`:
/// - "alpha" -> "ARBSTR_ALPHA_API_KEY"
/// - "provider-beta" -> "ARBSTR_PROVIDER_BETA_API_KEY"
/// - "my_service" -> "ARBSTR_MY_SERVICE_API_KEY"
pub fn convention_env_var_name(provider_name: &str) -> String {
    let upper_snake = provider_name.to_uppercase().replace(['-', ' '], "_");
    format!("ARBSTR_{}_API_KEY", upper_snake)
}

impl Config {
    /// Convert raw (deserialized) config to final config with env var expansion.
    ///
    /// Uses real environment variables via `std::env::var`.
    pub fn from_raw(raw: RawConfig) -> Result<(Self, Vec<(String, KeySource)>), ConfigError> {
        Self::from_raw_with_lookup(raw, |name| std::env::var(name).ok())
    }

    /// Convert raw config with a custom env var lookup function.
    ///
    /// For each provider:
    /// - If `api_key` contains `${VAR}`: expand using `env_lookup`, source = `EnvExpanded`
    /// - If `api_key` is a literal string: wrap directly, source = `Literal`
    /// - If `api_key` is absent: try convention lookup via `env_lookup`,
    ///   source = `Convention(var_name)` or `KeySource::None`
    pub fn from_raw_with_lookup<F>(
        raw: RawConfig,
        env_lookup: F,
    ) -> Result<(Self, Vec<(String, KeySource)>), ConfigError>
    where
        F: Fn(&str) -> Option<String>,
    {
        let mut providers = Vec::with_capacity(raw.providers.len());
        let mut key_sources = Vec::with_capacity(raw.providers.len());

        for rp in raw.providers {
            let (api_key, source) = match rp.api_key {
                Some(ref raw_key) if raw_key.contains("${") => {
                    let expanded = expand_env_vars_with(raw_key, &rp.name, &env_lookup)?;
                    (Some(ApiKey::from(expanded)), KeySource::EnvExpanded)
                }
                Some(ref raw_key) => (Some(ApiKey::from(raw_key.as_str())), KeySource::Literal),
                None => {
                    let var_name = convention_env_var_name(&rp.name);
                    match env_lookup(&var_name) {
                        Some(value) => (Some(ApiKey::from(value)), KeySource::Convention(var_name)),
                        None => (None, KeySource::None),
                    }
                }
            };

            key_sources.push((rp.name.clone(), source));

            providers.push(ProviderConfig {
                name: rp.name,
                url: rp.url,
                api_key,
                models: rp.models,
                input_rate: rp.input_rate,
                output_rate: rp.output_rate,
                base_fee: rp.base_fee,
                model_rates: std::collections::HashMap::new(),
                tier: rp.tier,
                auto_discover: rp.auto_discover,
                source: None,
                provider_id: None,
            });
        }

        // Expand ${VAR} in tokenstats keys map
        let tokenstats = if let Some(mut ts) = raw.tokenstats {
            let mut expanded_keys = std::collections::HashMap::new();
            for (k, v) in ts.keys {
                let expanded = if v.contains("${") {
                    expand_env_vars_with(&v, "tokenstats.keys", &env_lookup)?
                } else {
                    v
                };
                // Skip empty values (unset optional keys)
                if !expanded.is_empty() {
                    expanded_keys.insert(k, expanded);
                }
            }
            ts.keys = expanded_keys;
            Some(ts)
        } else {
            None
        };

        // Expand ${VAR} in vault url and internal_token (arbstr-node's config.toml
        // uses internal_token = "${VAULT_INTERNAL_TOKEN}")
        let vault = match raw.vault {
            Some(mut v) => {
                v.url = expand_env_vars_with(&v.url, "vault", &env_lookup)?;
                let token = v.internal_token.expose_secret();
                if token.contains("${") {
                    v.internal_token =
                        ApiKey::from(expand_env_vars_with(token, "vault", &env_lookup)?);
                }
                Some(v)
            }
            None => None,
        };

        // Expand ${VAR} in operator_token; empty (e.g. an unset compose passthrough) = unset
        let mut server = raw.server;
        server.operator_token = match server.operator_token {
            Some(t) => {
                let t =
                    expand_env_vars_with(t.expose_secret(), "server.operator_token", &env_lookup)?;
                Some(t).filter(|t| !t.trim().is_empty()).map(ApiKey::from)
            }
            None => None,
        };

        // Expand ${VAR} in auth_token the same way. Unlike operator_token,
        // a value that expands to empty is an ERROR, not "unset": an unset
        // auth_token means unauthenticated proxy endpoints in free mode, so
        // an empty token (literal or expanded) must fail closed at startup
        // instead of silently opening the proxy. Without expansion here, a
        // literal "${ARBSTR_AUTH_TOKEN}" would become the actual credential
        // — guessable from the config or compose file it came from.
        server.auth_token = match server.auth_token {
            Some(t) => {
                let t = expand_env_vars_with(t.expose_secret(), "server.auth_token", &env_lookup)?;
                if t.trim().is_empty() {
                    // A validation error, not an env-var error: the value may
                    // be a literal "" with no variable involved, so naming an
                    // environment variable here would be wrong.
                    return Err(ConfigError::Validation(
                        "server.auth_token is empty — omit the field or set a non-empty token \
                         (a literal empty string and a ${VAR} that expands to empty are both \
                         rejected)"
                            .to_string(),
                    ));
                }
                Some(ApiKey::from(t))
            }
            None => None,
        };

        let config = Config {
            server,
            database: raw.database,
            vault,
            tokenstats,
            providers,
            policies: raw.policies,
            logging: raw.logging,
            routing: raw.routing,
        };

        Ok((config, key_sources))
    }

    /// Load configuration from a TOML file with environment variable expansion.
    ///
    /// This is the env-var-aware entry point. It:
    /// 1. Reads the file
    /// 2. Parses as `RawConfig` (api_key as plain String)
    /// 3. Expands `${VAR}` references and applies convention lookup
    /// 4. Validates the resulting config
    ///
    /// Returns the config and per-provider key source information.
    pub fn from_file_with_env(
        path: impl AsRef<Path>,
    ) -> Result<(Self, Vec<(String, KeySource)>), ConfigError> {
        let content = std::fs::read_to_string(path.as_ref()).map_err(|e| ConfigError::Io {
            path: path.as_ref().display().to_string(),
            source: e,
        })?;

        let raw: RawConfig = toml::from_str(&content).map_err(ConfigError::Parse)?;
        let (config, key_sources) = Self::from_raw(raw)?;
        config.validate()?;

        Ok((config, key_sources))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_minimal_config() {
        let toml = r#"
            [server]
            listen = "127.0.0.1:9000"
        "#;

        let config = Config::parse_str(toml).unwrap();
        assert_eq!(config.server.listen, "127.0.0.1:9000");
        assert!(config.providers.is_empty());
    }

    #[test]
    fn test_parse_full_config() {
        let toml = r#"
            [server]
            listen = "127.0.0.1:8080"

            [database]
            path = "./test.db"

            [[providers]]
            name = "test-provider"
            url = "https://example.com/v1"
            models = ["gpt-4o", "claude-3.5-sonnet"]
            input_rate = 10
            output_rate = 30
            base_fee = 1

            [policies]
            default_strategy = "cheapest"

            [[policies.rules]]
            name = "code"
            allowed_models = ["gpt-4o"]
            strategy = "lowest_cost"
            max_sats_per_1m_output = 50000
            keywords = ["code", "function"]

            [logging]
            level = "debug"
            log_requests = true
        "#;

        let config = Config::parse_str(toml).unwrap();
        assert_eq!(config.providers.len(), 1);
        assert_eq!(config.providers[0].name, "test-provider");
        assert_eq!(config.providers[0].input_rate, 10.0);
        assert_eq!(config.policies.rules.len(), 1);
        assert_eq!(config.policies.rules[0].name, "code");
    }

    #[test]
    fn test_api_key_debug_redaction() {
        let key = ApiKey::from("super-secret-cashu-token");
        let debug_output = format!("{:?}", key);
        assert_eq!(debug_output, "[REDACTED]");
        assert!(!debug_output.contains("super-secret"));
    }

    #[test]
    fn test_api_key_display_redaction() {
        let key = ApiKey::from("super-secret-cashu-token");
        let display_output = format!("{}", key);
        assert_eq!(display_output, "[REDACTED]");
        assert!(!display_output.contains("super-secret"));
    }

    #[test]
    fn test_api_key_serialize_redaction() {
        let key = ApiKey::from("real-secret-value");
        let json = serde_json::to_string(&key).unwrap();
        assert_eq!(json, "\"[REDACTED]\"");
        assert!(!json.contains("real-secret"));
    }

    #[test]
    fn test_api_key_deserialize_from_string() {
        let key: ApiKey = serde_json::from_str("\"my-secret-key\"").unwrap();
        assert_eq!(key.expose_secret(), "my-secret-key");
    }

    #[test]
    fn test_api_key_expose_secret() {
        let key = ApiKey::from("the-actual-value");
        assert_eq!(key.expose_secret(), "the-actual-value");
    }

    #[test]
    fn test_provider_config_debug_redaction() {
        let config = ProviderConfig {
            name: "test".to_string(),
            url: "https://example.com/v1".to_string(),
            api_key: Some(ApiKey::from("cashuABCD1234secret")),
            models: vec![],
            input_rate: 10000.0,
            output_rate: 30000.0,
            base_fee: 1.0,
            tier: Tier::default(),
            auto_discover: false,
            model_rates: Default::default(),
            source: None,
            provider_id: None,
        };
        let debug_output = format!("{:?}", config);
        assert!(
            debug_output.contains("[REDACTED]"),
            "Debug output should contain [REDACTED]"
        );
        assert!(
            !debug_output.contains("cashuABCD1234secret"),
            "Debug output must not contain actual key"
        );
    }

    #[test]
    fn test_server_config_debug_redacts_tokens() {
        let server = ServerConfig {
            listen: default_listen(),
            rate_limit_rps: None,
            client_rate_limit_rps: None,
            auth_token: Some("proxy-secret-1234".into()),
            operator_token: Some("operator-secret-5678".into()),
        };
        let debug_output = format!("{:?}", server);
        assert!(!debug_output.contains("proxy-secret-1234"));
        assert!(!debug_output.contains("operator-secret-5678"));
        assert!(debug_output.contains("[REDACTED]"));
    }

    #[test]
    fn test_api_key_toml_deserialization() {
        let toml = r#"
            [server]
            listen = "127.0.0.1:9000"

            [[providers]]
            name = "test-provider"
            url = "https://example.com/v1"
            api_key = "cashuABCD1234secret"
            models = ["gpt-4o"]
            input_rate = 10
            output_rate = 30
            base_fee = 1
        "#;

        let config = Config::parse_str(toml).unwrap();
        assert_eq!(
            config.providers[0]
                .api_key
                .as_ref()
                .unwrap()
                .expose_secret(),
            "cashuABCD1234secret"
        );
        // Verify Debug doesn't leak
        let debug = format!("{:?}", config.providers[0]);
        assert!(!debug.contains("cashuABCD1234secret"));
        assert!(debug.contains("[REDACTED]"));
    }

    #[test]
    fn test_provider_config_without_api_key() {
        let toml = r#"
            [server]
            listen = "127.0.0.1:9000"

            [[providers]]
            name = "no-key-provider"
            url = "https://example.com/v1"
            models = ["gpt-4o"]
        "#;

        let config = Config::parse_str(toml).unwrap();
        assert!(config.providers[0].api_key.is_none());
    }

    // ── Expansion tests (using expand_env_vars_with, no global env state) ──

    #[test]
    fn test_expand_single_var() {
        let lookup = |name: &str| match name {
            "MY_KEY" => Some("cashuABCD".to_string()),
            _ => None,
        };
        let result = expand_env_vars_with("${MY_KEY}", "test", lookup).unwrap();
        assert_eq!(result, "cashuABCD");
    }

    #[test]
    fn test_expand_multiple_vars() {
        let lookup = |name: &str| match name {
            "SCHEME" => Some("https".to_string()),
            "HOST" => Some("example.com".to_string()),
            _ => None,
        };
        let result = expand_env_vars_with("${SCHEME}://${HOST}/v1", "test", lookup).unwrap();
        assert_eq!(result, "https://example.com/v1");
    }

    #[test]
    fn test_expand_no_vars_passthrough() {
        let lookup = |_: &str| -> Option<String> { panic!("should not be called") };
        let result = expand_env_vars_with("literal-value", "test", lookup).unwrap();
        assert_eq!(result, "literal-value");
    }

    #[test]
    fn test_expand_mixed_literal_and_var() {
        let lookup = |name: &str| match name {
            "KEY" => Some("resolved".to_string()),
            _ => None,
        };
        let result = expand_env_vars_with("prefix-${KEY}-suffix", "test", lookup).unwrap();
        assert_eq!(result, "prefix-resolved-suffix");
    }

    #[test]
    fn test_expand_missing_var_fails() {
        let lookup = |_: &str| None;
        let result = expand_env_vars_with("${MISSING}", "provider-alpha", lookup);
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("MISSING"), "Error should name the variable");
        assert!(
            err.contains("provider-alpha"),
            "Error should name the provider"
        );
    }

    #[test]
    fn test_expand_unclosed_brace_fails() {
        let lookup = |_: &str| -> Option<String> { panic!("should not be called") };
        let result = expand_env_vars_with("${UNCLOSED", "test", lookup);
        assert!(result.is_err());
        let err = result.unwrap_err().to_string().to_lowercase();
        assert!(
            err.contains("unclosed"),
            "Error should mention unclosed brace"
        );
    }

    #[test]
    fn test_expand_empty_var_name_fails() {
        let lookup = |_: &str| -> Option<String> { panic!("should not be called") };
        let result = expand_env_vars_with("${}", "test", lookup);
        assert!(result.is_err());
        let err = result.unwrap_err().to_string().to_lowercase();
        assert!(
            err.contains("empty"),
            "Error should mention empty variable name"
        );
    }

    #[test]
    fn test_expand_dollar_without_brace_passthrough() {
        let lookup = |_: &str| -> Option<String> { panic!("should not be called") };
        let result = expand_env_vars_with("$NOT_A_VAR", "test", lookup).unwrap();
        assert_eq!(result, "$NOT_A_VAR");
    }

    // ── Convention name tests ──

    #[test]
    fn test_convention_env_var_name_simple() {
        assert_eq!(convention_env_var_name("alpha"), "ARBSTR_ALPHA_API_KEY");
    }

    #[test]
    fn test_convention_env_var_name_hyphen() {
        assert_eq!(
            convention_env_var_name("provider-beta"),
            "ARBSTR_PROVIDER_BETA_API_KEY"
        );
    }

    #[test]
    fn test_convention_env_var_name_underscore() {
        assert_eq!(
            convention_env_var_name("my_service"),
            "ARBSTR_MY_SERVICE_API_KEY"
        );
    }

    // ── from_raw integration tests ──

    /// Helper to construct a minimal RawConfig with a single provider.
    fn make_raw_config(provider_name: &str, api_key: Option<String>) -> RawConfig {
        RawConfig {
            server: ServerConfig {
                listen: "127.0.0.1:9000".to_string(),
                rate_limit_rps: None,
                client_rate_limit_rps: None,
                auth_token: None,
                operator_token: None,
            },
            database: None,
            vault: None,
            tokenstats: None,
            providers: vec![RawProviderConfig {
                name: provider_name.to_string(),
                url: "https://example.com/v1".to_string(),
                api_key,
                models: vec![],
                input_rate: 0.0,
                output_rate: 0.0,
                base_fee: 0.0,
                tier: Tier::default(),
                auto_discover: false,
            }],
            policies: PoliciesConfig::default(),
            logging: LoggingConfig::default(),
            routing: RoutingConfig::default(),
        }
    }

    #[test]
    fn test_from_raw_literal_key() {
        let raw = make_raw_config("test-literal", Some("literal-key-value".to_string()));
        let (config, key_sources) = Config::from_raw(raw).unwrap();

        assert_eq!(key_sources.len(), 1);
        assert_eq!(key_sources[0].0, "test-literal");
        assert_eq!(key_sources[0].1, KeySource::Literal);
        assert_eq!(
            config.providers[0]
                .api_key
                .as_ref()
                .unwrap()
                .expose_secret(),
            "literal-key-value"
        );
    }

    #[test]
    fn test_from_raw_env_expanded_key() {
        let mut env = std::collections::HashMap::new();
        env.insert(
            "MY_EXPAND_KEY".to_string(),
            "cashu-expanded-token-abc123".to_string(),
        );

        let raw = make_raw_config("test-env-expand", Some("${MY_EXPAND_KEY}".to_string()));
        let (config, key_sources) =
            Config::from_raw_with_lookup(raw, |name| env.get(name).cloned()).unwrap();

        assert_eq!(key_sources[0].1, KeySource::EnvExpanded);
        assert_eq!(
            config.providers[0]
                .api_key
                .as_ref()
                .unwrap()
                .expose_secret(),
            "cashu-expanded-token-abc123"
        );
    }

    #[test]
    fn test_from_raw_convention_key() {
        let provider_name = "test-conv-0601";
        let var_name = convention_env_var_name(provider_name);
        let var_value = "cashu-convention-token-xyz789";

        let mut env = std::collections::HashMap::new();
        env.insert(var_name.clone(), var_value.to_string());

        let raw = make_raw_config(provider_name, None);
        let (config, key_sources) =
            Config::from_raw_with_lookup(raw, |name| env.get(name).cloned()).unwrap();

        assert_eq!(key_sources[0].1, KeySource::Convention(var_name));
        assert_eq!(
            config.providers[0]
                .api_key
                .as_ref()
                .unwrap()
                .expose_secret(),
            var_value
        );
    }

    #[test]
    fn test_from_raw_no_key() {
        let raw = make_raw_config("test-nokey-0601-unique", None);
        let (config, key_sources) = Config::from_raw_with_lookup(raw, |_| None).unwrap();

        assert_eq!(key_sources[0].1, KeySource::None);
        assert!(config.providers[0].api_key.is_none());
    }

    #[test]
    fn test_from_raw_missing_env_var_fails() {
        let raw = make_raw_config(
            "test-missing-env",
            Some("${DEFINITELY_MISSING}".to_string()),
        );
        let result = Config::from_raw_with_lookup(raw, |_| None);

        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("DEFINITELY_MISSING"),
            "Error should name the variable: {}",
            err
        );
        assert!(
            err.contains("test-missing-env"),
            "Error should name the provider: {}",
            err
        );
    }

    fn make_raw_config_with_vault(url: &str, internal_token: &str) -> RawConfig {
        let mut raw = make_raw_config("vault-test-provider", Some("literal".to_string()));
        raw.vault = Some(VaultConfig {
            url: url.to_string(),
            internal_token: ApiKey::from(internal_token),
            default_reserve_tokens: 4096,
            pending_threshold: 100,
        });
        raw
    }

    #[test]
    fn test_from_raw_vault_token_env_expanded() {
        let mut env = std::collections::HashMap::new();
        env.insert(
            "VAULT_INTERNAL_TOKEN".to_string(),
            "expanded-internal-token-0123456789abcdef".to_string(),
        );

        let raw = make_raw_config_with_vault("http://vault:3000", "${VAULT_INTERNAL_TOKEN}");
        let (config, _) = Config::from_raw_with_lookup(raw, |name| env.get(name).cloned()).unwrap();

        let vault = config.vault.unwrap();
        assert_eq!(
            vault.internal_token.expose_secret(),
            "expanded-internal-token-0123456789abcdef"
        );
        assert_eq!(vault.url, "http://vault:3000");
    }

    #[test]
    fn test_from_raw_vault_url_env_expanded() {
        let mut env = std::collections::HashMap::new();
        env.insert("VAULT_HOST".to_string(), "vault.internal".to_string());

        let raw = make_raw_config_with_vault("http://${VAULT_HOST}:3000", "literal-token");
        let (config, _) = Config::from_raw_with_lookup(raw, |name| env.get(name).cloned()).unwrap();

        let vault = config.vault.unwrap();
        assert_eq!(vault.url, "http://vault.internal:3000");
        assert_eq!(vault.internal_token.expose_secret(), "literal-token");
    }

    #[test]
    fn test_from_raw_vault_token_missing_env_var_fails() {
        let raw = make_raw_config_with_vault("http://vault:3000", "${VAULT_INTERNAL_TOKEN}");
        let result = Config::from_raw_with_lookup(raw, |_| None);

        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("VAULT_INTERNAL_TOKEN"),
            "Error should name the variable: {}",
            err
        );
        assert!(err.contains("vault"), "Error should name vault: {}", err);
    }

    #[test]
    fn test_operator_token_env_expanded() {
        let mut raw = make_raw_config_with_vault("http://vault:3000", "literal-token");
        raw.server.operator_token = Some("${ARBSTR_OPERATOR_TOKEN}".into());
        let (config, _) = Config::from_raw_with_lookup(raw, |name| {
            (name == "ARBSTR_OPERATOR_TOKEN").then(|| "ops-secret".to_string())
        })
        .unwrap();
        assert_eq!(
            config
                .server
                .operator_token
                .as_ref()
                .map(ApiKey::expose_secret),
            Some("ops-secret")
        );
    }

    #[test]
    fn test_operator_token_empty_is_unset() {
        // arbstr-node passes ARBSTR_OPERATOR_TOKEN=${ARBSTR_OPERATOR_TOKEN:-}, so an
        // unset variable arrives as an empty string and must not become a token
        for value in ["", "   ", "${EMPTY}"] {
            let mut raw = make_raw_config_with_vault("http://vault:3000", "literal-token");
            raw.server.operator_token = Some(value.into());
            let (config, _) = Config::from_raw_with_lookup(raw, |_| Some(String::new())).unwrap();
            assert!(config.server.operator_token.is_none(), "value {:?}", value);
        }
    }

    #[test]
    fn test_auth_token_env_expanded() {
        let mut raw = make_raw_config_with_vault("http://vault:3000", "literal-token");
        raw.server.auth_token = Some("${ARBSTR_AUTH_TOKEN}".into());
        let (config, _) = Config::from_raw_with_lookup(raw, |name| {
            (name == "ARBSTR_AUTH_TOKEN").then(|| "proxy-secret".to_string())
        })
        .unwrap();
        assert_eq!(
            config.server.auth_token.as_ref().map(ApiKey::expose_secret),
            Some("proxy-secret")
        );
    }

    #[test]
    fn test_auth_token_missing_var_errors() {
        let mut raw = make_raw_config_with_vault("http://vault:3000", "literal-token");
        raw.server.auth_token = Some("${ARBSTR_AUTH_TOKEN}".into());
        let err = Config::from_raw_with_lookup(raw, |_| None)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("ARBSTR_AUTH_TOKEN"),
            "Error should name the variable: {err}"
        );
        assert!(
            err.contains("auth_token"),
            "Error should name the field: {err}"
        );
    }

    #[test]
    fn test_auth_token_empty_is_error() {
        // Unlike operator_token, an empty auth_token must never mean "unset":
        // unset auth_token is an unauthenticated proxy in free mode.
        for value in ["", "   ", "${EMPTY}"] {
            let mut raw = make_raw_config_with_vault("http://vault:3000", "literal-token");
            raw.server.auth_token = Some(value.into());
            let err = Config::from_raw_with_lookup(raw, |_| Some(String::new()))
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("empty") && err.contains("auth_token"),
                "value {:?} should error as empty: {}",
                value,
                err
            );
            // A literal "" involves no environment variable, so the error
            // must be a validation error, not a missing-variable one.
            assert!(
                !err.contains("Environment variable"),
                "value {:?} must not claim a missing env var: {}",
                value,
                err
            );
        }
    }

    #[test]
    fn test_auth_token_literal_unchanged() {
        let mut raw = make_raw_config_with_vault("http://vault:3000", "literal-token");
        raw.server.auth_token = Some("proxy-secret-1234".into());
        let (config, _) =
            Config::from_raw_with_lookup(raw, |_| panic!("no lookup should happen")).unwrap();
        assert_eq!(
            config.server.auth_token.as_ref().map(ApiKey::expose_secret),
            Some("proxy-secret-1234")
        );
    }

    // ── Masked prefix tests ──

    #[test]
    fn test_masked_prefix_normal_key() {
        let key = ApiKey::from("cashuAbcdefghijklmnop");
        assert_eq!(key.masked_prefix(), "cashuA...***");
    }

    #[test]
    fn test_masked_prefix_short_key_redacted() {
        let key = ApiKey::from("short");
        assert_eq!(key.masked_prefix(), "[REDACTED]");
    }

    #[test]
    fn test_masked_prefix_boundary_key() {
        let key = ApiKey::from("1234567890"); // exactly 10 chars
        assert_eq!(key.masked_prefix(), "123456...***");
    }

    #[test]
    fn test_masked_prefix_does_not_expose_full_key() {
        let key = ApiKey::from("cashuABCD1234secrettoken");
        let masked = key.masked_prefix();
        assert!(masked.contains("cashuA"));
        assert!(!masked.contains("secrettoken"));
        assert!(masked.ends_with("...***"));
    }

    // ── File permission tests ──

    #[cfg(unix)]
    #[test]
    fn test_check_permissions_too_open() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test-config.toml");
        std::fs::write(&path, "[server]\nlisten = \"127.0.0.1:8080\"").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let result = check_file_permissions(&path);
        assert!(result.is_some(), "0644 should trigger warning");
        let (_, mode) = result.unwrap();
        assert_eq!(mode, 0o644);
    }

    #[cfg(unix)]
    #[test]
    fn test_check_permissions_correct() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test-config.toml");
        std::fs::write(&path, "[server]\nlisten = \"127.0.0.1:8080\"").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let result = check_file_permissions(&path);
        assert!(result.is_none(), "0600 should not trigger warning");
    }

    // ── Tier enum tests ──

    #[test]
    fn test_tier_default_is_standard() {
        assert_eq!(Tier::default(), Tier::Standard);
    }

    #[test]
    fn test_tier_ordering() {
        assert!(Tier::Local < Tier::Standard);
        assert!(Tier::Standard < Tier::Frontier);
        assert!(Tier::Local < Tier::Frontier);
    }

    #[test]
    fn test_tier_serialize_lowercase() {
        assert_eq!(serde_json::to_string(&Tier::Local).unwrap(), "\"local\"");
        assert_eq!(
            serde_json::to_string(&Tier::Standard).unwrap(),
            "\"standard\""
        );
        assert_eq!(
            serde_json::to_string(&Tier::Frontier).unwrap(),
            "\"frontier\""
        );
    }

    #[test]
    fn test_tier_deserialize_lowercase() {
        assert_eq!(
            serde_json::from_str::<Tier>("\"local\"").unwrap(),
            Tier::Local
        );
        assert_eq!(
            serde_json::from_str::<Tier>("\"standard\"").unwrap(),
            Tier::Standard
        );
        assert_eq!(
            serde_json::from_str::<Tier>("\"frontier\"").unwrap(),
            Tier::Frontier
        );
    }

    #[test]
    fn test_tier_deserialize_invalid_fails() {
        assert!(serde_json::from_str::<Tier>("\"invalid\"").is_err());
    }

    #[test]
    fn test_routing_config_defaults() {
        let rc = RoutingConfig::default();
        assert!((rc.complexity_threshold_low - 0.4).abs() < f64::EPSILON);
        assert!((rc.complexity_threshold_high - 0.7).abs() < f64::EPSILON);
    }

    #[test]
    fn test_complexity_weights_defaults() {
        let cw = ComplexityWeightsConfig::default();
        assert!((cw.context_length - 1.0).abs() < f64::EPSILON);
        assert!((cw.code_blocks - 1.0).abs() < f64::EPSILON);
        assert!((cw.multi_file - 1.0).abs() < f64::EPSILON);
        assert!((cw.reasoning_keywords - 1.0).abs() < f64::EPSILON);
        assert!((cw.conversation_depth - 1.0).abs() < f64::EPSILON);
    }

    #[cfg(unix)]
    #[test]
    fn test_check_permissions_read_only_ok() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test-config.toml");
        std::fs::write(&path, "[server]\nlisten = \"127.0.0.1:8080\"").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400)).unwrap();
        let result = check_file_permissions(&path);
        assert!(result.is_none(), "0400 should not trigger warning");
    }

    // ── Backward compatibility and tier/routing parsing tests ──

    #[test]
    fn test_parse_config_without_tier_field() {
        let toml = r#"
            [server]
            listen = "127.0.0.1:8080"

            [[providers]]
            name = "test"
            url = "http://localhost/v1"
            input_rate = 5
            output_rate = 15
        "#;

        let config = Config::parse_str(toml).unwrap();
        assert_eq!(config.providers[0].tier, Tier::Standard);
    }

    #[test]
    fn test_parse_config_with_tier_field() {
        let toml = r#"
            [server]
            listen = "127.0.0.1:8080"

            [[providers]]
            name = "local-llm"
            url = "http://localhost:1234/v1"
            tier = "local"
        "#;

        let config = Config::parse_str(toml).unwrap();
        assert_eq!(config.providers[0].tier, Tier::Local);
    }

    #[test]
    fn test_parse_config_with_routing_section() {
        let toml = r#"
            [server]
            listen = "127.0.0.1:8080"

            [routing]
            complexity_threshold_low = 0.3
            complexity_threshold_high = 0.8

            [routing.complexity_weights]
            context_length = 2.0
            code_blocks = 0.5
        "#;

        let config = Config::parse_str(toml).unwrap();
        assert!((config.routing.complexity_threshold_low - 0.3).abs() < f64::EPSILON);
        assert!((config.routing.complexity_threshold_high - 0.8).abs() < f64::EPSILON);
        assert!((config.routing.complexity_weights.context_length - 2.0).abs() < f64::EPSILON);
        assert!((config.routing.complexity_weights.code_blocks - 0.5).abs() < f64::EPSILON);
        // Unset weights should default to 1.0
        assert!((config.routing.complexity_weights.multi_file - 1.0).abs() < f64::EPSILON);
    }

    #[test]
    fn test_parse_config_without_routing_section() {
        let toml = r#"
            [server]
            listen = "127.0.0.1:8080"
        "#;

        let config = Config::parse_str(toml).unwrap();
        assert!((config.routing.complexity_threshold_low - 0.4).abs() < f64::EPSILON);
        assert!((config.routing.complexity_threshold_high - 0.7).abs() < f64::EPSILON);
    }

    #[test]
    fn test_tier_escalate_local() {
        assert_eq!(Tier::Local.escalate(), Some(Tier::Standard));
    }

    #[test]
    fn test_tier_escalate_standard() {
        assert_eq!(Tier::Standard.escalate(), Some(Tier::Frontier));
    }

    #[test]
    fn test_tier_escalate_frontier() {
        assert_eq!(Tier::Frontier.escalate(), None);
    }

    // ── Config::validate tests ──

    /// A config that must pass every validation rule.
    fn validated_config() -> Config {
        let raw = make_raw_config("validate-test", Some("literal-key".to_string()));
        let (config, _) = Config::from_raw_with_lookup(raw, |_| None).unwrap();
        config.validate().expect("baseline config must be valid");
        config
    }

    fn tokenstats_config() -> TokenstatsConfig {
        TokenstatsConfig {
            url: "https://tokenstats.ai".to_string(),
            poll_interval_secs: 60,
            min_reliability: 0.5,
            stale_after_secs: 600,
            blend_ratio: 3.0,
            source: None,
            keys: Default::default(),
            allowed_hosts: vec![],
            max_price_sats_per_1m: 1_000_000.0,
            require_verified_identity: false,
            require_healthy: false,
        }
    }

    #[test]
    fn test_validate_accepts_baseline() {
        validated_config();
    }

    #[test]
    fn test_validate_rejects_duplicate_provider_names() {
        let mut config = validated_config();
        config.providers.push(config.providers[0].clone());
        let err = config.validate().unwrap_err().to_string();
        assert!(err.contains("Duplicate provider name"), "{err}");
    }

    #[test]
    fn test_validate_rejects_bad_provider_rates() {
        for (input_rate, output_rate, base_fee) in [
            (f64::NAN, 0.0, 0.0),
            (0.0, f64::INFINITY, 0.0),
            (0.0, 0.0, -1.0),
            (f64::NEG_INFINITY, 0.0, 0.0),
        ] {
            let mut config = validated_config();
            config.providers[0].input_rate = input_rate;
            config.providers[0].output_rate = output_rate;
            config.providers[0].base_fee = base_fee;
            let err = config.validate().unwrap_err().to_string();
            assert!(
                err.contains("must be finite"),
                "{input_rate}/{output_rate}/{base_fee}: {err}"
            );
        }
    }

    #[test]
    fn test_validate_rejects_bad_model_rates() {
        let mut config = validated_config();
        config.providers[0]
            .model_rates
            .insert("gpt-4o".to_string(), ModelRates::new(f64::NAN, 1.0, 0.0));
        let err = config.validate().unwrap_err().to_string();
        assert!(
            err.contains("model") && err.contains("must be finite"),
            "{err}"
        );
    }

    #[test]
    fn test_validate_rejects_inverted_complexity_thresholds() {
        let mut config = validated_config();
        config.routing.complexity_threshold_low = 0.7;
        config.routing.complexity_threshold_high = 0.4;
        assert!(config
            .validate()
            .unwrap_err()
            .to_string()
            .contains("complexity_threshold_low"));

        let mut config = validated_config();
        config.routing.complexity_threshold_low = f64::NAN;
        assert!(config.validate().is_err());

        let mut config = validated_config();
        config.routing.complexity_threshold_low = 0.5;
        config.routing.complexity_threshold_high = 0.5;
        assert!(
            config.validate().is_err(),
            "equal thresholds leave no middle band"
        );
    }

    #[test]
    fn test_validate_rejects_bad_tokenstats_numbers() {
        for min_reliability in [1.5, -0.1, f64::NAN] {
            let mut config = validated_config();
            let mut ts = tokenstats_config();
            ts.min_reliability = min_reliability;
            config.tokenstats = Some(ts);
            let err = config.validate().unwrap_err().to_string();
            assert!(err.contains("min_reliability"), "{min_reliability}: {err}");
        }

        for blend_ratio in [-1.0, f64::NAN] {
            let mut config = validated_config();
            let mut ts = tokenstats_config();
            ts.blend_ratio = blend_ratio;
            config.tokenstats = Some(ts);
            let err = config.validate().unwrap_err().to_string();
            assert!(err.contains("blend_ratio"), "{blend_ratio}: {err}");
        }

        for max_price in [0.0, -5.0, f64::NAN] {
            let mut config = validated_config();
            let mut ts = tokenstats_config();
            ts.max_price_sats_per_1m = max_price;
            config.tokenstats = Some(ts);
            let err = config.validate().unwrap_err().to_string();
            assert!(err.contains("max_price_sats_per_1m"), "{max_price}: {err}");
        }

        let mut config = validated_config();
        let mut ts = tokenstats_config();
        ts.stale_after_secs = 0;
        config.tokenstats = Some(ts);
        let err = config.validate().unwrap_err().to_string();
        assert!(err.contains("stale_after_secs"), "{err}");
    }

    #[test]
    fn test_validate_rejects_unauthenticated_non_loopback_listen() {
        for listen in [
            "0.0.0.0:8080",
            ":8080",
            "[::]:8080",
            "192.168.1.10:8080",
            "example.com:8080",
            // `127.`-prefixed hostnames are NOT loopback: they can resolve
            // off-box (e.g. 127.example), so only IP parsing counts.
            "127.example:8080",
            // v4-mapped loopback and trailing-dot localhost fail closed
            "[::ffff:127.0.0.1]:8080",
            "localhost.:8080",
        ] {
            let mut config = validated_config();
            config.server.listen = listen.to_string();
            let err = config.validate().unwrap_err().to_string();
            assert!(err.contains("auth_token"), "{listen}: {err}");
        }

        // operator_token alone does not authenticate chat traffic
        let mut config = validated_config();
        config.server.listen = "0.0.0.0:8080".to_string();
        config.server.operator_token = Some("ops-secret".into());
        assert!(
            config.validate().is_err(),
            "operator_token must not exempt the listen rule"
        );
    }

    #[test]
    fn test_validate_allows_non_loopback_with_auth_or_vault() {
        // auth_token set: callers authenticate against it
        let mut config = validated_config();
        config.server.listen = "0.0.0.0:8080".to_string();
        config.server.auth_token = Some("secret".into());
        config.validate().unwrap();

        // [vault] set: callers authenticate against the vault
        let mut config = validated_config();
        config.server.listen = "0.0.0.0:8080".to_string();
        config.vault = Some(VaultConfig {
            url: "http://vault:3000".to_string(),
            internal_token: "internal".into(),
            default_reserve_tokens: 4096,
            pending_threshold: 100,
        });
        config.validate().unwrap();

        // loopback without auth: only the local host can reach it
        for listen in [
            "127.0.0.1:8080",
            "localhost:8080",
            "[::1]:8080",
            "127.5.4.3:8080",
        ] {
            let mut config = validated_config();
            config.server.listen = listen.to_string();
            config
                .validate()
                .unwrap_or_else(|e| panic!("{listen} should be loopback: {e}"));
        }
    }
}
