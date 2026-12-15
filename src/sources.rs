//! Fetching and parsing remote proxy lists.

use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::stream::{self, StreamExt};
use serde::Serialize;

use crate::body::read_text_bounded;
use crate::error::{Error, Result};
use crate::model::{now_unix, ProxySpec};
use crate::parse::parse_any;

/// Cap on a single list download.
const MAX_LIST_BYTES: usize = 8 * 1024 * 1024;

/// One source refresh outcome.
#[derive(Debug, Clone, Serialize)]
pub struct SourceReport {
    /// List URL.
    pub url: String,
    /// Whether the download and parse succeeded.
    pub ok: bool,
    /// Proxies parsed from this source.
    pub proxies: usize,
    /// Bytes downloaded.
    pub bytes: usize,
    /// Wall-clock milliseconds.
    pub elapsed_ms: u64,
    /// Failure reason when `ok` is false.
    pub error: Option<String>,
}

/// Shared HTTP client used to download lists.
#[derive(Debug)]
pub struct SourceFetcher {
    client: reqwest::Client,
}

impl SourceFetcher {
    /// Build the list client. Lists are small and public, so one client is
    /// reused for every source.
    pub fn new(timeout: Duration, user_agent: &str) -> Result<Self> {
        let client = reqwest::Client::builder()
            .timeout(timeout)
            .connect_timeout(Duration::from_millis(5_000))
            .user_agent(user_agent)
            .redirect(reqwest::redirect::Policy::limited(5))
            .build()?;
        Ok(Self { client })
    }

    /// Download one list.
    pub async fn fetch(&self, url: &str) -> Result<String> {
        let response = self
            .client
            .get(url)
            .header(reqwest::header::ACCEPT, "text/plain, application/json")
            .send()
            .await?;
        if !response.status().is_success() {
            return Err(Error::Upstream(format!(
                "{url} returned HTTP {}",
                response.status().as_u16()
            )));
        }
        let body = read_text_bounded(response, MAX_LIST_BYTES).await?;
        if body.trim_start().starts_with('<') {
            return Err(Error::Upstream(format!("{url} returned HTML, not a list")));
        }
        Ok(body)
    }
}

/// Download every source with bounded concurrency and parse the union.
pub async fn collect(
    sources: &[String],
    fetcher: &Arc<SourceFetcher>,
    concurrency: usize,
) -> (Vec<ProxySpec>, Vec<SourceReport>) {
    let started = now_unix();
    let workers = concurrency.clamp(1, 32);
    let reports: Vec<(Vec<ProxySpec>, SourceReport)> = stream::iter(sources.to_vec())
        .map(|url| {
            let fetcher = Arc::clone(fetcher);
            async move { fetch_one(&url, &fetcher).await }
        })
        .buffer_unordered(workers)
        .collect()
        .await;

    let mut proxies = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut source_reports = Vec::with_capacity(reports.len());
    for (list, report) in reports {
        for spec in list {
            if seen.insert(spec.key()) {
                proxies.push(spec);
            }
        }
        source_reports.push(report);
    }
    tracing::debug!(
        sources = source_reports.len(),
        proxies = proxies.len(),
        elapsed_s = now_unix().saturating_sub(started),
        "list refresh finished"
    );
    (proxies, source_reports)
}

async fn fetch_one(url: &str, fetcher: &SourceFetcher) -> (Vec<ProxySpec>, SourceReport) {
    let started = Instant::now();
    match fetcher.fetch(url).await {
        Ok(body) => {
            let proxies = parse_any(&body, url);
            let report = SourceReport {
                url: url.to_string(),
                ok: true,
                proxies: proxies.len(),
                bytes: body.len(),
                elapsed_ms: started.elapsed().as_millis() as u64,
                error: None,
            };
            (proxies, report)
        }
        Err(err) => {
            let report = SourceReport {
                url: url.to_string(),
                ok: false,
                proxies: 0,
                bytes: 0,
                elapsed_ms: started.elapsed().as_millis() as u64,
                error: Some(err.to_string()),
            };
            (Vec::new(), report)
        }
    }
}
