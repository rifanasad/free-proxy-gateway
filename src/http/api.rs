//! JSON API.
//!
//! Every mutating endpoint accepts `Authorization: Bearer <token>` or
//! `X-Admin-Token: <token>` when `server.admin_token` is configured. Read-only
//! endpoints are always open because the listener is loopback by default.

use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::app::AppState;
use crate::error::Error;
use crate::http::{is_hop_by_hop, response_header};
use crate::metrics::Metrics;
use crate::model::{FetchRequest, ProxySpec, Strategy};

/// Build the API router.
pub fn router(state: AppState) -> Router {
    let limit = state.cfg.server.max_request_bytes.max(4096);
    Router::new()
        .route("/", get(index))
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .route("/metrics", get(metrics))
        .route("/v1/fetch", post(fetch))
        .route("/v1/pool", get(pool_snapshot))
        .route("/v1/pool/add", post(pool_add))
        .route("/v1/pool/clear", post(pool_clear))
        .route("/v1/pool/:id", delete(pool_remove))
        .route("/v1/refresh", get(refresh_last).post(refresh_run))
        .route("/v1/config", get(config))
        .fallback(not_found)
        .layer(DefaultBodyLimit::max(limit))
        .layer(middleware::from_fn_with_state(state.clone(), track))
        .with_state(state)
}

/// Request-scoped counters.
async fn track(
    State(state): State<AppState>,
    request: axum::extract::Request,
    next: Next,
) -> Response {
    Metrics::inc(&state.metrics.http_requests);
    state.metrics.inflight.fetch_add(1, Ordering::Relaxed);
    let guard = InflightGuard(Arc::clone(&state.metrics));
    let response = next.run(request).await;
    drop(guard);
    response
}

struct InflightGuard(Arc<Metrics>);

impl Drop for InflightGuard {
    fn drop(&mut self) {
        self.0.inflight.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Error rendered as the same JSON shape for every endpoint.
struct ApiError {
    status: StatusCode,
    kind: &'static str,
    message: String,
}

impl ApiError {
    fn unauthorized() -> Self {
        Self {
            status: StatusCode::UNAUTHORIZED,
            kind: "unauthorized",
            message: "admin token required".to_string(),
        }
    }

    fn bad_request(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            kind: "bad_request",
            message: message.into(),
        }
    }
}

impl From<Error> for ApiError {
    fn from(err: Error) -> Self {
        let status =
            StatusCode::from_u16(err.status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        Self {
            status,
            kind: err.kind(),
            message: err.to_string(),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = json!({
            "ok": false,
            "error": { "kind": self.kind, "message": self.message }
        });
        (self.status, Json(body)).into_response()
    }
}

type ApiResult<T> = std::result::Result<T, ApiError>;

async fn index() -> Json<serde_json::Value> {
    Json(json!({
        "name": "free-proxy-gateway",
        "version": crate::VERSION,
        "endpoints": {
            "GET /healthz": "liveness",
            "GET /readyz": "readiness",
            "GET /metrics": "prometheus text exposition",
            "POST /v1/fetch": "fetch a URL through the pool",
            "GET /v1/pool": "pool snapshot, ranked",
            "POST /v1/pool/add": "add manual proxies",
            "POST /v1/pool/clear": "drop every proxy",
            "DELETE /v1/pool/:id": "drop one proxy",
            "GET /v1/refresh": "last discovery report",
            "POST /v1/refresh": "run discovery now",
            "GET /v1/config": "effective configuration"
        }
    }))
}

async fn healthz(State(state): State<AppState>) -> Json<serde_json::Value> {
    Json(json!({
        "ok": true,
        "version": crate::VERSION,
        "uptime_secs": state.uptime_secs(),
    }))
}

async fn readyz(State(state): State<AppState>) -> Response {
    let counts = state.pool.counts();
    let ready = counts.healthy >= state.cfg.pool.min_pool_size || state.cfg.fetch.allow_direct;
    let body = json!({
        "ok": ready,
        "healthy": counts.healthy,
        "min_pool_size": state.cfg.pool.min_pool_size,
        "allow_direct": state.cfg.fetch.allow_direct,
    });
    let status = if ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (status, Json(body)).into_response()
}

async fn metrics(State(state): State<AppState>) -> Response {
    let body = state.metrics.render(
        &state.pool.counts(),
        &state.cache.stats(),
        state.uptime_secs(),
    );
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        body,
    )
        .into_response()
}

#[derive(Debug, Deserialize)]
struct PoolQuery {
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    state: Option<String>,
}

async fn pool_snapshot(
    State(state): State<AppState>,
    Query(query): Query<PoolQuery>,
) -> Json<serde_json::Value> {
    let limit = query.limit.unwrap_or(50).clamp(1, 1000);
    let wanted = query
        .state
        .as_deref()
        .and_then(|value| value.parse::<crate::model::ProxyState>().ok());
    let counts = state.pool.counts();
    let mut proxies = state.pool.snapshot(state.pool.len());
    if let Some(wanted) = wanted {
        proxies.retain(|view| view.state == wanted);
    }
    proxies.truncate(limit);
    Json(json!({
        "ok": true,
        "counts": counts,
        "returned": proxies.len(),
        "limit": limit,
        "proxies": proxies,
    }))
}

#[derive(Debug, Deserialize)]
struct PoolAddRequest {
    proxies: Vec<String>,
}

async fn pool_add(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<PoolAddRequest>,
) -> ApiResult<Json<serde_json::Value>> {
    authorize(&state, &headers)?;
    let mut specs: Vec<ProxySpec> = Vec::with_capacity(body.proxies.len());
    let mut rejected: Vec<String> = Vec::new();
    for raw in &body.proxies {
        match crate::parse::parse_token(raw, "manual") {
            Some(spec) => specs.push(spec),
            None => rejected.push(raw.clone()),
        }
    }
    let outcome = state.pool.merge(specs);
    Ok(Json(json!({
        "ok": true,
        "merge": outcome,
        "rejected": rejected,
        "counts": state.pool.counts(),
    })))
}

async fn pool_clear(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> ApiResult<Json<serde_json::Value>> {
    authorize(&state, &headers)?;
    let removed = state.pool.clear();
    Ok(Json(json!({ "ok": true, "removed": removed })))
}

async fn pool_remove(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<u64>,
) -> ApiResult<Json<serde_json::Value>> {
    authorize(&state, &headers)?;
    let removed = state.pool.remove(id);
    Ok(Json(json!({ "ok": removed, "id": id, "removed": removed })))
}

async fn refresh_last(State(state): State<AppState>) -> Json<serde_json::Value> {
    match state.refresher.last() {
        Some(report) => Json(json!({ "ok": true, "report": report })),
        None => Json(json!({ "ok": false, "report": null, "note": "no refresh has completed" })),
    }
}

async fn refresh_run(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> ApiResult<Json<serde_json::Value>> {
    authorize(&state, &headers)?;
    let report = state.refresher.run(&state).await;
    Ok(Json(json!({ "ok": true, "report": report })))
}

async fn config(State(state): State<AppState>) -> Json<serde_json::Value> {
    let mut value = serde_json::to_value(&*state.cfg).unwrap_or_else(|_| json!({}));
    if let Some(server) = value
        .get_mut("server")
        .and_then(|value| value.as_object_mut())
    {
        let configured = state.cfg.server.admin_token.is_some();
        let token_field = if configured {
            serde_json::Value::from("***")
        } else {
            serde_json::Value::Null
        };
        server.insert("admin_token".to_string(), token_field);
    }
    Json(json!({ "ok": true, "config": value }))
}

async fn not_found() -> ApiError {
    ApiError {
        status: StatusCode::NOT_FOUND,
        kind: "not_found",
        message: "no such endpoint".to_string(),
    }
}

/// Header map accepted by `/v1/fetch`: either an object or a list of pairs.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum HeadersInput {
    Map(BTreeMap<String, String>),
    Pairs(Vec<(String, String)>),
}

impl HeadersInput {
    fn into_pairs(self) -> Vec<(String, String)> {
        match self {
            Self::Map(map) => map.into_iter().collect(),
            Self::Pairs(pairs) => pairs,
        }
    }
}

/// Body of `POST /v1/fetch`.
#[derive(Debug, Deserialize)]
struct FetchApiRequest {
    url: String,
    #[serde(default)]
    method: Option<String>,
    #[serde(default)]
    headers: Option<HeadersInput>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    body_b64: Option<String>,
    #[serde(default)]
    retries: Option<u32>,
    #[serde(default)]
    strategy: Option<String>,
    #[serde(default)]
    sticky_key: Option<String>,
    #[serde(default)]
    no_cache: bool,
    #[serde(default)]
    raw: bool,
    #[serde(default)]
    encoding: Option<String>,
}

async fn fetch(
    State(state): State<AppState>,
    Json(body): Json<FetchApiRequest>,
) -> ApiResult<Response> {
    let strategy = match body.strategy.as_deref() {
        None | Some("") => None,
        Some(value) => Some(value.parse::<Strategy>().map_err(|_| {
            ApiError::bad_request(format!(
                "strategy {value:?} is not one of round_robin, least_latency, random, sticky"
            ))
        })?),
    };
    let payload = match (body.body, body.body_b64) {
        (_, Some(encoded)) => Some(
            BASE64
                .decode(encoded.trim())
                .map_err(|err| ApiError::bad_request(format!("body_b64: {err}")))?,
        ),
        (Some(text), None) => Some(text.into_bytes()),
        (None, None) => None,
    };
    let request = FetchRequest {
        url: body.url,
        method: body
            .method
            .filter(|method| !method.is_empty())
            .unwrap_or_else(|| "GET".to_string())
            .to_ascii_uppercase(),
        headers: body
            .headers
            .map(HeadersInput::into_pairs)
            .unwrap_or_default(),
        body: payload,
        retries: body.retries,
        strategy,
        sticky_key: body.sticky_key,
        no_cache: body.no_cache,
    };

    let outcome = state.fetcher.fetch(&request).await?;
    if body.raw {
        return Ok(raw_response(outcome));
    }
    Ok(Json(envelope(outcome, body.encoding.as_deref())).into_response())
}

#[derive(Debug, Serialize)]
struct FetchEnvelope {
    ok: bool,
    status: u16,
    proxy: Option<String>,
    attempts: u32,
    elapsed_ms: u64,
    cache_hit: bool,
    content_type: Option<String>,
    bytes: usize,
    encoding: &'static str,
    headers: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    body: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    body_b64: Option<String>,
}

fn envelope(outcome: crate::model::FetchOutcome, encoding: Option<&str>) -> FetchEnvelope {
    let mut headers = BTreeMap::new();
    for (name, value) in &outcome.headers {
        headers.insert(name.to_ascii_lowercase(), value.clone());
    }
    let content_type = headers.get("content-type").cloned();
    let bytes = outcome.body.len();
    let base64_requested = encoding
        .map(|value| value.eq_ignore_ascii_case("base64"))
        .unwrap_or(false);
    let (body, body_b64, encoding) = if base64_requested {
        (None, Some(BASE64.encode(&outcome.body)), "base64")
    } else {
        match std::str::from_utf8(&outcome.body) {
            Ok(text) => (Some(text.to_string()), None, "utf8"),
            Err(_) => (None, Some(BASE64.encode(&outcome.body)), "base64"),
        }
    };
    FetchEnvelope {
        ok: true,
        status: outcome.status,
        proxy: outcome.proxy,
        attempts: outcome.attempts,
        elapsed_ms: outcome.elapsed_ms,
        cache_hit: outcome.cache_hit,
        content_type,
        bytes,
        encoding,
        headers,
        body,
        body_b64,
    }
}

/// Lossy UTF-8 is not acceptable for binary responses, so the non-text branch
/// re-encodes the original bytes instead of the empty string.
fn raw_response(outcome: crate::model::FetchOutcome) -> Response {
    let status = StatusCode::from_u16(outcome.status).unwrap_or(StatusCode::BAD_GATEWAY);
    let mut response = Response::new(axum::body::Body::from(outcome.body.clone()));
    *response.status_mut() = status;
    let headers = response.headers_mut();
    for (name, value) in &outcome.headers {
        if is_hop_by_hop(name) {
            continue;
        }
        if let Some((name, value)) = response_header(name, value) {
            headers.append(name, value);
        }
    }
    if let Ok(value) = axum::http::HeaderValue::from_str(&outcome.body.len().to_string()) {
        headers.insert(header::CONTENT_LENGTH, value);
    }
    headers.insert(
        "x-fpg-proxy",
        axum::http::HeaderValue::from_static("free-proxy-gateway"),
    );
    if let Some(proxy) = outcome.proxy.as_deref() {
        if let Ok(value) = axum::http::HeaderValue::from_str(proxy) {
            headers.insert("x-fpg-upstream-proxy", value);
        }
    }
    response
}

/// Constant-time comparison for the admin token.
fn tokens_match(expected: &str, presented: &str) -> bool {
    let a = expected.as_bytes();
    let b = presented.as_bytes();
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0_u8;
    for (left, right) in a.iter().zip(b) {
        diff |= left ^ right;
    }
    diff == 0
}

fn authorize(state: &AppState, headers: &HeaderMap) -> std::result::Result<(), ApiError> {
    let Some(expected) = state.cfg.server.admin_token.as_deref() else {
        return Ok(());
    };
    let presented = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| {
            value
                .strip_prefix("Bearer ")
                .or_else(|| value.strip_prefix("bearer "))
        })
        .map(str::trim)
        .or_else(|| {
            headers
                .get("x-admin-token")
                .and_then(|value| value.to_str().ok())
                .map(str::trim)
        });
    match presented {
        Some(token) if tokens_match(expected, token) => Ok(()),
        _ => Err(ApiError::unauthorized()),
    }
}
