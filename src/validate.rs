//! Proxy validation.
//!
//! A list entry is not a proxy until it carries a request. Every candidate is
//! probed against a judge endpoint; only a 2xx response whose body contains an
//! IP literal proves that the proxy actually egresses.

use std::time::{Duration, Instant};

use futures_util::stream::{self, StreamExt};
use serde::Serialize;

use crate::body::read_text_bounded;
use crate::error::{Error, Result};
use crate::model::ProxySpec;
use crate::parse::parse_ip_literal;

/// Cap on a judge response body.
const MAX_JUDGE_BYTES: usize = 64 * 1024;

/// Result of one probe.
#[derive(Debug, Clone, Serialize)]
pub struct ProbeOutcome {
    /// True when the proxy carried the request and the judge answered.
    pub alive: bool,
    /// Round trip in milliseconds.
    pub latency_ms: u64,
    /// IP the judge observed, when it could be parsed.
    pub egress: Option<String>,
    /// Failure reason when `alive` is false.
    pub error: Option<String>,
}

impl ProbeOutcome {
    fn alive(latency_ms: u64, egress: Option<String>) -> Self {
        Self {
            alive: true,
            latency_ms,
            egress,
            error: None,
        }
    }

    fn dead(latency_ms: u64, reason: impl Into<String>) -> Self {
        Self {
            alive: false,
            latency_ms,
            egress: None,
            error: Some(truncate(&reason.into(), 200)),
        }
    }
}

/// Probes candidates in parallel.
#[derive(Debug, Clone)]
pub struct Validator {
    judge_url: String,
    timeout: Duration,
    user_agent: String,
}

impl Validator {
    /// Build a validator.
    pub fn new(
        judge_url: impl Into<String>,
        timeout: Duration,
        user_agent: impl Into<String>,
    ) -> Result<Self> {
        let judge_url = judge_url.into();
        let parsed = url::Url::parse(&judge_url)
            .map_err(|err| Error::Config(format!("judge url {judge_url:?}: {err}")))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(Error::Config(
                "judge url must use http or https".to_string(),
            ));
        }
        Ok(Self {
            judge_url,
            timeout,
            user_agent: user_agent.into(),
        })
    }

    /// Judge URL in use.
    pub fn judge_url(&self) -> &str {
        &self.judge_url
    }

    /// Probe one candidate.
    pub async fn probe(&self, spec: &ProxySpec) -> ProbeOutcome {
        let started = Instant::now();
        let elapsed = |started: Instant| started.elapsed().as_millis() as u64;
        let proxy = match reqwest::Proxy::all(spec.url()) {
            Ok(proxy) => proxy,
            Err(err) => return ProbeOutcome::dead(elapsed(started), err.to_string()),
        };
        let client = match reqwest::Client::builder()
            .proxy(proxy)
            .timeout(self.timeout)
            .connect_timeout(self.timeout)
            .user_agent(&self.user_agent)
            .redirect(reqwest::redirect::Policy::none())
            .build()
        {
            Ok(client) => client,
            Err(err) => return ProbeOutcome::dead(elapsed(started), err.to_string()),
        };
        let response = match client.get(&self.judge_url).send().await {
            Ok(response) => response,
            Err(err) => return ProbeOutcome::dead(elapsed(started), short(&err)),
        };
        let status = response.status();
        if !status.is_success() {
            return ProbeOutcome::dead(
                elapsed(started),
                format!("judge returned HTTP {}", status.as_u16()),
            );
        }
        match read_text_bounded(response, MAX_JUDGE_BYTES).await {
            Ok(body) => match parse_ip_literal(&body) {
                Some(ip) => ProbeOutcome::alive(elapsed(started), Some(ip.to_string())),
                None => ProbeOutcome::dead(elapsed(started), "judge body had no ip literal"),
            },
            Err(err) => ProbeOutcome::dead(elapsed(started), err.to_string()),
        }
    }

    /// Probe many candidates with bounded concurrency.
    pub async fn probe_many(
        &self,
        specs: Vec<ProxySpec>,
        concurrency: usize,
    ) -> Vec<(ProxySpec, ProbeOutcome)> {
        let workers = concurrency.clamp(1, 512);
        stream::iter(specs)
            .map(|spec| {
                let validator = self;
                async move {
                    let outcome = validator.probe(&spec).await;
                    (spec, outcome)
                }
            })
            .buffer_unordered(workers)
            .collect()
            .await
    }
}

fn short(err: &reqwest::Error) -> String {
    if err.is_timeout() {
        return "timeout".to_string();
    }
    if err.is_connect() {
        return format!("connect failed: {err}");
    }
    err.to_string()
}

fn truncate(value: &str, limit: usize) -> String {
    if value.len() <= limit {
        return value.to_string();
    }
    let mut cut = limit;
    while cut > 0 && !value.is_char_boundary(cut) {
        cut -= 1;
    }
    let head = &value[..cut];
    format!("{head}...")
}
