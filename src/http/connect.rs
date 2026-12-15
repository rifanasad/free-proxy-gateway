//! `CONNECT` forward proxy.
//!
//! Two shapes are accepted on this listener:
//!
//! * `CONNECT host:port HTTP/1.1` — a raw tunnel. The gateway dials the target
//!   through a pool proxy, replies `200 Connection Established`, and copies
//!   bytes in both directions until either side closes.
//! * `GET http://host/path HTTP/1.1` — absolute-form plain HTTP. The request is
//!   handed to the fetch engine, so it inherits retries, scoring and caching.
//!
//! The tunnel path cannot speak TLS to the proxy itself: it would have to
//! terminate TLS before the `CONNECT` handshake. `https://` proxies are
//! therefore skipped here and remain available to `/v1/fetch`.

use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::app::AppState;
use crate::error::{Error, Result};
use crate::http::{is_hop_by_hop, reason_phrase};
use crate::metrics::Metrics;
use crate::model::{is_blocked_host, is_public_ip, FetchRequest, ProxyScheme, ProxySpec, Strategy};

/// Cap on a request head from a client or a proxy.
const MAX_HEAD_BYTES: usize = 32 * 1024;

/// Cap on a CONNECT response head from a proxy.
const MAX_PROXY_HEAD_BYTES: usize = 8 * 1024;

/// Serve the forward proxy until the listener fails.
pub async fn serve(address: SocketAddr, state: AppState) -> Result<()> {
    let listener = TcpListener::bind(address).await?;
    tracing::info!(%address, "connect proxy listening");
    serve_on(listener, state).await
}

/// Serve on an already-bound listener. The test harness binds port 0 and
/// passes the listener in so the chosen port is known before the first accept.
pub async fn serve_on(listener: TcpListener, state: AppState) -> Result<()> {
    loop {
        match listener.accept().await {
            Ok((stream, peer)) => {
                let state = state.clone();
                tokio::spawn(async move {
                    if let Err(err) = handle(stream, state, peer).await {
                        tracing::debug!(%peer, error = %err, "tunnel session ended");
                    }
                });
            }
            Err(err) => {
                tracing::warn!(error = %err, "tunnel accept failed");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }
}

struct Head {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
}

async fn handle(mut client: TcpStream, state: AppState, peer: SocketAddr) -> Result<()> {
    let timeout = state.cfg.fetch_timeout();
    let (raw, leftover) = tokio::time::timeout(timeout, read_head(&mut client, MAX_HEAD_BYTES))
        .await
        .map_err(|_| Error::Upstream("header read timed out".to_string()))??;
    let head =
        parse_head(&raw).ok_or_else(|| Error::InvalidUrl("malformed request head".to_string()))?;
    Metrics::inc(&state.metrics.tunnel_connects);
    tracing::debug!(%peer, method = %head.method, target = %head.target, "tunnel request");
    if head.method == "CONNECT" {
        tunnel(client, state, head, leftover).await
    } else {
        forward(client, state, head, leftover).await
    }
}

/// Dial the requested authority through a pool proxy and splice both sockets.
async fn tunnel(
    mut client: TcpStream,
    state: AppState,
    head: Head,
    leftover: Vec<u8>,
) -> Result<()> {
    let (host, port) = match split_authority(&head.target, 443) {
        Some(pair) => pair,
        None => {
            respond_error(&mut client, 400, "CONNECT target must be host:port").await;
            return Ok(());
        }
    };

    // A literal address is checked before any socket work. Names are resolved
    // by the proxy, so the gateway cannot see their addresses; names that are
    // obviously local are still refused here.
    if let Ok(ip) = host.parse::<IpAddr>() {
        if !is_public_ip(ip) {
            respond_error(&mut client, 403, "target is not publicly routable").await;
            return Ok(());
        }
    } else if is_blocked_host(&host) {
        respond_error(&mut client, 403, "target host is blocked").await;
        return Ok(());
    }

    let timeout = state.cfg.fetch_timeout();
    let authority = format!("{host}:{port}");
    let selected = state
        .pool
        .select_filtered(Strategy::RoundRobin, Some(&host), |spec| {
            spec.scheme != ProxyScheme::Https
        });

    let mut last_error: Option<String> = None;
    if let Some(selected) = selected {
        let started = Instant::now();
        match open_via_proxy(&selected.spec, &authority, timeout).await {
            Ok(mut upstream) => {
                state.pool.report_success(selected.id, started.elapsed());
                return splice(&mut client, &mut upstream, &leftover, &authority).await;
            }
            Err(err) => {
                state.pool.report_failure(selected.id, &err.to_string());
                Metrics::inc(&state.metrics.tunnel_errors);
                last_error = Some(format!("proxy {}: {err}", selected.spec.redacted_url()));
            }
        }
    } else {
        last_error = Some("no eligible proxy".to_string());
    }

    if state.cfg.fetch.allow_direct {
        match open_direct(&host, port, timeout).await {
            Ok(mut upstream) => {
                return splice(&mut client, &mut upstream, &leftover, &authority).await
            }
            Err(err) => {
                last_error = Some(format!(
                    "{}; direct: {err}",
                    last_error.unwrap_or_else(|| "no proxy".to_string())
                ));
            }
        }
    }

    respond_error(
        &mut client,
        502,
        &last_error.unwrap_or_else(|| "no route to target".to_string()),
    )
    .await;
    Ok(())
}

async fn splice(
    client: &mut TcpStream,
    upstream: &mut TcpStream,
    leftover: &[u8],
    authority: &str,
) -> Result<()> {
    let response = format!(
        "HTTP/1.1 200 Connection Established\r\nProxy-Agent: free-proxy-gateway/{}\r\nX-Fpg-Tunnel: {authority}\r\n\r\n",
        crate::VERSION
    );
    client.write_all(response.as_bytes()).await?;
    if !leftover.is_empty() {
        upstream.write_all(leftover).await?;
    }
    let _ = tokio::io::copy_bidirectional(client, upstream).await;
    Ok(())
}

/// Absolute-form request: hand it to the fetch engine.
async fn forward(
    mut client: TcpStream,
    state: AppState,
    head: Head,
    leftover: Vec<u8>,
) -> Result<()> {
    if !(head.target.starts_with("http://") || head.target.starts_with("https://")) {
        respond_error(&mut client, 400, "absolute-form URL required").await;
        return Ok(());
    }
    let mut headers = Vec::with_capacity(head.headers.len());
    let mut content_length = 0_usize;
    for (name, value) in &head.headers {
        if name.eq_ignore_ascii_case("content-length") {
            content_length = value.trim().parse().unwrap_or(0);
            continue;
        }
        if is_hop_by_hop(name) {
            continue;
        }
        headers.push((name.clone(), value.clone()));
    }
    let wants_body = !matches!(head.method.as_str(), "GET" | "HEAD" | "DELETE" | "OPTIONS");
    let body = if wants_body && content_length > 0 {
        let limit = state.cfg.server.max_request_bytes;
        match read_body(&mut client, &leftover, content_length, limit).await {
            Ok(body) => Some(body),
            Err(err) => {
                respond_error(&mut client, err.status(), &err.to_string()).await;
                return Ok(());
            }
        }
    } else {
        None
    };
    let request = FetchRequest {
        url: head.target,
        method: head.method.clone(),
        headers,
        body,
        retries: None,
        strategy: None,
        sticky_key: None,
        no_cache: false,
    };
    match state.fetcher.fetch(&request).await {
        Ok(outcome) => {
            let mut response = format!(
                "HTTP/1.1 {} {}\r\n",
                outcome.status,
                reason_phrase(outcome.status)
            );
            for (name, value) in &outcome.headers {
                if is_hop_by_hop(name) {
                    continue;
                }
                response.push_str(&format!("{name}: {value}\r\n"));
            }
            response.push_str(&format!(
                "Content-Length: {}\r\nConnection: close\r\n\r\n",
                outcome.body.len()
            ));
            client.write_all(response.as_bytes()).await?;
            if head.method != "HEAD" {
                client.write_all(&outcome.body).await?;
            }
        }
        Err(err) => {
            Metrics::inc(&state.metrics.tunnel_errors);
            respond_error(&mut client, err.status(), &err.to_string()).await;
            return Ok(());
        }
    }
    let _ = client.shutdown().await;
    Ok(())
}

async fn open_via_proxy(spec: &ProxySpec, authority: &str, timeout: Duration) -> Result<TcpStream> {
    let mut stream =
        tokio::time::timeout(timeout, TcpStream::connect((spec.host.as_str(), spec.port)))
            .await
            .map_err(|_| {
                Error::Upstream(format!(
                    "proxy connect to {} timed out",
                    spec.redacted_url()
                ))
            })??;
    let _ = stream.set_nodelay(true);

    let mut request = format!(
        "CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\nProxy-Connection: keep-alive\r\n"
    );
    if let Some(user) = &spec.username {
        let password = spec.password.clone().unwrap_or_default();
        let credentials = BASE64.encode(format!("{user}:{password}"));
        request.push_str(&format!("Proxy-Authorization: Basic {credentials}\r\n"));
    }
    request.push_str("\r\n");
    stream.write_all(request.as_bytes()).await?;

    let (head, _) = tokio::time::timeout(timeout, read_head(&mut stream, MAX_PROXY_HEAD_BYTES))
        .await
        .map_err(|_| Error::Upstream("proxy CONNECT response timed out".to_string()))??;
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| Error::Upstream("proxy CONNECT response had no status".to_string()))?;
    if status != 200 {
        return Err(Error::Upstream(format!(
            "proxy CONNECT returned HTTP {status}"
        )));
    }
    Ok(stream)
}

async fn open_direct(host: &str, port: u16, timeout: Duration) -> Result<TcpStream> {
    let addresses: Vec<SocketAddr> = tokio::net::lookup_host((host, port))
        .await
        .map_err(|err| Error::Upstream(format!("dns {host}: {err}")))?
        .collect();
    if addresses.is_empty() {
        return Err(Error::Upstream(format!("dns {host}: no address")));
    }
    if let Some(blocked) = addresses.iter().find(|addr| !is_public_ip(addr.ip())) {
        return Err(Error::BlockedTarget(blocked.ip().to_string()));
    }
    let stream = tokio::time::timeout(timeout, TcpStream::connect(&addresses[..]))
        .await
        .map_err(|_| Error::Upstream(format!("direct connect to {host}:{port} timed out")))??;
    let _ = stream.set_nodelay(true);
    Ok(stream)
}

async fn read_head(stream: &mut TcpStream, limit: usize) -> Result<(String, Vec<u8>)> {
    let mut buffer: Vec<u8> = Vec::with_capacity(2048);
    let mut chunk = [0_u8; 2048];
    loop {
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            return Err(Error::Upstream(
                "peer closed before sending a head".to_string(),
            ));
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(position) = find_head_end(&buffer) {
            let head = String::from_utf8_lossy(&buffer[..position]).into_owned();
            let rest = buffer[position + 4..].to_vec();
            return Ok((head, rest));
        }
        if buffer.len() > limit {
            return Err(Error::InvalidUrl(format!("head exceeds {limit} bytes")));
        }
    }
}

fn find_head_end(buffer: &[u8]) -> Option<usize> {
    buffer.windows(4).position(|window| window == b"\r\n\r\n")
}

fn parse_head(raw: &str) -> Option<Head> {
    let mut lines = raw.split("\r\n");
    let request_line = lines.next()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_ascii_uppercase();
    let target = parts.next()?.to_string();
    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let (name, value) = line.split_once(':')?;
        headers.push((name.trim().to_string(), value.trim().to_string()));
    }
    Some(Head {
        method,
        target,
        headers,
    })
}

/// Split `host:port`, bracketed IPv6, or a bare host with a default port.
fn split_authority(value: &str, default_port: u16) -> Option<(String, u16)> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    if let Some(rest) = value.strip_prefix('[') {
        let (host, after) = rest.split_once(']')?;
        let port = match after.strip_prefix(':') {
            Some(number) => number.parse().ok()?,
            None => default_port,
        };
        return Some((host.to_string(), port));
    }
    match value.rsplit_once(':') {
        Some((host, port)) if !host.contains(':') => Some((host.to_string(), port.parse().ok()?)),
        Some(_) => None,
        None => Some((value.to_string(), default_port)),
    }
}

async fn read_body(
    client: &mut TcpStream,
    leftover: &[u8],
    length: usize,
    limit: usize,
) -> Result<Vec<u8>> {
    if length > limit {
        return Err(Error::BodyTooLarge(limit));
    }
    let mut buffer = Vec::with_capacity(length.min(16 * 1024));
    buffer.extend_from_slice(&leftover[..leftover.len().min(length)]);
    while buffer.len() < length {
        let remaining = length - buffer.len();
        let mut chunk = vec![0_u8; remaining.min(8192)];
        let read = client.read(&mut chunk).await?;
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
    buffer.truncate(length);
    Ok(buffer)
}

async fn respond_error(client: &mut TcpStream, status: u16, message: &str) {
    let body = serde_json::json!({ "ok": false, "error": message }).to_string();
    let head = format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        reason_phrase(status),
        body.len()
    );
    let _ = client.write_all(head.as_bytes()).await;
    let _ = client.write_all(body.as_bytes()).await;
    let _ = client.shutdown().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authority_forms() {
        assert_eq!(
            split_authority("example.com:8080", 443),
            Some(("example.com".to_string(), 8080))
        );
        assert_eq!(
            split_authority("example.com", 443),
            Some(("example.com".to_string(), 443))
        );
        assert_eq!(
            split_authority("[::1]:8443", 443),
            Some(("::1".to_string(), 8443))
        );
        assert_eq!(
            split_authority("[::1]", 443),
            Some(("::1".to_string(), 443))
        );
        assert_eq!(split_authority("", 443), None);
    }

    #[test]
    fn head_is_split_from_leftover() {
        let raw = b"GET http://example.com/ HTTP/1.1\r\nHost: example.com\r\n\r\nbody";
        let position = find_head_end(raw).expect("head end");
        assert_eq!(&raw[position + 4..], b"body");
    }
}
