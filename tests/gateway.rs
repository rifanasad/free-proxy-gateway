//! End-to-end behaviour against fake proxies and a fake upstream.
//!
//! Nothing here touches the public internet: every proxy is a local TCP server
//! that answers like one, which keeps the assertions deterministic.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use free_proxy_gateway::app::AppState;
use free_proxy_gateway::config::Config;
use free_proxy_gateway::http::{api, connect};
use free_proxy_gateway::model::{ProxyScheme, ProxySpec};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

fn base_config() -> Config {
    let mut cfg = Config::default();
    cfg.server.bind = "127.0.0.1:0".parse().expect("bind");
    cfg.server.connect_bind = None;
    cfg.server.admin_token = None;
    cfg.pool.refresh_interval_secs = 0;
    cfg.pool.sources = Vec::new();
    cfg.pool.max_proxies = 64;
    cfg.pool.min_pool_size = 0;
    cfg.fetch.allow_direct = false;
    cfg.fetch.retries = 2;
    cfg.fetch.timeout_ms = 5_000;
    cfg.fetch.connect_timeout_ms = 2_000;
    cfg.cache.enabled = false;
    cfg
}

fn spec(port: u16) -> ProxySpec {
    ProxySpec::new(ProxyScheme::Http, "127.0.0.1", port, "test").expect("spec")
}

async fn spawn_api(state: AppState) -> String {
    let router = api::router(state);
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    format!("http://{address}")
}

async fn read_head(stream: &mut TcpStream) -> Option<String> {
    let mut buffer: Vec<u8> = Vec::new();
    let mut chunk = [0_u8; 1024];
    loop {
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            return String::from_utf8(buffer[..position].to_vec()).ok();
        }
        if buffer.len() > 64 * 1024 {
            return None;
        }
    }
}

/// A TCP server that answers every request like an HTTP proxy: read the head,
/// bump a counter, write a fixed response, close.
async fn spawn_fake_proxy(status: &'static str, body: &'static str) -> (u16, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind proxy");
    let port = listener.local_addr().expect("addr").port();
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&hits);
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let counter = Arc::clone(&counter);
            tokio::spawn(async move {
                if read_head(&mut stream).await.is_none() {
                    return;
                }
                counter.fetch_add(1, Ordering::SeqCst);
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    (port, hits)
}

/// A proxy that accepts `CONNECT` and echoes every byte afterwards.
async fn spawn_echo_proxy() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind echo");
    let port = listener.local_addr().expect("addr").port();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let Some(head) = read_head(&mut stream).await else {
                    return;
                };
                if !head.starts_with("CONNECT ") {
                    return;
                }
                let _ = stream
                    .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                    .await;
                let mut buffer = [0_u8; 4096];
                loop {
                    match stream.read(&mut buffer).await {
                        Ok(0) => return,
                        Ok(read) => {
                            if stream.write_all(&buffer[..read]).await.is_err() {
                                return;
                            }
                        }
                        Err(_) => return,
                    }
                }
            });
        }
    });
    port
}

#[tokio::test]
async fn fetch_uses_the_pool_proxy() {
    let (proxy_port, _hits) = spawn_fake_proxy("200 OK", "via-proxy").await;
    let mut cfg = base_config();
    cfg.fetch.retries = 0;
    let state = AppState::new(cfg).expect("state");
    state.pool.merge(vec![spec(proxy_port)]);
    let base = spawn_api(state).await;

    let response = reqwest::Client::new()
        .post(format!("{base}/v1/fetch"))
        .json(&serde_json::json!({ "url": "http://upstream.invalid/hello" }))
        .send()
        .await
        .expect("request");
    assert_eq!(response.status(), 200);
    let body: serde_json::Value = response.json().await.expect("json");
    assert_eq!(body["status"], 200);
    assert_eq!(body["body"], "via-proxy");
    assert_eq!(body["attempts"], 1);
    assert_eq!(body["cache_hit"], false);
    assert!(body["proxy"]
        .as_str()
        .unwrap_or_default()
        .contains("127.0.0.1"));
}

#[tokio::test]
async fn gateway_status_from_a_proxy_triggers_retry() {
    let (bad_port, bad_hits) = spawn_fake_proxy("502 Bad Gateway", "nope").await;
    let (good_port, good_hits) = spawn_fake_proxy("200 OK", "recovered").await;
    let mut cfg = base_config();
    cfg.fetch.retries = 1;
    let state = AppState::new(cfg).expect("state");
    state.pool.merge(vec![spec(bad_port), spec(good_port)]);
    let base = spawn_api(state).await;

    let response = reqwest::Client::new()
        .post(format!("{base}/v1/fetch"))
        .json(&serde_json::json!({ "url": "http://upstream.invalid/retry" }))
        .send()
        .await
        .expect("request");
    let body: serde_json::Value = response.json().await.expect("json");
    assert_eq!(body["body"], "recovered", "{body}");
    assert_eq!(body["attempts"], 2, "{body}");
    assert!(bad_hits.load(Ordering::SeqCst) >= 1);
    assert_eq!(good_hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn second_get_is_served_from_cache() {
    let (proxy_port, hits) = spawn_fake_proxy("200 OK", "cached-body").await;
    let mut cfg = base_config();
    cfg.fetch.retries = 0;
    cfg.cache.enabled = true;
    cfg.cache.ttl_secs = 30;
    cfg.cache.max_entries = 16;
    let state = AppState::new(cfg).expect("state");
    state.pool.merge(vec![spec(proxy_port)]);
    let base = spawn_api(state).await;
    let client = reqwest::Client::new();

    for expected_hit in [false, true] {
        let response = client
            .post(format!("{base}/v1/fetch"))
            .json(&serde_json::json!({ "url": "http://upstream.invalid/cache-me" }))
            .send()
            .await
            .expect("request");
        let body: serde_json::Value = response.json().await.expect("json");
        assert_eq!(body["body"], "cached-body");
        assert_eq!(body["cache_hit"], expected_hit, "{body}");
    }
    assert_eq!(hits.load(Ordering::SeqCst), 1, "proxy was hit twice");
}

#[tokio::test]
async fn loopback_targets_are_refused() {
    let state = AppState::new(base_config()).expect("state");
    let base = spawn_api(state).await;
    let response = reqwest::Client::new()
        .post(format!("{base}/v1/fetch"))
        .json(&serde_json::json!({ "url": "http://127.0.0.1:9/private" }))
        .send()
        .await
        .expect("request");
    assert_eq!(response.status(), 400);
    let body: serde_json::Value = response.json().await.expect("json");
    assert_eq!(body["ok"], false);
    assert_eq!(body["error"]["kind"], "blocked_target");
}

#[tokio::test]
async fn connect_tunnel_is_spliced_through_a_proxy() {
    let proxy_port = spawn_echo_proxy().await;
    let mut cfg = base_config();
    cfg.fetch.retries = 0;
    let state = AppState::new(cfg).expect("state");
    state.pool.merge(vec![spec(proxy_port)]);

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind tunnel");
    let address: SocketAddr = listener.local_addr().expect("addr");
    let serve_state = state.clone();
    tokio::spawn(async move {
        let _ = connect::serve_on(listener, serve_state).await;
    });

    let mut client = TcpStream::connect(address).await.expect("connect");
    client
        .write_all(b"CONNECT example.invalid:80 HTTP/1.1\r\nHost: example.invalid:80\r\n\r\n")
        .await
        .expect("write head");
    let head = tokio::time::timeout(Duration::from_secs(5), read_head(&mut client))
        .await
        .expect("head timeout")
        .expect("head");
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");

    client.write_all(b"ping").await.expect("write payload");
    let mut echoed = [0_u8; 4];
    tokio::time::timeout(Duration::from_secs(5), client.read_exact(&mut echoed))
        .await
        .expect("echo timeout")
        .expect("echo");
    assert_eq!(&echoed, b"ping");
}

#[tokio::test]
async fn health_metrics_and_admin_auth() {
    let mut cfg = base_config();
    cfg.server.admin_token = Some("s3cret".to_string());
    let state = AppState::new(cfg).expect("state");
    let base = spawn_api(state).await;
    let client = reqwest::Client::new();

    let health: serde_json::Value = client
        .get(format!("{base}/healthz"))
        .send()
        .await
        .expect("health")
        .json()
        .await
        .expect("json");
    assert_eq!(health["ok"], true);

    let metrics = client
        .get(format!("{base}/metrics"))
        .send()
        .await
        .expect("metrics")
        .text()
        .await
        .expect("text");
    assert!(metrics.contains("fpg_info"), "{metrics}");
    assert!(metrics.contains("fpg_pool_proxies"), "{metrics}");

    let denied = client
        .post(format!("{base}/v1/pool/clear"))
        .send()
        .await
        .expect("clear");
    assert_eq!(denied.status(), 401);

    let allowed = client
        .post(format!("{base}/v1/pool/clear"))
        .bearer_auth("s3cret")
        .send()
        .await
        .expect("clear");
    assert_eq!(allowed.status(), 200);
    let body: serde_json::Value = allowed.json().await.expect("json");
    assert_eq!(body["ok"], true);
}
