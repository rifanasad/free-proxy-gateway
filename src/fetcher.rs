//! Fetching a URL through the pool.
//!
//! The fetcher owns the retry ladder: pick the best eligible proxy, try it,
//! record the outcome, move on. A proxy that fails is put in cooldown by the
//! pool, so the next attempt cannot pick it again by accident.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::body::read_bounded;
use crate::cache::ResponseCache;
use crate::config::FetchConfig;
use crate::error::{join_failures, Error, Result};
use crate::metrics::Metrics;
use crate::model::{FetchOutcome, FetchRequest};
use crate::pool::Pool;

/// Upper bound on cached per-proxy HTTP clients.
const MAX_CLIENT_CACHE: usize = 256;

/// Executes fetches through the pool.
pub struct Fetcher {
    cfg: FetchConfig,
    pool: Arc<Pool>,
    metrics: Arc<Metrics>,
    cache: Arc<ResponseCache>,
    direct: reqwest::Client,
    clients: Mutex<HashMap<String, reqwest::Client>>,
}

impl std::fmt::Debug for Fetcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Fetcher")
            .field("retries", &self.cfg.retries)
            .field("allow_direct", &self.cfg.allow_direct)
            .finish()
    }
}

impl Fetcher {
    /// Build a fetcher and its direct fallback client.
    pub fn new(
        cfg: FetchConfig,
        pool: Arc<Pool>,
        metrics: Arc<Metrics>,
        cache: Arc<ResponseCache>,
    ) -> Result<Self> {
        let direct = reqwest::Client::builder()
            .timeout(std::time::Duration::from_millis(cfg.timeout_ms))
            .connect_timeout(std::time::Duration::from_millis(cfg.connect_timeout_ms))
            .user_agent(&cfg.user_agent)
            .redirect(reqwest::redirect::Policy::limited(cfg.max_redirects))
            .build()?;
        Ok(Self {
            cfg,
            pool,
            metrics,
            cache,
            direct,
            clients: Mutex::new(HashMap::new()),
        })
    }

    /// Execute a fetch.
    pub async fn fetch(&self, request: &FetchRequest) -> Result<FetchOutcome> {
        let target = request.validate()?;
        let method = request.method.to_ascii_uppercase();
        Metrics::inc(&self.metrics.fetch_requests);

        let cacheable = method == "GET" && !request.no_cache;
        let cache_key = ResponseCache::key(&method, target.as_str());
        if cacheable {
            if let Some(hit) = self.cache.get(&cache_key) {
                Metrics::inc(&self.metrics.fetch_success);
                return Ok(FetchOutcome {
                    status: hit.status,
                    headers: hit.headers,
                    body: hit.body.to_vec(),
                    proxy: None,
                    attempts: 0,
                    elapsed_ms: 0,
                    cache_hit: true,
                });
            }
        }

        let started = Instant::now();
        let retries = request.retries.unwrap_or(self.cfg.retries).min(16);
        let attempts_budget = retries.saturating_add(1);
        let strategy = request.strategy.unwrap_or_default();
        let sticky = request
            .sticky_key
            .clone()
            .or_else(|| target.host_str().map(str::to_string));
        let mut failures: Vec<String> = Vec::new();
        let mut attempts_made = 0_u32;

        for _ in 0..attempts_budget {
            let Some(selected) = self.pool.select(strategy, sticky.as_deref()) else {
                failures.push("no eligible proxy in pool".to_string());
                break;
            };
            attempts_made = attempts_made.saturating_add(1);
            Metrics::inc(&self.metrics.proxy_attempts);
            let attempt_started = Instant::now();
            match self
                .try_proxy(&selected.spec.url(), request, &method, &target)
                .await
            {
                Ok((status, headers, body)) => {
                    self.pool
                        .report_success(selected.id, attempt_started.elapsed());
                    Metrics::inc(&self.metrics.proxy_success);
                    Metrics::inc(&self.metrics.fetch_success);
                    if cacheable && (200..300).contains(&status) {
                        self.cache.put(
                            cache_key,
                            status,
                            headers.clone(),
                            bytes::Bytes::from(body.clone()),
                        );
                    }
                    return Ok(FetchOutcome {
                        status,
                        headers,
                        body,
                        proxy: Some(selected.spec.redacted_url()),
                        attempts: attempts_made,
                        elapsed_ms: started.elapsed().as_millis() as u64,
                        cache_hit: false,
                    });
                }
                Err(err) => {
                    self.pool.report_failure(selected.id, &err.to_string());
                    Metrics::inc(&self.metrics.proxy_failure);
                    failures.push(format!("{}: {err}", selected.spec.redacted_url()));
                }
            }
        }

        if self.cfg.allow_direct {
            attempts_made = attempts_made.saturating_add(1);
            match self.try_direct(request, &method, &target).await {
                Ok((status, headers, body)) => {
                    Metrics::inc(&self.metrics.fetch_success);
                    if cacheable && (200..300).contains(&status) {
                        self.cache.put(
                            cache_key,
                            status,
                            headers.clone(),
                            bytes::Bytes::from(body.clone()),
                        );
                    }
                    return Ok(FetchOutcome {
                        status,
                        headers,
                        body,
                        proxy: None,
                        attempts: attempts_made,
                        elapsed_ms: started.elapsed().as_millis() as u64,
                        cache_hit: false,
                    });
                }
                Err(err) => failures.push(format!("direct: {err}")),
            }
        }

        Metrics::inc(&self.metrics.fetch_errors);
        Err(Error::Upstream(join_failures(&failures)))
    }

    async fn try_proxy(
        &self,
        proxy_url: &str,
        request: &FetchRequest,
        method: &str,
        target: &url::Url,
    ) -> Result<(u16, Vec<(String, String)>, Vec<u8>)> {
        let client = self.client_for(proxy_url)?;
        let response = send(&client, request, method, target).await?;
        let outcome = collect(response, self.cfg.max_body_bytes).await?;
        // A free proxy that cannot reach upstream reports it as a gateway
        // status instead of closing the socket, so those count as failures
        // and the retry ladder moves to the next candidate.
        if matches!(outcome.0, 502 | 503 | 504) {
            return Err(Error::Upstream(format!(
                "proxy returned HTTP {}",
                outcome.0
            )));
        }
        Ok(outcome)
    }

    async fn try_direct(
        &self,
        request: &FetchRequest,
        method: &str,
        target: &url::Url,
    ) -> Result<(u16, Vec<(String, String)>, Vec<u8>)> {
        let response = send(&self.direct, request, method, target).await?;
        collect(response, self.cfg.max_body_bytes).await
    }

    fn client_for(&self, proxy_url: &str) -> Result<reqwest::Client> {
        if let Ok(clients) = self.clients.lock() {
            if let Some(client) = clients.get(proxy_url) {
                return Ok(client.clone());
            }
        }
        let proxy = reqwest::Proxy::all(proxy_url)
            .map_err(|err| Error::Upstream(format!("proxy {proxy_url}: {err}")))?;
        let client = reqwest::Client::builder()
            .proxy(proxy)
            .timeout(std::time::Duration::from_millis(self.cfg.timeout_ms))
            .connect_timeout(std::time::Duration::from_millis(
                self.cfg.connect_timeout_ms,
            ))
            .user_agent(&self.cfg.user_agent)
            .redirect(reqwest::redirect::Policy::limited(self.cfg.max_redirects))
            .build()?;
        if let Ok(mut clients) = self.clients.lock() {
            if clients.len() >= MAX_CLIENT_CACHE {
                clients.clear();
            }
            clients.insert(proxy_url.to_string(), client.clone());
        }
        Ok(client)
    }
}

async fn send(
    client: &reqwest::Client,
    request: &FetchRequest,
    method: &str,
    target: &url::Url,
) -> Result<reqwest::Response> {
    let method = reqwest::Method::from_bytes(method.as_bytes())
        .map_err(|_| Error::InvalidUrl(format!("method {method:?} not allowed")))?;
    let mut headers = reqwest::header::HeaderMap::new();
    for (name, value) in &request.headers {
        if is_hop_by_hop(name) {
            continue;
        }
        let Ok(header_name) = reqwest::header::HeaderName::from_bytes(name.as_bytes()) else {
            continue;
        };
        let Ok(header_value) = reqwest::header::HeaderValue::from_str(value) else {
            continue;
        };
        headers.append(header_name, header_value);
    }
    let mut builder = client.request(method, target.clone()).headers(headers);
    if let Some(body) = &request.body {
        builder = builder.body(body.clone());
    }
    Ok(builder.send().await?)
}

async fn collect(
    response: reqwest::Response,
    limit: usize,
) -> Result<(u16, Vec<(String, String)>, Vec<u8>)> {
    let status = response.status().as_u16();
    let mut headers = Vec::with_capacity(response.headers().len());
    for (name, value) in response.headers() {
        let name = name.as_str();
        if is_hop_by_hop(name) {
            continue;
        }
        headers.push((
            name.to_string(),
            value.to_str().unwrap_or_default().to_string(),
        ));
    }
    let body = read_bounded(response, limit).await?;
    Ok((status, headers, body.to_vec()))
}

/// Headers that apply to one connection and must not be relayed.
fn is_hop_by_hop(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "proxy-connection"
            | "te"
            | "trailer"
            | "trailers"
            | "transfer-encoding"
            | "upgrade"
            | "host"
            | "content-length"
            | "accept-encoding"
    )
}
