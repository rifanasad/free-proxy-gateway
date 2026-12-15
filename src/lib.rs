//! Free proxy gateway.
//!
//! A self-contained service that harvests free proxy lists, validates every
//! candidate against a judge endpoint, keeps a scored pool, and exposes that
//! pool to callers in three shapes:
//!
//! * `POST /v1/fetch` — server-side fetch routed through the best proxy.
//! * `CONNECT host:port` on the tunnel listener — a real forward proxy for
//!   HTTP clients that speak HTTP/1.1.
//! * `GET /v1/pool` and `GET /metrics` — pool inspection and observability.

pub mod app;
pub mod body;
pub mod cache;
pub mod config;
pub mod error;
pub mod fetcher;
pub mod http;
pub mod metrics;
pub mod model;
pub mod parse;
pub mod pool;
pub mod sources;
pub mod validate;

pub use crate::app::AppState;
pub use crate::config::Config;
pub use crate::error::{Error, Result};
pub use crate::model::{FetchOutcome, FetchRequest, ProxyScheme, ProxySpec, ProxyState, Strategy};

/// Crate version, taken from `Cargo.toml` at compile time.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
