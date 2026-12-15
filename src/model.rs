//! Core data types: proxy identity, pool state, request/response shapes.

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::str::FromStr;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use url::Url;

use crate::error::{Error, Result};

/// Unix seconds, saturating at zero for clocks before the epoch.
pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Transport a proxy speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProxyScheme {
    /// Plain HTTP proxy, absolute-form requests and `CONNECT`.
    Http,
    /// TLS to the proxy itself, then the same semantics as [`ProxyScheme::Http`].
    Https,
    /// SOCKS5, including username/password authentication.
    Socks5,
}

impl ProxyScheme {
    /// Wire form used in proxy URLs.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Https => "https",
            Self::Socks5 => "socks5",
        }
    }

    /// Port used when a list entry omits one.
    pub fn default_port(self) -> u16 {
        match self {
            Self::Http => 8080,
            Self::Https => 443,
            Self::Socks5 => 1080,
        }
    }
}

impl fmt::Display for ProxyScheme {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ProxyScheme {
    type Err = ();

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        match value.to_ascii_lowercase().as_str() {
            "http" | "https-proxy" => Ok(Self::Http),
            "https" => Ok(Self::Https),
            "socks5" | "socks5h" | "socks" => Ok(Self::Socks5),
            _ => Err(()),
        }
    }
}

/// A single candidate proxy, before it is assigned a pool id.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ProxySpec {
    /// Transport.
    pub scheme: ProxyScheme,
    /// Hostname or literal IP.
    pub host: String,
    /// TCP port.
    pub port: u16,
    /// Optional proxy username.
    pub username: Option<String>,
    /// Optional proxy password.
    pub password: Option<String>,
    /// List URL or `manual` for operator-supplied entries.
    pub source: String,
}

impl ProxySpec {
    /// Build a spec, rejecting unusable hosts and ports.
    pub fn new(
        scheme: ProxyScheme,
        host: impl Into<String>,
        port: u16,
        source: impl Into<String>,
    ) -> Result<Self> {
        let host = host.into();
        if host.is_empty() || host.len() > 253 {
            return Err(Error::InvalidUrl(format!("bad proxy host {host:?}")));
        }
        if port == 0 {
            return Err(Error::InvalidUrl("proxy port 0".to_string()));
        }
        if is_blocked_host(&host) {
            return Err(Error::BlockedTarget(host));
        }
        Ok(Self {
            scheme,
            host,
            port,
            username: None,
            password: None,
            source: source.into(),
        })
    }

    /// `host:port`, the form `CONNECT` and SOCKS5 want.
    pub fn authority(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    /// Full proxy URL including credentials, for `reqwest::Proxy`.
    pub fn url(&self) -> String {
        let mut out = String::with_capacity(64);
        out.push_str(self.scheme.as_str());
        out.push_str("://");
        if let Some(user) = &self.username {
            out.push_str(&percent_encode(user));
            if let Some(pass) = &self.password {
                out.push(':');
                out.push_str(&percent_encode(pass));
            }
            out.push('@');
        }
        out.push_str(&self.authority());
        out
    }

    /// Proxy URL with credentials removed, safe to log and return over HTTP.
    pub fn redacted_url(&self) -> String {
        format!("{}://{}", self.scheme.as_str(), self.authority())
    }

    /// Dedupe key: scheme, host, port and credentials.
    pub fn key(&self) -> String {
        let mut out = self.redacted_url();
        if let Some(user) = &self.username {
            out.push('|');
            out.push_str(user);
            if let Some(pass) = &self.password {
                out.push(':');
                out.push_str(pass);
            }
        }
        out
    }

    /// True when the host is a literal IP that is not publicly routable.
    pub fn is_private_target(&self) -> bool {
        match self.host.parse::<IpAddr>() {
            Ok(ip) => !is_public_ip(ip),
            Err(_) => is_blocked_host(&self.host),
        }
    }
}

/// Percent-encode the characters that would break a URL authority.
fn percent_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// Hosts that must never be dialed, by name.
pub fn is_blocked_host(host: &str) -> bool {
    let lowered = host.trim().to_ascii_lowercase();
    if lowered.is_empty() {
        return true;
    }
    if lowered == "localhost" || lowered.ends_with(".localhost") || lowered.ends_with(".local") {
        return true;
    }
    if lowered.ends_with(".internal") {
        return true;
    }
    false
}

/// Public-routability check for a literal IP.
pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_v4(v4),
        IpAddr::V6(v6) => is_public_v6(v6),
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _d] = ip.octets();
    // 0.0.0.0/8 "this network".
    if a == 0 {
        return false;
    }
    // 10.0.0.0/8.
    if a == 10 {
        return false;
    }
    // 100.64.0.0/10 CGNAT.
    if a == 100 && (64..128).contains(&b) {
        return false;
    }
    // 127.0.0.0/8 loopback.
    if a == 127 {
        return false;
    }
    // 169.254.0.0/16 link local.
    if a == 169 && b == 254 {
        return false;
    }
    // 172.16.0.0/12.
    if a == 172 && (16..32).contains(&b) {
        return false;
    }
    // 192.0.0.0/24 IETF protocol assignments.
    if a == 192 && b == 0 && c == 0 {
        return false;
    }
    // 192.0.2.0/24 documentation.
    if a == 192 && b == 0 && c == 2 {
        return false;
    }
    // 192.168.0.0/16.
    if a == 192 && b == 168 {
        return false;
    }
    // 198.18.0.0/15 benchmarking.
    if a == 198 && (b == 18 || b == 19) {
        return false;
    }
    // 198.51.100.0/24 documentation.
    if a == 198 && b == 51 && c == 100 {
        return false;
    }
    // 203.0.113.0/24 documentation.
    if a == 203 && b == 0 && c == 113 {
        return false;
    }
    // 224.0.0.0/4 multicast and 240.0.0.0/4 reserved.
    if a >= 224 {
        return false;
    }
    true
}

fn is_public_v6(ip: Ipv6Addr) -> bool {
    if ip.is_unspecified() || ip.is_loopback() {
        return false;
    }
    let segments = ip.segments();
    // IPv4-mapped: judge the embedded address.
    if segments[0] == 0
        && segments[1] == 0
        && segments[2] == 0
        && segments[3] == 0
        && segments[4] == 0
        && segments[5] == 0xffff
    {
        let [a, b] = [segments[6], segments[7]];
        let v4 = Ipv4Addr::new(
            (a >> 8) as u8,
            (a & 0xff) as u8,
            (b >> 8) as u8,
            (b & 0xff) as u8,
        );
        return is_public_v4(v4);
    }
    // fc00::/7 unique local.
    if segments[0] & 0xfe00 == 0xfc00 {
        return false;
    }
    // fe80::/10 link local.
    if segments[0] & 0xffc0 == 0xfe80 {
        return false;
    }
    // ff00::/8 multicast.
    if segments[0] & 0xff00 == 0xff00 {
        return false;
    }
    // 2001:db8::/32 documentation.
    if segments[0] == 0x2001 && segments[1] == 0x0db8 {
        return false;
    }
    true
}

/// Lifecycle state of a pool entry, derived from its counters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProxyState {
    /// Never validated.
    Untested,
    /// At least one success and no active cooldown.
    Healthy,
    /// Temporarily excluded after a failure.
    Cooling,
    /// Exceeded the failure budget.
    Disabled,
}

impl ProxyState {
    /// Whether traffic may be routed through the entry.
    pub fn is_eligible(self) -> bool {
        matches!(self, Self::Untested | Self::Healthy)
    }
}

impl fmt::Display for ProxyState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Untested => "untested",
            Self::Healthy => "healthy",
            Self::Cooling => "cooling",
            Self::Disabled => "disabled",
        })
    }
}

impl FromStr for ProxyState {
    type Err = ();

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        match value.to_ascii_lowercase().as_str() {
            "untested" => Ok(Self::Untested),
            "healthy" | "ok" => Ok(Self::Healthy),
            "cooling" | "cooldown" => Ok(Self::Cooling),
            "disabled" | "dead" => Ok(Self::Disabled),
            _ => Err(()),
        }
    }
}

/// Selection policy for the pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Strategy {
    /// Rotate through eligible entries in insertion order.
    RoundRobin,
    /// Pick the lowest measured latency.
    LeastLatency,
    /// Pick uniformly at random.
    Random,
    /// Pick deterministically from a caller key, so a key sticks to a proxy.
    Sticky,
}

impl Default for Strategy {
    fn default() -> Self {
        Self::RoundRobin
    }
}

impl FromStr for Strategy {
    type Err = ();

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        match value.to_ascii_lowercase().replace('-', "_").as_str() {
            "round_robin" | "roundrobin" | "rr" => Ok(Self::RoundRobin),
            "least_latency" | "latency" | "fastest" => Ok(Self::LeastLatency),
            "random" => Ok(Self::Random),
            "sticky" => Ok(Self::Sticky),
            _ => Err(()),
        }
    }
}

/// A fetch the gateway performs on behalf of a caller.
#[derive(Debug, Clone)]
pub struct FetchRequest {
    /// Absolute target URL.
    pub url: String,
    /// HTTP method, upper case.
    pub method: String,
    /// Extra request headers, hop-by-hop headers are dropped.
    pub headers: Vec<(String, String)>,
    /// Optional request body.
    pub body: Option<Vec<u8>>,
    /// Per-call retry budget; falls back to configuration.
    pub retries: Option<u32>,
    /// Selection strategy; falls back to configuration.
    pub strategy: Option<Strategy>,
    /// Caller key used by [`Strategy::Sticky`].
    pub sticky_key: Option<String>,
    /// Skip the response cache for this call.
    pub no_cache: bool,
}

impl FetchRequest {
    /// Minimal GET request.
    pub fn get(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            method: "GET".to_string(),
            headers: Vec::new(),
            body: None,
            retries: None,
            strategy: None,
            sticky_key: None,
            no_cache: false,
        }
    }

    /// Validate scheme, host and method before any socket work.
    pub fn validate(&self) -> Result<Url> {
        let parsed = Url::parse(&self.url)
            .map_err(|err| Error::InvalidUrl(format!("{}: {err}", self.url)))?;
        match parsed.scheme() {
            "http" | "https" => {}
            other => {
                return Err(Error::InvalidUrl(format!(
                    "scheme {other:?} is not fetchable"
                )))
            }
        }
        let host = parsed
            .host_str()
            .ok_or_else(|| Error::InvalidUrl("missing host".to_string()))?;
        match host.parse::<IpAddr>() {
            Ok(ip) => {
                if !is_public_ip(ip) {
                    return Err(Error::BlockedTarget(host.to_string()));
                }
            }
            Err(_) => {
                if is_blocked_host(host) {
                    return Err(Error::BlockedTarget(host.to_string()));
                }
            }
        }
        match self.method.to_ascii_uppercase().as_str() {
            "GET" | "HEAD" | "POST" | "PUT" | "PATCH" | "DELETE" | "OPTIONS" => {}
            other => return Err(Error::InvalidUrl(format!("method {other:?} not allowed"))),
        }
        Ok(parsed)
    }
}

/// Result of a successful fetch.
#[derive(Debug, Clone)]
pub struct FetchOutcome {
    /// Upstream status code.
    pub status: u16,
    /// Response headers, hop-by-hop removed.
    pub headers: Vec<(String, String)>,
    /// Response body, already capped.
    pub body: Vec<u8>,
    /// Proxy URL used, `None` when the direct path served the request.
    pub proxy: Option<String>,
    /// Number of proxy attempts made.
    pub attempts: u32,
    /// Wall-clock time spent, in milliseconds.
    pub elapsed_ms: u64,
    /// True when the response came from the local cache.
    pub cache_hit: bool,
}
