//! Error type shared by every module.

/// Every failure the gateway can produce.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A caller supplied a URL that could not be parsed or used.
    #[error("invalid url: {0}")]
    InvalidUrl(String),

    /// A caller supplied a URL that resolves to a non-public destination.
    #[error("blocked target: {0}")]
    BlockedTarget(String),

    /// The pool had no proxy eligible for traffic and direct fallback is off.
    #[error("no proxy available")]
    NoProxy,

    /// The upstream request failed after every attempt.
    #[error("upstream failed: {0}")]
    Upstream(String),

    /// The response body exceeded the configured cap.
    #[error("response body exceeds {0} bytes")]
    BodyTooLarge(usize),

    /// A configuration value was missing or out of range.
    #[error("config error: {0}")]
    Config(String),

    /// Filesystem or socket failure.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    /// Serialization failure.
    #[error("serialization error: {0}")]
    Serde(#[from] serde_json::Error),

    /// TOML parsing failure.
    #[error("toml error: {0}")]
    Toml(#[from] toml::de::Error),
}

impl Error {
    /// Short machine-readable tag used in JSON error bodies.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::InvalidUrl(_) => "invalid_url",
            Self::BlockedTarget(_) => "blocked_target",
            Self::NoProxy => "no_proxy",
            Self::Upstream(_) => "upstream_failed",
            Self::BodyTooLarge(_) => "body_too_large",
            Self::Config(_) => "config_error",
            Self::Io(_) => "io_error",
            Self::Serde(_) => "serialization_error",
            Self::Toml(_) => "toml_error",
        }
    }

    /// HTTP status that best describes the failure.
    pub fn status(&self) -> u16 {
        match self {
            Self::InvalidUrl(_) | Self::BlockedTarget(_) => 400,
            Self::NoProxy => 503,
            Self::Upstream(_) | Self::BodyTooLarge(_) => 502,
            Self::Config(_) | Self::Io(_) | Self::Serde(_) | Self::Toml(_) => 500,
        }
    }
}

/// Convenience alias used across the crate.
pub type Result<T> = std::result::Result<T, Error>;

impl From<reqwest::Error> for Error {
    fn from(value: reqwest::Error) -> Self {
        Self::Upstream(value.to_string())
    }
}

/// Compact rendering of per-attempt failure strings.
pub fn join_failures(failures: &[String]) -> String {
    if failures.is_empty() {
        return "no attempt recorded".to_string();
    }
    failures.join(" | ")
}
