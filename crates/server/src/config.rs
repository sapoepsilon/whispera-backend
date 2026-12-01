//! Server configuration: an optional TOML file, then environment overrides.
//!
//! Default-closed: the server refuses to start without account auth configured.

use std::net::SocketAddr;
use std::path::PathBuf;

use serde::Deserialize;
use whispera_auth::static_token::parse_spec;
use whispera_auth::{AuthConfig, OidcConfig};
use whispera_relay::RelayLimits;

use crate::hosts::HostOwners;
use crate::recordings::{RecordingsSettings, DEFAULT_DIR};
use crate::relay_edge::{AdminSecret, EdgeSettings};
use crate::stt_proxy::SttSettings;

/// Minimum admin HMAC secret length in bytes (e.g. `openssl rand -hex 32`).
pub const MIN_ADMIN_SECRET_BYTES: usize = 32;

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("cannot read config file {path}: {err}")]
    Read { path: String, err: std::io::Error },
    #[error("invalid config file: {0}")]
    Toml(String),
    #[error("{0}")]
    Invalid(String),
}

fn default_listen() -> SocketAddr {
    SocketAddr::from(([0, 0, 0, 0], 8080))
}
fn default_db() -> String {
    "sqlite://whispera.db".into()
}
fn default_skew() -> i64 {
    whispera_proto::sign::DEFAULT_CLOCK_SKEW_S
}
fn default_max_devices() -> i64 {
    50
}
fn default_mac_tick() -> u64 {
    crate::presence::DEFAULT_TICK_SECS
}
fn default_max_body() -> usize {
    256 * 1024
}

/// Per-client-IP token bucket.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RateLimitConfig {
    /// Sustained requests per second per IP. 0 disables rate limiting.
    pub per_second: f64,
    /// Bucket size.
    pub burst: u32,
}

impl Default for RateLimitConfig {
    fn default() -> Self {
        Self {
            per_second: 20.0,
            burst: 60,
        }
    }
}

/// Relay limits as they appear in TOML (all optional).
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RelayConfig {
    pub max_ciphertext_bytes: Option<usize>,
    pub default_ttl_s: Option<u32>,
    pub max_ttl_s: Option<u32>,
    pub max_messages_per_device: Option<i64>,
    pub max_bytes_per_device: Option<i64>,
    pub fetch_limit: Option<i64>,
    pub max_wait_s: Option<u64>,
}

impl RelayConfig {
    pub fn limits(&self) -> RelayLimits {
        let d = RelayLimits::default();
        RelayLimits {
            max_ciphertext_bytes: self.max_ciphertext_bytes.unwrap_or(d.max_ciphertext_bytes),
            default_ttl_s: self.default_ttl_s.unwrap_or(d.default_ttl_s),
            max_ttl_s: self.max_ttl_s.unwrap_or(d.max_ttl_s),
            max_messages_per_device: self
                .max_messages_per_device
                .unwrap_or(d.max_messages_per_device),
            max_bytes_per_device: self.max_bytes_per_device.unwrap_or(d.max_bytes_per_device),
            fetch_limit: self.fetch_limit.unwrap_or(d.fetch_limit),
            max_wait_s: self.max_wait_s.unwrap_or(d.max_wait_s),
        }
    }
}

/// APNs settings from TOML. The key itself is read from `key_path`, never inline.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ApnsFileConfig {
    pub key_path: PathBuf,
    pub key_id: String,
    pub team_id: String,
    pub topic: String,
    /// Replace Apple's sandbox endpoint (e.g. `http://127.0.0.1:18082` for
    /// `whispera-apns-mock`). Omitted = Apple.
    #[serde(default)]
    pub sandbox_url: Option<String>,
    /// Replace Apple's production endpoint. Omitted = Apple.
    #[serde(default)]
    pub production_url: Option<String>,
}

/// Effective APNs endpoint overrides (`[apns] sandbox_url` / `production_url`,
/// overridden by `APNS_SANDBOX_URL` / `APNS_PRODUCTION_URL`). `None` = Apple.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ApnsEndpoints {
    pub sandbox_url: Option<String>,
    pub production_url: Option<String>,
}

impl ApnsEndpoints {
    /// True when either endpoint points somewhere other than Apple.
    pub fn is_custom(&self) -> bool {
        self.sandbox_url.is_some() || self.production_url.is_some()
    }
}

/// `[relay_edge]`: the Cloudflare edge relay (all optional, off by default).
/// The admin HMAC secret is never read from TOML: set `RELAY_ADMIN_HMAC` or
/// `RELAY_ADMIN_HMAC_FILE` (a path whose trimmed contents are the secret).
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RelayEdgeConfig {
    /// Advertised as `relay_url` in `/v1/health` (`WHISPERA_RELAY_EDGE_PUBLIC_URL`).
    pub public_url: Option<String>,
    /// Worker base URL for the device webhook (`WHISPERA_RELAY_EDGE_ADMIN_URL`).
    pub admin_url: Option<String>,
}

/// `[hosts]`: who may own host devices (`role: "host"`). Empty = nobody.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct HostsConfig {
    /// Account identities as `issuer|subject` (`WHISPERA_HOST_OWNERS`,
    /// comma-separated, replaces this list when set).
    #[serde(default)]
    pub owners: Vec<String>,
}

/// `[stt]`: the hosted STT passthrough (`/v1/stt/*`). Off unless
/// `upstream_url` (`WHISPERA_STT_UPSTREAM_URL`) is set. Every field has an
/// environment override; see [`SttSettings`] for the defaults.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SttConfig {
    /// OpenAI-compatible base URL, e.g. `http://speaches:8000/v1`.
    pub upstream_url: Option<String>,
    /// Accounts allowed to use hosted STT, as `issuer|subject`
    /// (`WHISPERA_STT_ACCOUNTS`, comma-separated). Empty = nobody.
    #[serde(default)]
    pub accounts: Vec<String>,
    /// Upstream model ids clients may request (`WHISPERA_STT_MODELS`).
    pub models: Option<Vec<String>>,
    pub max_upload_bytes: Option<usize>,
    pub max_concurrency: Option<usize>,
    pub max_per_account: Option<usize>,
    /// Audio seconds per account per UTC day; 0 = unlimited.
    pub daily_seconds: Option<i64>,
    pub timeout_secs: Option<u64>,
}

/// `[recordings]`: server-side audio history (needs hosted STT). On by
/// default at [`DEFAULT_DIR`]; `dir = "off"` (`WHISPERA_RECORDINGS_DIR=off`)
/// turns it off.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RecordingsConfig {
    pub dir: Option<String>,
    /// Days to keep a recording after it was stored; 0 = forever.
    pub retention_days: Option<i64>,
    /// Stored audio bytes per account.
    pub max_bytes_per_account: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default = "default_listen")]
    pub listen: SocketAddr,
    #[serde(default = "default_db")]
    pub database_url: String,
    /// Use `X-Forwarded-For` / `CF-Connecting-IP` for the client IP (rate limiting).
    /// Only enable behind a reverse proxy that sets them.
    #[serde(default)]
    pub trust_proxy_headers: bool,
    #[serde(default = "default_skew")]
    pub clock_skew_s: i64,
    #[serde(default = "default_max_devices")]
    pub max_devices_per_account: i64,
    #[serde(default = "default_max_body")]
    pub max_body_bytes: usize,
    /// Seconds between "Mac unreachable" watcher passes (0 disables).
    #[serde(default = "default_mac_tick")]
    pub mac_unreachable_tick_secs: u64,
    #[serde(default)]
    pub auth: Option<AuthConfig>,
    #[serde(default)]
    pub rate_limit: RateLimitConfig,
    #[serde(default)]
    pub relay: RelayConfig,
    #[serde(default)]
    pub apns: Option<ApnsFileConfig>,
    /// Filled from `[apns]` and the environment by [`Config::load`].
    #[serde(skip)]
    pub apns_endpoints: ApnsEndpoints,
    #[serde(default)]
    pub relay_edge: RelayEdgeConfig,
    /// Filled from `[relay_edge]` and the environment by [`Config::load`].
    #[serde(skip)]
    pub relay_edge_settings: EdgeSettings,
    #[serde(default)]
    pub hosts: HostsConfig,
    /// Parsed from `[hosts]` and `WHISPERA_HOST_OWNERS` by [`Config::load`].
    #[serde(skip)]
    pub host_owners: HostOwners,
    #[serde(default)]
    pub stt: SttConfig,
    /// Filled from `[stt]` and the environment by [`Config::load`].
    #[serde(skip)]
    pub stt_settings: SttSettings,
    #[serde(default)]
    pub recordings: RecordingsConfig,
    /// Filled from `[recordings]` and the environment by [`Config::load`].
    #[serde(skip)]
    pub recordings_settings: RecordingsSettings,
}

fn list(v: &str) -> Vec<String> {
    v.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect()
}

impl Config {
    /// Load from `WHISPERA_CONFIG` (if set) and the environment.
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::load(|k| std::env::var(k).ok().filter(|v| !v.is_empty()))
    }

    /// Load using `get` for environment lookups (testable).
    pub fn load(get: impl Fn(&str) -> Option<String>) -> Result<Self, ConfigError> {
        let mut cfg: Config = match get("WHISPERA_CONFIG") {
            Some(path) => {
                let text = std::fs::read_to_string(&path)
                    .map_err(|err| ConfigError::Read { path, err })?;
                Self::from_toml(&text)?
            }
            None => Self::from_toml("")?,
        };
        cfg.apply_env(&get)?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn from_toml(text: &str) -> Result<Self, ConfigError> {
        let mut cfg: Config = toml::from_str(text).map_err(|e| ConfigError::Toml(e.to_string()))?;
        if let Some(a) = &cfg.apns {
            cfg.apns_endpoints = ApnsEndpoints {
                sandbox_url: a.sandbox_url.clone(),
                production_url: a.production_url.clone(),
            };
        }
        cfg.relay_edge_settings.public_url = cfg.relay_edge.public_url.clone();
        cfg.relay_edge_settings.admin_url = cfg.relay_edge.admin_url.clone();
        cfg.host_owners = HostOwners::parse(&cfg.hosts.owners)
            .map_err(|e| ConfigError::Invalid(format!("hosts.owners: {e}")))?;
        let st = &cfg.stt;
        let mut ss = SttSettings {
            upstream_url: st.upstream_url.clone(),
            accounts: HostOwners::parse(&st.accounts)
                .map_err(|e| ConfigError::Invalid(format!("stt.accounts: {e}")))?,
            ..SttSettings::default()
        };
        if let Some(m) = &st.models {
            ss.models = m.clone();
        }
        ss.max_upload_bytes = st.max_upload_bytes.unwrap_or(ss.max_upload_bytes);
        ss.max_concurrency = st.max_concurrency.unwrap_or(ss.max_concurrency);
        ss.max_per_account = st.max_per_account.unwrap_or(ss.max_per_account);
        ss.daily_seconds = st.daily_seconds.unwrap_or(ss.daily_seconds);
        ss.timeout_secs = st.timeout_secs.unwrap_or(ss.timeout_secs);
        cfg.stt_settings = ss;
        let rc = &cfg.recordings;
        let d = RecordingsSettings::default();
        cfg.recordings_settings = RecordingsSettings {
            dir: recordings_dir(rc.dir.as_deref().unwrap_or(DEFAULT_DIR)),
            retention_days: rc.retention_days.unwrap_or(d.retention_days),
            max_bytes_per_account: rc.max_bytes_per_account.unwrap_or(d.max_bytes_per_account),
        };
        Ok(cfg)
    }

    fn apply_env(&mut self, get: &impl Fn(&str) -> Option<String>) -> Result<(), ConfigError> {
        let bad = |k: &str| ConfigError::Invalid(format!("{k}: invalid value"));
        if let Some(v) = get("WHISPERA_LISTEN") {
            self.listen = v.parse().map_err(|_| bad("WHISPERA_LISTEN"))?;
        }
        if let Some(v) = get("WHISPERA_DATABASE_URL") {
            self.database_url = v;
        }
        if let Some(v) = get("WHISPERA_TRUST_PROXY_HEADERS") {
            self.trust_proxy_headers = matches!(v.as_str(), "1" | "true" | "yes");
        }
        if let Some(v) = get("WHISPERA_RATE_LIMIT_PER_SECOND") {
            self.rate_limit.per_second = v
                .parse()
                .map_err(|_| bad("WHISPERA_RATE_LIMIT_PER_SECOND"))?;
        }
        if let Some(v) = get("WHISPERA_RATE_LIMIT_BURST") {
            self.rate_limit.burst = v.parse().map_err(|_| bad("WHISPERA_RATE_LIMIT_BURST"))?;
        }
        if let Some(v) = get("WHISPERA_MAC_UNREACHABLE_TICK_SECS") {
            self.mac_unreachable_tick_secs = v
                .parse()
                .map_err(|_| bad("WHISPERA_MAC_UNREACHABLE_TICK_SECS"))?;
        }
        if let Some(v) = get("APNS_SANDBOX_URL") {
            self.apns_endpoints.sandbox_url = Some(v);
        }
        if let Some(v) = get("APNS_PRODUCTION_URL") {
            self.apns_endpoints.production_url = Some(v);
        }
        let edge = &mut self.relay_edge_settings;
        if let Some(v) = get("WHISPERA_RELAY_EDGE_PUBLIC_URL") {
            edge.public_url = Some(v);
        }
        if let Some(v) = get("WHISPERA_RELAY_EDGE_ADMIN_URL") {
            edge.admin_url = Some(v);
        }
        edge.public_url = edge.public_url.take().map(trim_url);
        edge.admin_url = edge.admin_url.take().map(trim_url);
        edge.secret = match (get("RELAY_ADMIN_HMAC"), get("RELAY_ADMIN_HMAC_FILE")) {
            (Some(_), Some(_)) => {
                return Err(ConfigError::Invalid(
                    "set only one of RELAY_ADMIN_HMAC and RELAY_ADMIN_HMAC_FILE".into(),
                ))
            }
            (Some(v), None) => Some(AdminSecret::new(v.trim().as_bytes())),
            (None, Some(path)) => {
                let text = std::fs::read_to_string(&path)
                    .map_err(|err| ConfigError::Read { path, err })?;
                Some(AdminSecret::new(text.trim().as_bytes()))
            }
            (None, None) => None,
        };
        if let Some(v) = get("WHISPERA_HOST_OWNERS") {
            self.host_owners = HostOwners::from_spec(&v)
                .map_err(|e| ConfigError::Invalid(format!("WHISPERA_HOST_OWNERS: {e}")))?;
        }
        let stt = &mut self.stt_settings;
        if let Some(v) = get("WHISPERA_STT_UPSTREAM_URL") {
            stt.upstream_url = Some(v);
        }
        stt.upstream_url = stt.upstream_url.take().map(trim_url);
        if let Some(v) = get("WHISPERA_STT_ACCOUNTS") {
            stt.accounts = HostOwners::from_spec(&v)
                .map_err(|e| ConfigError::Invalid(format!("WHISPERA_STT_ACCOUNTS: {e}")))?;
        }
        if let Some(v) = get("WHISPERA_STT_MODELS") {
            stt.models = list(&v);
        }
        if let Some(v) = get("WHISPERA_STT_MAX_UPLOAD_BYTES") {
            stt.max_upload_bytes = v
                .parse()
                .map_err(|_| bad("WHISPERA_STT_MAX_UPLOAD_BYTES"))?;
        }
        if let Some(v) = get("WHISPERA_STT_MAX_CONCURRENCY") {
            stt.max_concurrency = v.parse().map_err(|_| bad("WHISPERA_STT_MAX_CONCURRENCY"))?;
        }
        if let Some(v) = get("WHISPERA_STT_MAX_PER_ACCOUNT") {
            stt.max_per_account = v.parse().map_err(|_| bad("WHISPERA_STT_MAX_PER_ACCOUNT"))?;
        }
        if let Some(v) = get("WHISPERA_STT_DAILY_SECONDS") {
            stt.daily_seconds = v.parse().map_err(|_| bad("WHISPERA_STT_DAILY_SECONDS"))?;
        }
        if let Some(v) = get("WHISPERA_STT_TIMEOUT_SECS") {
            stt.timeout_secs = v.parse().map_err(|_| bad("WHISPERA_STT_TIMEOUT_SECS"))?;
        }
        let rec = &mut self.recordings_settings;
        if let Some(v) = get("WHISPERA_RECORDINGS_DIR") {
            rec.dir = recordings_dir(&v);
        }
        if let Some(v) = get("WHISPERA_RECORDINGS_RETENTION_DAYS") {
            rec.retention_days = v
                .parse()
                .map_err(|_| bad("WHISPERA_RECORDINGS_RETENTION_DAYS"))?;
        }
        if let Some(v) = get("WHISPERA_RECORDINGS_MAX_BYTES") {
            rec.max_bytes_per_account = v
                .parse()
                .map_err(|_| bad("WHISPERA_RECORDINGS_MAX_BYTES"))?;
        }
        let tokens = get("WHISPERA_STATIC_TOKENS");
        let issuer = get("WHISPERA_OIDC_ISSUER");
        match (tokens, issuer) {
            (Some(_), Some(_)) => {
                return Err(ConfigError::Invalid(
                    "set only one of WHISPERA_STATIC_TOKENS and WHISPERA_OIDC_ISSUER".into(),
                ))
            }
            (Some(spec), None) => {
                let tokens = parse_spec(&spec).map_err(|e| ConfigError::Invalid(e.to_string()))?;
                self.auth = Some(AuthConfig::Static { tokens });
            }
            (None, Some(issuer)) => {
                let mut o = OidcConfig {
                    issuer,
                    ..Default::default()
                };
                if let Some(v) = get("WHISPERA_OIDC_AUDIENCES") {
                    o.audiences = list(&v);
                }
                if let Some(v) = get("WHISPERA_OIDC_AUTHORIZED_PARTIES") {
                    o.authorized_parties = list(&v);
                }
                o.jwks_uri = get("WHISPERA_OIDC_JWKS_URI");
                if let Some(v) = get("WHISPERA_OIDC_ALLOWED_ALGS") {
                    let algs = list(&v)
                        .into_iter()
                        .map(serde_json::Value::String)
                        .collect();
                    o.allowed_algs = serde_json::from_value(serde_json::Value::Array(algs))
                        .map_err(|_| bad("WHISPERA_OIDC_ALLOWED_ALGS"))?;
                }
                self.auth = Some(AuthConfig::Oidc(o));
            }
            (None, None) => {}
        }
        Ok(())
    }

    fn validate(&self) -> Result<(), ConfigError> {
        if self.auth.is_none() {
            return Err(ConfigError::Invalid(
                "no account authentication configured (default-closed): set [auth] in the \
                 config file, WHISPERA_STATIC_TOKENS, or WHISPERA_OIDC_ISSUER"
                    .into(),
            ));
        }
        if self.clock_skew_s <= 0 || self.clock_skew_s > 600 {
            return Err(ConfigError::Invalid("clock_skew_s must be 1..=600".into()));
        }
        if self.rate_limit.per_second < 0.0 || !self.rate_limit.per_second.is_finite() {
            return Err(ConfigError::Invalid(
                "rate_limit.per_second must be >= 0".into(),
            ));
        }
        if self.rate_limit.per_second > 0.0 && self.rate_limit.burst == 0 {
            return Err(ConfigError::Invalid("rate_limit.burst must be >= 1".into()));
        }
        for (name, url) in [
            ("sandbox_url", &self.apns_endpoints.sandbox_url),
            ("production_url", &self.apns_endpoints.production_url),
        ] {
            if let Some(u) = url {
                if !(u.starts_with("http://") || u.starts_with("https://")) {
                    return Err(ConfigError::Invalid(format!(
                        "apns {name} must start with http:// or https://"
                    )));
                }
                if !is_loopback_url(u) {
                    return Err(ConfigError::Invalid(format!(
                        "apns {name} override must point at loopback (127.0.0.1, ::1 or localhost)"
                    )));
                }
            }
        }
        let edge = &self.relay_edge_settings;
        for (name, url) in [
            ("public_url", &edge.public_url),
            ("admin_url", &edge.admin_url),
        ] {
            if let Some(u) = url {
                if !(u.starts_with("http://") || u.starts_with("https://")) || u.contains('@') {
                    return Err(ConfigError::Invalid(format!(
                        "relay_edge {name} must be an http:// or https:// URL"
                    )));
                }
            }
        }
        if let Some(s) = &edge.secret {
            if s.len() < MIN_ADMIN_SECRET_BYTES {
                return Err(ConfigError::Invalid(format!(
                    "RELAY_ADMIN_HMAC must be at least {MIN_ADMIN_SECRET_BYTES} bytes"
                )));
            }
        }
        if edge.admin_url.is_some() && edge.secret.is_none() {
            return Err(ConfigError::Invalid(
                "relay_edge admin_url requires RELAY_ADMIN_HMAC or RELAY_ADMIN_HMAC_FILE".into(),
            ));
        }
        let stt = &self.stt_settings;
        if let Some(u) = &stt.upstream_url {
            if !(u.starts_with("http://") || u.starts_with("https://")) || u.contains('@') {
                return Err(ConfigError::Invalid(
                    "stt upstream_url must be an http:// or https:// URL without credentials"
                        .into(),
                ));
            }
            if stt.models.is_empty()
                || stt.max_upload_bytes == 0
                || stt.max_concurrency == 0
                || stt.max_per_account == 0
                || stt.timeout_secs == 0
                || stt.daily_seconds < 0
            {
                return Err(ConfigError::Invalid(
                    "stt limits must be positive (daily_seconds: 0 = unlimited) and models non-empty"
                        .into(),
                ));
            }
        }
        let rec = &self.recordings_settings;
        if rec.retention_days < 0 || rec.max_bytes_per_account == 0 {
            return Err(ConfigError::Invalid(
                "recordings retention_days must be >= 0 and max_bytes_per_account > 0".into(),
            ));
        }
        if rec.dir.as_ref().is_some_and(|d| !d.is_absolute()) {
            return Err(ConfigError::Invalid(
                "recordings dir must be an absolute path (or \"off\")".into(),
            ));
        }
        let l = self.relay.limits();
        if l.max_ciphertext_bytes == 0 || l.default_ttl_s == 0 || l.fetch_limit < 1 {
            return Err(ConfigError::Invalid("relay limits must be positive".into()));
        }
        Ok(())
    }
}

/// `"off"` / empty = disabled.
fn recordings_dir(v: &str) -> Option<PathBuf> {
    let v = v.trim();
    (!v.is_empty() && v != "off").then(|| PathBuf::from(v))
}

fn trim_url(u: String) -> String {
    u.trim().trim_end_matches('/').to_string()
}

/// True when the URL's host is `localhost`, `127.0.0.1` or `[::1]`.
fn is_loopback_url(u: &str) -> bool {
    let rest = u
        .strip_prefix("http://")
        .or_else(|| u.strip_prefix("https://"))
        .unwrap_or("");
    let auth = rest.split(['/', '?', '#']).next().unwrap_or("");
    if auth.contains('@') {
        return false;
    }
    let host = match auth.strip_prefix('[') {
        Some(r) => r.split(']').next().unwrap_or(""),
        None => auth.split(':').next().unwrap_or(""),
    };
    matches!(host, "localhost" | "127.0.0.1" | "::1")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let m: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |k| m.get(k).cloned()
    }

    #[test]
    fn default_closed_without_auth() {
        let e = Config::load(env(&[])).unwrap_err();
        assert!(e.to_string().contains("default-closed"));
    }

    #[test]
    fn static_tokens_from_env() {
        let h = whispera_auth::hash_token("t");
        let c = Config::load(env(&[
            ("WHISPERA_STATIC_TOKENS", &format!("me:{h}")),
            ("WHISPERA_LISTEN", "127.0.0.1:9000"),
        ]))
        .unwrap();
        assert_eq!(c.listen.port(), 9000);
        assert!(matches!(c.auth, Some(AuthConfig::Static { .. })));
        assert_eq!(c.mac_unreachable_tick_secs, 60);
    }

    #[test]
    fn mac_unreachable_tick_from_env() {
        let h = whispera_auth::hash_token("t");
        let spec = format!("me:{h}");
        let c = Config::load(env(&[
            ("WHISPERA_STATIC_TOKENS", &spec),
            ("WHISPERA_MAC_UNREACHABLE_TICK_SECS", "5"),
        ]))
        .unwrap();
        assert_eq!(c.mac_unreachable_tick_secs, 5);
        let e = Config::load(env(&[
            ("WHISPERA_STATIC_TOKENS", &spec),
            ("WHISPERA_MAC_UNREACHABLE_TICK_SECS", "soon"),
        ]))
        .unwrap_err();
        assert!(e.to_string().contains("WHISPERA_MAC_UNREACHABLE_TICK_SECS"));
    }

    #[test]
    fn oidc_from_env_and_conflict() {
        let c = Config::load(env(&[
            ("WHISPERA_OIDC_ISSUER", "https://x.clerk.accounts.dev"),
            ("WHISPERA_OIDC_AUTHORIZED_PARTIES", "https://a, https://b"),
            ("WHISPERA_OIDC_ALLOWED_ALGS", "ES384,RS256"),
        ]))
        .unwrap();
        match c.auth {
            Some(AuthConfig::Oidc(o)) => {
                assert_eq!(o.authorized_parties.len(), 2);
                assert_eq!(o.allowed_algs.len(), 2);
            }
            _ => panic!(),
        }
        assert!(Config::load(env(&[
            ("WHISPERA_OIDC_ISSUER", "https://x"),
            ("WHISPERA_STATIC_TOKENS", "a:b"),
        ]))
        .is_err());
    }

    #[test]
    fn toml_file() {
        let c = Config::from_toml(
            r#"
            listen = "127.0.0.1:8081"
            database_url = "postgres://u@h/db"
            [auth]
            mode = "oidc"
            issuer = "https://auth.example.com"
            audiences = ["whispera"]
            [rate_limit]
            per_second = 5
            burst = 10
            [relay]
            max_ttl_s = 60
            [apns]
            key_path = "/run/secrets/apns.p8"
            key_id = "K"
            team_id = "T"
            topic = "com.example.app"
            "#,
        )
        .unwrap();
        c.validate().unwrap();
        assert_eq!(c.relay.limits().max_ttl_s, 60);
        assert_eq!(c.rate_limit.burst, 10);
        assert!(c.apns.is_some());
        assert!(!c.apns_endpoints.is_custom());
        assert!(Config::from_toml("bogus = 1").is_err());
    }

    #[test]
    fn relay_edge_off_by_default() {
        let h = whispera_auth::hash_token("t");
        let c = Config::load(env(&[("WHISPERA_STATIC_TOKENS", &format!("me:{h}"))])).unwrap();
        assert_eq!(c.relay_edge_settings, EdgeSettings::default());
    }

    #[test]
    fn relay_edge_from_toml_and_env() {
        let h = whispera_auth::hash_token("t");
        let tokens = format!("me:{h}");
        let secret = "s".repeat(MIN_ADMIN_SECRET_BYTES);
        let mut c = Config::from_toml(
            r#"
            [auth]
            mode = "static"
            tokens = []
            [relay_edge]
            public_url = "https://relay.example.com/"
            "#,
        )
        .unwrap();
        c.apply_env(&env(&[])).unwrap();
        c.validate().unwrap();
        assert_eq!(
            c.relay_edge_settings.public_url.as_deref(),
            Some("https://relay.example.com")
        );
        assert!(c.relay_edge_settings.secret.is_none());

        let c = Config::load(env(&[
            ("WHISPERA_STATIC_TOKENS", &tokens),
            (
                "WHISPERA_RELAY_EDGE_PUBLIC_URL",
                "https://relay.example.com",
            ),
            (
                "WHISPERA_RELAY_EDGE_ADMIN_URL",
                "https://relay.example.com/",
            ),
            ("RELAY_ADMIN_HMAC", &secret),
        ]))
        .unwrap();
        let e = &c.relay_edge_settings;
        assert_eq!(e.admin_url.as_deref(), Some("https://relay.example.com"));
        assert!(e.webhook_enabled());
        assert!(
            !format!("{c:?}").contains(&secret),
            "Debug must redact the secret"
        );

        let err = |pairs: &[(&str, &str)]| {
            let mut all = vec![("WHISPERA_STATIC_TOKENS", tokens.as_str())];
            all.extend_from_slice(pairs);
            let e = Config::load(env(&all)).unwrap_err().to_string();
            assert!(!e.contains(&secret), "{e}");
            e
        };
        assert!(
            err(&[("WHISPERA_RELAY_EDGE_ADMIN_URL", "https://r.example")]).contains("requires")
        );
        assert!(err(&[("RELAY_ADMIN_HMAC", "short")]).contains("at least"));
        assert!(err(&[("WHISPERA_RELAY_EDGE_PUBLIC_URL", "ftp://x")]).contains("public_url"));
        assert!(err(&[
            ("RELAY_ADMIN_HMAC", &secret),
            ("RELAY_ADMIN_HMAC_FILE", "/x")
        ])
        .contains("only one"));

        let dir = tempfile_dir("edge");
        let path = dir.join("hmac");
        std::fs::write(&path, format!("{secret}\n")).unwrap();
        let c = Config::load(env(&[
            ("WHISPERA_STATIC_TOKENS", &tokens),
            ("RELAY_ADMIN_HMAC_FILE", path.to_str().unwrap()),
        ]))
        .unwrap();
        assert_eq!(
            c.relay_edge_settings.secret,
            Some(AdminSecret::new(secret.as_bytes()))
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn host_owners_default_closed_toml_and_env() {
        let h = whispera_auth::hash_token("t");
        let tokens = format!("me:{h}");
        let c = Config::load(env(&[("WHISPERA_STATIC_TOKENS", &tokens)])).unwrap();
        assert!(c.host_owners.is_empty());

        let c = Config::from_toml(
            r#"
            [hosts]
            owners = ["static|me", "https://x.clerk.accounts.dev|user_2abc"]
            "#,
        )
        .unwrap();
        assert_eq!(c.host_owners.len(), 2);
        assert!(c.host_owners.contains("static", "me"));
        assert!(Config::from_toml("[hosts]\nowners = [\"nobar\"]").is_err());

        let c = Config::load(env(&[
            ("WHISPERA_STATIC_TOKENS", &tokens),
            ("WHISPERA_HOST_OWNERS", "static|me, static|you"),
        ]))
        .unwrap();
        assert!(c.host_owners.contains("static", "you"));
        assert_eq!(c.host_owners.len(), 2);
        let e = Config::load(env(&[
            ("WHISPERA_STATIC_TOKENS", &tokens),
            ("WHISPERA_HOST_OWNERS", "me"),
        ]))
        .unwrap_err();
        assert!(e.to_string().contains("WHISPERA_HOST_OWNERS"), "{e}");
    }

    #[test]
    fn stt_off_by_default_and_from_env() {
        let h = whispera_auth::hash_token("t");
        let tokens = format!("me:{h}");
        let c = Config::load(env(&[("WHISPERA_STATIC_TOKENS", &tokens)])).unwrap();
        assert!(c.stt_settings.upstream_url.is_none());
        assert!(c.stt_settings.accounts.is_empty());
        assert_eq!(c.stt_settings.max_upload_bytes, 25 * 1024 * 1024);
        assert_eq!(c.stt_settings.max_concurrency, 4);
        assert_eq!(c.stt_settings.max_per_account, 2);

        let c = Config::load(env(&[
            ("WHISPERA_STATIC_TOKENS", &tokens),
            ("WHISPERA_STT_UPSTREAM_URL", "http://10.0.0.5:8000/v1/"),
            ("WHISPERA_STT_ACCOUNTS", "static|me"),
            ("WHISPERA_STT_MODELS", "a, b"),
            ("WHISPERA_STT_MAX_UPLOAD_BYTES", "1000"),
            ("WHISPERA_STT_DAILY_SECONDS", "60"),
        ]))
        .unwrap();
        let s = &c.stt_settings;
        assert_eq!(s.upstream_url.as_deref(), Some("http://10.0.0.5:8000/v1"));
        assert!(s.accounts.contains("static", "me"));
        assert_eq!(s.models, vec!["a".to_string(), "b".to_string()]);
        assert_eq!(s.max_upload_bytes, 1000);
        assert_eq!(s.daily_seconds, 60);

        let c = Config::from_toml(
            r#"
            [stt]
            upstream_url = "http://stt:8000/v1"
            accounts = ["static|me"]
            max_concurrency = 8
            "#,
        )
        .unwrap();
        assert_eq!(c.stt_settings.max_concurrency, 8);
        assert!(c.stt_settings.accounts.contains("static", "me"));

        for (k, v) in [
            ("WHISPERA_STT_UPSTREAM_URL", "ftp://x"),
            ("WHISPERA_STT_ACCOUNTS", "me"),
            ("WHISPERA_STT_MAX_CONCURRENCY", "many"),
        ] {
            let e = Config::load(env(&[
                ("WHISPERA_STATIC_TOKENS", &tokens),
                ("WHISPERA_STT_UPSTREAM_URL", "http://stt:8000/v1"),
                (k, v),
            ]))
            .unwrap_err();
            assert!(e.to_string().to_lowercase().contains("stt"), "{k}: {e}");
        }
    }

    #[test]
    fn recordings_config() {
        let h = whispera_auth::hash_token("t");
        let tokens = format!("me:{h}");
        let c = Config::load(env(&[("WHISPERA_STATIC_TOKENS", &tokens)])).unwrap();
        let r = &c.recordings_settings;
        assert_eq!(r.dir.as_deref(), Some(std::path::Path::new(DEFAULT_DIR)));
        assert_eq!(r.retention_days, 30);
        assert_eq!(r.max_bytes_per_account, 2 * 1024 * 1024 * 1024);
        let c = Config::load(env(&[
            ("WHISPERA_STATIC_TOKENS", &tokens),
            ("WHISPERA_RECORDINGS_DIR", "off"),
        ]))
        .unwrap();
        assert!(c.recordings_settings.dir.is_none());
        let c = Config::load(env(&[
            ("WHISPERA_STATIC_TOKENS", &tokens),
            ("WHISPERA_RECORDINGS_DIR", "/srv/rec"),
            ("WHISPERA_RECORDINGS_RETENTION_DAYS", "7"),
            ("WHISPERA_RECORDINGS_MAX_BYTES", "1000"),
        ]))
        .unwrap();
        let r = &c.recordings_settings;
        assert_eq!(r.dir.as_deref(), Some(std::path::Path::new("/srv/rec")));
        assert_eq!((r.retention_days, r.max_bytes_per_account), (7, 1000));
        for (k, v) in [
            ("WHISPERA_RECORDINGS_DIR", "relative/dir"),
            ("WHISPERA_RECORDINGS_RETENTION_DAYS", "-1"),
            ("WHISPERA_RECORDINGS_MAX_BYTES", "lots"),
        ] {
            let e = Config::load(env(&[("WHISPERA_STATIC_TOKENS", &tokens), (k, v)])).unwrap_err();
            assert!(
                e.to_string().to_lowercase().contains("recordings"),
                "{k}: {e}"
            );
        }
    }

    fn tempfile_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("whispera-cfg-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn apns_mock_switch() {
        let dir = std::env::temp_dir().join(format!("whispera-cfg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("c.toml");
        std::fs::write(
            &path,
            r#"
            [auth]
            mode = "static"
            tokens = []
            [apns]
            key_path = "/k.p8"
            key_id = "K"
            team_id = "T"
            topic = "t"
            sandbox_url = "http://127.0.0.1:18082"
            "#,
        )
        .unwrap();
        let p = path.to_str().unwrap();
        let h = whispera_auth::hash_token("t");
        let tokens = format!("me:{h}");
        let c = Config::load(env(&[
            ("WHISPERA_CONFIG", p),
            ("WHISPERA_STATIC_TOKENS", &tokens),
        ]))
        .unwrap();
        assert_eq!(
            c.apns_endpoints,
            ApnsEndpoints {
                sandbox_url: Some("http://127.0.0.1:18082".into()),
                production_url: None
            }
        );
        let c = Config::load(env(&[
            ("WHISPERA_CONFIG", p),
            ("WHISPERA_STATIC_TOKENS", &tokens),
            ("APNS_SANDBOX_URL", "http://127.0.0.1:9"),
            ("APNS_PRODUCTION_URL", "http://127.0.0.1:10/production"),
        ]))
        .unwrap();
        assert_eq!(
            c.apns_endpoints.sandbox_url.as_deref(),
            Some("http://127.0.0.1:9")
        );
        assert_eq!(
            c.apns_endpoints.production_url.as_deref(),
            Some("http://127.0.0.1:10/production")
        );
        let e = Config::load(env(&[
            ("WHISPERA_STATIC_TOKENS", &tokens),
            ("APNS_SANDBOX_URL", "ftp://x"),
        ]))
        .unwrap_err();
        assert!(e.to_string().contains("sandbox_url"));
        // L14: overrides must be loopback.
        for bad in [
            "http://evil.example",
            "https://api.push.apple.com.evil.example",
            "http://10.0.0.5:8080",
            "http://127.0.0.1@evil.example",
            "http://localhost.evil.example",
        ] {
            let e = Config::load(env(&[
                ("WHISPERA_STATIC_TOKENS", &tokens),
                ("APNS_PRODUCTION_URL", bad),
            ]))
            .unwrap_err();
            assert!(e.to_string().contains("loopback"), "{bad}: {e}");
        }
        for ok in ["http://localhost:1", "http://[::1]:2/x", "http://127.0.0.1"] {
            Config::load(env(&[
                ("WHISPERA_STATIC_TOKENS", &tokens),
                ("APNS_SANDBOX_URL", ok),
            ]))
            .unwrap_or_else(|e| panic!("{ok}: {e}"));
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
