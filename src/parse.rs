//! Parsers for proxy list payloads and judge responses.
//!
//! Lists on the public internet arrive in a handful of shapes: one `ip:port`
//! per line, `scheme://ip:port`, `user:pass@ip:port`, CSV, or a JSON array.
//! Every shape funnels into [`ProxySpec`], and anything that resolves to a
//! private, loopback, link-local or reserved address is dropped.

use std::collections::HashSet;
use std::net::IpAddr;
use std::str::FromStr;

use serde_json::Value;
use url::{Host, Url};

use crate::model::{ProxyScheme, ProxySpec};

/// Port written literally in `token`, if any.
///
/// Handles `host:port`, `scheme://host:port`, `user:pass@host:port` and
/// bracketed IPv6 (`[2001:db8::1]:8080`). Returns `None` when the token carries
/// no numeric port, which is the case for bare hostnames and prose.
fn explicit_port(token: &str) -> Option<u16> {
    let authority = match token.find("://") {
        Some(index) => token.get(index + 3..)?,
        None => token,
    };
    let authority = authority.split(['/', '?', '#']).next().unwrap_or_default();
    let host_port = match authority.rfind('@') {
        Some(index) => authority.get(index + 1..)?,
        None => authority,
    };
    let port = if let Some(rest) = host_port.strip_prefix('[') {
        let end = rest.find(']')?;
        rest.get(end + 1..)?.strip_prefix(':')?
    } else {
        let index = host_port.rfind(':')?;
        host_port.get(index + 1..)?
    };
    if port.is_empty() || !port.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    port.parse::<u16>().ok().filter(|port| *port != 0)
}

/// Parse a single list line into a proxy, or `None` when it is noise.
pub fn parse_line(raw: &str, source: &str) -> Option<ProxySpec> {
    let mut line = raw.trim();
    if line.is_empty() || line.starts_with('#') || line.starts_with("//") {
        return None;
    }
    if let Some(index) = line.find('#') {
        line = line[..index].trim();
    }
    if line.is_empty() {
        return None;
    }
    for token in line.split(|c: char| {
        c.is_whitespace() || c == ',' || c == ';' || c == '|' || c == '\t' || c == '"'
    }) {
        if let Some(spec) = parse_token(token, source) {
            return Some(spec);
        }
    }
    None
}

/// Parse one candidate token.
pub fn parse_token(token: &str, source: &str) -> Option<ProxySpec> {
    let token = token.trim().trim_matches(|c: char| {
        c == '"' || c == '\'' || c == ',' || c == ';' || c == ')' || c == '('
    });
    if token.is_empty() || token.len() > 512 {
        return None;
    }
    let candidate = if token.contains("://") {
        token.to_string()
    } else {
        format!("http://{token}")
    };
    let parsed = Url::parse(&candidate).ok()?;
    let scheme = ProxyScheme::from_str(parsed.scheme()).ok()?;
    if parsed.path() != "/" && !parsed.path().is_empty() {
        return None;
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return None;
    }
    let host = match parsed.host()? {
        Host::Ipv4(address) => address.to_string(),
        Host::Ipv6(address) => address.to_string(),
        Host::Domain(name) => name.to_string(),
    };
    if host.is_empty() {
        return None;
    }
    // A proxy is `host:port`. The `url` crate drops ports that match the
    // scheme default (`http://host:80` parses back as `host`), so an elided
    // port is recovered from the raw token instead of being guessed: prose
    // lines like `not a proxy` must not turn into a proxy on a default port.
    let port = match parsed.port() {
        Some(port) => port,
        None => explicit_port(token)?,
    };
    let mut spec = ProxySpec::new(scheme, host, port, source).ok()?;
    if spec.is_private_target() {
        return None;
    }
    if !parsed.username().is_empty() {
        spec.username = Some(percent_decode(parsed.username()));
    }
    if let Some(password) = parsed.password() {
        spec.password = Some(percent_decode(password));
    }
    Some(spec)
}

/// Decode `%XX` escapes. Invalid sequences are kept verbatim.
fn percent_decode(value: &str) -> String {
    if !value.contains('%') {
        return value.to_string();
    }
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let high = hex_value(bytes[index + 1]);
            let low = hex_value(bytes[index + 2]);
            if let (Some(high), Some(low)) = (high, low) {
                out.push(high * 16 + low);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Parse a whole list body, de-duplicated by proxy key.
pub fn parse_text(text: &str, source: &str) -> Vec<ProxySpec> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for line in text.lines().take(200_000) {
        if let Some(spec) = parse_line(line, source) {
            if seen.insert(spec.key()) {
                out.push(spec);
            }
        }
    }
    out
}

/// Parse a list body that may be plain text or a JSON document.
///
/// A JSON document is walked structurally first. `parse_text` alone would still
/// find addresses, but it reads each line as a token stream, so a document with
/// several proxies per line yields only the first one.
pub fn parse_any(text: &str, source: &str) -> Vec<ProxySpec> {
    let trimmed = text.trim_start();
    if trimmed.starts_with('[') || trimmed.starts_with('{') {
        if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
            let mut strings = Vec::new();
            collect_strings(&value, 0, &mut strings);
            let mut seen: HashSet<String> = HashSet::new();
            let mut out = Vec::new();
            for item in strings {
                if let Some(spec) = parse_line(&item, source) {
                    if seen.insert(spec.key()) {
                        out.push(spec);
                    }
                }
            }
            if !out.is_empty() {
                return out;
            }
        }
    }
    parse_text(text, source)
}

fn collect_strings(value: &Value, depth: usize, out: &mut Vec<String>) {
    if depth > 8 {
        return;
    }
    match value {
        Value::String(text) => out.push(text.clone()),
        Value::Array(items) => {
            for item in items {
                collect_strings(item, depth + 1, out);
            }
        }
        Value::Object(map) => {
            // Every value is visited: list schemas name their address field
            // `proxy`, `address`, `ip`, `server`, `url`, or something new, and
            // `parse_line` is the real filter.
            for item in map.values() {
                collect_strings(item, depth + 1, out);
            }
        }
        _ => {}
    }
}

/// Extract an IP literal from a judge response body.
///
/// Handles plain text (`203.0.113.7`), JSON (`{"ip":"203.0.113.7"}`) and
/// comma-separated origin chains.
pub fn parse_ip_literal(text: &str) -> Option<IpAddr> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.len() > 4096 {
        return None;
    }
    if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
        for key in ["ip", "origin", "query", "address"] {
            if let Some(field) = value.get(key).and_then(Value::as_str) {
                for token in field.split(',') {
                    if let Ok(ip) = token.trim().parse::<IpAddr>() {
                        return Some(ip);
                    }
                }
            }
        }
    }
    for token in trimmed.split_whitespace().take(8) {
        let cleaned =
            token.trim_matches(|c: char| !(c.is_ascii_hexdigit() || c == '.' || c == ':'));
        if let Ok(ip) = cleaned.parse::<IpAddr>() {
            return Some(ip);
        }
    }
    None
}

/// True when the text looks like a proxy list rather than an HTML error page.
pub fn looks_like_list(text: &str) -> bool {
    if text.trim_start().starts_with('<') {
        return false;
    }
    !parse_text(text, "probe").is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_bare_host_port() {
        let spec = parse_line("1.2.3.4:8080", "test").expect("spec");
        assert_eq!(spec.host, "1.2.3.4");
        assert_eq!(spec.port, 8080);
        assert_eq!(spec.scheme, ProxyScheme::Http);
    }

    #[test]
    fn parses_scheme_and_credentials() {
        let spec = parse_line("socks5://user:p%40ss@5.6.7.8:1080", "test").expect("spec");
        assert_eq!(spec.scheme, ProxyScheme::Socks5);
        assert_eq!(spec.username.as_deref(), Some("user"));
        assert_eq!(spec.password.as_deref(), Some("p@ss"));
        assert_eq!(spec.authority(), "5.6.7.8:1080");
        assert_eq!(spec.url(), "socks5://user:p%40ss@5.6.7.8:1080");
        assert_eq!(spec.redacted_url(), "socks5://5.6.7.8:1080");
    }

    #[test]
    fn rejects_private_and_reserved_targets() {
        for line in [
            "127.0.0.1:8080",
            "10.1.2.3:3128",
            "192.168.1.1:8080",
            "169.254.1.1:80",
            "100.64.0.1:8080",
            "localhost:8080",
            "[::1]:8080",
        ] {
            assert!(parse_line(line, "test").is_none(), "accepted {line}");
        }
    }

    #[test]
    fn deduplicates_entries() {
        let body = "1.2.3.4:8080\nhttp://1.2.3.4:8080\n1.2.3.4:8080\n";
        assert_eq!(parse_text(body, "test").len(), 1);
    }

    #[test]
    fn parses_json_documents() {
        let body = r#"{"proxies":["1.2.3.4:8080","5.6.7.8:3128"]}"#;
        let list = parse_any(body, "test");
        assert_eq!(list.len(), 2);
    }

    #[test]
    fn extracts_judge_ip() {
        assert_eq!(
            parse_ip_literal("203.0.113.7\n").map(|ip| ip.to_string()),
            Some("203.0.113.7".to_string())
        );
        assert_eq!(
            parse_ip_literal(r#"{"origin":"203.0.113.7, 10.0.0.1"}"#).map(|ip| ip.to_string()),
            Some("203.0.113.7".to_string())
        );
        assert!(parse_ip_literal("<html>nope</html>").is_none());
    }
}
