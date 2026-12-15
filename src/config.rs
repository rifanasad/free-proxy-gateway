//! Configuration: TOML file, environment overrides, validation.

use std::net::SocketAddr;
use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

/// Root configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Listener and access control.
    pub server: ServerConfig,
    /// Proxy pool behaviour.
    pub pool: PoolConfig,
    /// Outbound fetch behaviour.
    pub fetch: FetchConfig,
    /// Response cache.
    pub cache: CacheConfig,
    /// `tracing` filter directive, e.g. `info,free_proxy_gateway=debug`.
    pub log: String,
}

/// HTTP API listener settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    /// Address for the JSON API. Loopback by default.
    pub bind: SocketAddr,
    /// Address for the HTTP `CONNECT` forward proxy. `None` disables it.
    pub connect_bind: Option<SocketAddr>,
    /// Bearer token required by mutating endpoints. `None` leaves them open,
    /// which is only sane on loopback.
    pub admin_token: Option<String>,
    /// Hard cap on a single API request body.
    pub max_request_bytes: usize,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            bind: SocketAddr::from(([127, 0, 0, 1], 8787)),
            connect_bind: Some(SocketAddr::from(([127, 0, 0, 1], 8788))),
            admin_token: None,
            max_request_bytes: 1024 * 1024,
        }
    }
}

/// Pool discovery and health settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PoolConfig {
    /// Proxy list URLs fetched on every refresh.
    pub sources: Vec<String>,
    /// Seconds between background refreshes. Zero disables the loop.
    pub refresh_interval_secs: u64,
    /// Upper bound on tracked proxies.
    pub max_proxies: usize,
    /// Parallel probes during validation.
    pub validate_concurrency: usize,
    /// Probes per refresh pass.
    pub validate_batch: usize,
    /// Per-probe timeout.
    pub validate_timeout_ms: u64,
    /// Endpoint used to prove a proxy actually carries traffic.
    pub judge_url: String,
    /// Healthy entries required before `/readyz` reports ready.
    pub min_pool_size: usize,
    /// Base cooldown after the first failure; doubles per consecutive failure.
    pub cooldown_secs: u64,
    /// Consecutive failures tolerated before an entry is disabled.
    pub max_failures: u32,
}

impl Default for PoolConfig {
    fn default() -> Self {
        Self {
            sources: default_sources(),
            refresh_interval_secs: 900,
            max_proxies: 5000,
            validate_concurrency: 64,
            validate_batch: 400,
            validate_timeout_ms: 4000,
            judge_url: "http://api.ipify.org".to_string(),
            min_pool_size: 1,
            cooldown_secs: 120,
            max_failures: 4,
        }
    }
}

/// Default public lists. All are plain text, one proxy per line.
pub fn default_sources() -> Vec<String> {
    vec![
        "https://raw.githubusercontent.com/TheSpeedX/PROXY-List/master/http.txt".to_string(),
        "https://raw.githubusercontent.com/TheSpeedX/PROXY-List/master/socks5.txt".to_string(),
        "https://raw.githubusercontent.com/monosans/proxy-list/main/proxies/http.txt".to_string(),
        "https://raw.githubusercontent.com/proxifly/free-proxy-list/main/proxies/all/data.txt"
            .to_string(),
    ]
}

/// Outbound fetch behaviour.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct FetchConfig {
    /// Total request timeout.
    pub timeout_ms: u64,
    /// TCP connect timeout.
    pub connect_timeout_ms: u64,
    /// Default retry budget on top of the first attempt.
    pub retries: u32,
    /// Response body cap.
    pub max_body_bytes: usize,
    /// User agent sent upstream.
    pub user_agent: String,
    /// Fall back to a direct connection when every proxy fails.
    pub allow_direct: bool,
    /// Redirect hops followed upstream.
    pub max_redirects: usize,
}

impl Default for FetchConfig {
    fn default() -> Self {
        Self {
            timeout_ms: 15_000,
            connect_timeout_ms: 5_000,
            retries: 3,
            max_body_bytes: 4 * 1024 * 1024,
            user_agent: format!("free-proxy-gateway/{}", env!("CARGO_PKG_VERSION")),
            allow_direct: true,
            max_redirects: 5,
        }
    }
}

/// Response cache settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CacheConfig {
    /// Enable the in-memory GET cache.
    pub enabled: bool,
    /// Entry lifetime.
    pub ttl_secs: u64,
    /// Maximum stored entries.
    pub max_entries: usize,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            ttl_secs: 30,
            max_entries: 512,
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            server: ServerConfig::default(),
            pool: PoolConfig::default(),
            fetch: FetchConfig::default(),
            cache: CacheConfig::default(),
            log: "info".to_string(),
        }
    }
}

impl Config {
    /// Load a TOML file, then apply environment overrides.
    ///
    /// A missing file is not an error: defaults are complete, so the binary
    /// starts with zero configuration.
    pub fn load(path: Option<&Path>) -> Result<Self> {
        let mut config = match path {
            Some(path) if path.exists() => {
                let text = std::fs::read_to_string(path)?;
                toml::from_str(&text)?
            }
            Some(path) => {
                return Err(Error::Config(format!(
                    "config file not found: {}",
                    path.display()
                )))
            }
            None => Self::default(),
        };
        config.apply_env()?;
        config.validate()?;
        Ok(config)
    }

    /// Environment overrides. Every key is optional.
    pub fn apply_env(&mut self) -> Result<()> {
        if let Some(value) = env("FPG_BIND") {
            self.server.bind = parse_addr("FPG_BIND", &value)?;
        }
        if let Some(value) = env("FPG_CONNECT_BIND") {
            self.server.connect_bind = if value.eq_ignore_ascii_case("off") {
                None
            } else {
                Some(parse_addr("FPG_CONNECT_BIND", &value)?)
            };
        }
        if let Some(value) = env("FPG_ADMIN_TOKEN") {
            self.server.admin_token = if value.is_empty() { None } else { Some(value) };
        }
        if let Some(value) = env("FPG_SOURCES") {
            let sources: Vec<String> = value
                .split(',')
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(str::to_string)
                .collect();
            if sources.is_empty() {
                return Err(Error::Config("FPG_SOURCES is empty".to_string()));
            }
            self.pool.sources = sources;
        }
        if let Some(value) = env("FPG_REFRESH_SECS") {
            self.pool.refresh_interval_secs = parse_num("FPG_REFRESH_SECS", &value)?;
        }
        if let Some(value) = env("FPG_JUDGE_URL") {
            self.pool.judge_url = value;
        }
        if let Some(value) = env("FPG_MIN_POOL_SIZE") {
            self.pool.min_pool_size = parse_num("FPG_MIN_POOL_SIZE", &value)?;
        }
        if let Some(value) = env("FPG_MAX_PROXIES") {
            self.pool.max_proxies = parse_num("FPG_MAX_PROXIES", &value)?;
        }
        if let Some(value) = env("FPG_RETRIES") {
            self.fetch.retries = parse_num("FPG_RETRIES", &value)?;
        }
        if let Some(value) = env("FPG_TIMEOUT_MS") {
            self.fetch.timeout_ms = parse_num("FPG_TIMEOUT_MS", &value)?;
        }
        if let Some(value) = env("FPG_MAX_BODY_BYTES") {
            self.fetch.max_body_bytes = parse_num("FPG_MAX_BODY_BYTES", &value)?;
        }
        if let Some(value) = env("FPG_ALLOW_DIRECT") {
            self.fetch.allow_direct = parse_bool("FPG_ALLOW_DIRECT", &value)?;
        }
        if let Some(value) = env("FPG_CACHE_ENABLED") {
            self.cache.enabled = parse_bool("FPG_CACHE_ENABLED", &value)?;
        }
        if let Some(value) = env("FPG_CACHE_TTL_SECS") {
            self.cache.ttl_secs = parse_num("FPG_CACHE_TTL_SECS", &value)?;
        }
        if let Some(value) = env("FPG_LOG") {
            self.log = value;
        }
        Ok(())
    }

    /// Reject values that would break the service at runtime.
    pub fn validate(&self) -> Result<()> {
        if self.pool.max_proxies == 0 {
            return Err(Error::Config("pool.max_proxies must be > 0".to_string()));
        }
        if self.pool.validate_concurrency == 0 {
            return Err(Error::Config(
                "pool.validate_concurrency must be > 0".to_string(),
            ));
        }
        if self.pool.validate_batch == 0 {
            return Err(Error::Config("pool.validate_batch must be > 0".to_string()));
        }
        if self.pool.validate_timeout_ms < 100 {
            return Err(Error::Config(
                "pool.validate_timeout_ms must be >= 100".to_string(),
            ));
        }
        if self.fetch.timeout_ms < 100 {
            return Err(Error::Config("fetch.timeout_ms must be >= 100".to_string()));
        }
        if self.fetch.max_body_bytes < 1024 {
            return Err(Error::Config(
                "fetch.max_body_bytes must be >= 1024".to_string(),
            ));
        }
        if self.fetch.retries > 16 {
            return Err(Error::Config("fetch.retries must be <= 16".to_string()));
        }
        if self.cache.max_entries == 0 && self.cache.enabled {
            return Err(Error::Config(
                "cache.max_entries must be > 0 when the cache is enabled".to_string(),
            ));
        }
        let judge = url::Url::parse(&self.pool.judge_url)
            .map_err(|err| Error::Config(format!("pool.judge_url: {err}")))?;
        if !matches!(judge.scheme(), "http" | "https") {
            return Err(Error::Config(
                "pool.judge_url must be http or https".to_string(),
            ));
        }
        if self.pool.sources.is_empty() && self.pool.refresh_interval_secs > 0 {
            return Err(Error::Config(
                "pool.sources is empty but refresh is enabled".to_string(),
            ));
        }
        Ok(())
    }

    /// Total request timeout as a `Duration`.
    pub fn fetch_timeout(&self) -> Duration {
        Duration::from_millis(self.fetch.timeout_ms)
    }

    /// Connect timeout as a `Duration`.
    pub fn connect_timeout(&self) -> Duration {
        Duration::from_millis(self.fetch.connect_timeout_ms)
    }

    /// Validation timeout as a `Duration`.
    pub fn validate_timeout(&self) -> Duration {
        Duration::from_millis(self.pool.validate_timeout_ms)
    }

    /// Cooldown base as a `Duration`.
    pub fn cooldown(&self) -> Duration {
        Duration::from_secs(self.pool.cooldown_secs)
    }

    /// Cache TTL as a `Duration`.
    pub fn cache_ttl(&self) -> Duration {
        Duration::from_secs(self.cache.ttl_secs)
    }

    /// Render the effective configuration as TOML.
    pub fn to_toml(&self) -> String {
        toml::to_string_pretty(self).unwrap_or_else(|err| format!("# render failed: {err}\n"))
    }
}

fn env(key: &str) -> Option<String> {
    match std::env::var(key) {
        Ok(value) => Some(value),
        Err(_) => None,
    }
}

fn parse_addr(key: &str, value: &str) -> Result<SocketAddr> {
    value
        .parse()
        .map_err(|_| Error::Config(format!("{key}={value:?} is not a socket address")))
}

fn parse_num<T>(key: &str, value: &str) -> Result<T>
where
    T: std::str::FromStr,
{
    value
        .trim()
        .parse()
        .map_err(|_| Error::Config(format!("{key}={value:?} is not a number")))
}

fn parse_bool(key: &str, value: &str) -> Result<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        other => Err(Error::Config(format!("{key}={other:?} is not a boolean"))),
    }
}
