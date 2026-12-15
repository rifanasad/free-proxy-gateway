//! Parser behaviour: the formats free proxy lists actually ship.

use free_proxy_gateway::model::ProxyScheme;
use free_proxy_gateway::parse::{parse_any, parse_ip_literal, parse_line, parse_text, parse_token};

#[test]
fn bare_host_port_defaults_to_http() {
    let spec = parse_line("1.2.3.4:8080", "list").expect("spec");
    assert_eq!(spec.host, "1.2.3.4");
    assert_eq!(spec.port, 8080);
    assert_eq!(spec.scheme, ProxyScheme::Http);
    assert_eq!(spec.source, "list");
}

#[test]
fn explicit_schemes_are_honoured() {
    let socks = parse_line("socks5://5.6.7.8:1080", "list").expect("spec");
    assert_eq!(socks.scheme, ProxyScheme::Socks5);
    assert_eq!(socks.port, 1080);
    assert_eq!(socks.authority(), "5.6.7.8:1080");

    let https = parse_token("https://proxy.example.net:8443", "manual").expect("spec");
    assert_eq!(https.scheme, ProxyScheme::Https);
    assert_eq!(https.port, 8443);
}

#[test]
fn credentials_survive_the_round_trip() {
    let spec = parse_line("http://user:p%40ss@9.9.9.9:3128", "list").expect("spec");
    assert_eq!(spec.username.as_deref(), Some("user"));
    assert_eq!(spec.password.as_deref(), Some("p@ss"));
    assert_eq!(spec.redacted_url(), "http://9.9.9.9:3128");
    assert!(spec.url().contains("user:p%40ss@"));
}

#[test]
fn comments_headers_and_html_are_skipped() {
    let body = "\
# generated list
127.0.0.1:8080
10.0.0.1:3128
example.com:80
not a proxy
";
    let parsed = parse_text(body, "list");
    assert_eq!(parsed.len(), 1, "{parsed:?}");
    assert_eq!(parsed[0].host, "example.com");
}

#[test]
fn ports_must_be_written_explicitly() {
    // `url` normalises a scheme-default port away, so port 80 has to be
    // recovered from the raw token rather than guessed.
    let port_80 = parse_token("http://example.com:80", "list").expect("spec");
    assert_eq!(port_80.port, 80);

    // A bare hostname carries no port and is not a proxy.
    assert!(parse_token("example.com", "list").is_none());
    assert!(parse_token("not", "list").is_none());

    let ipv6 = parse_token("[2606:4700:4700::1111]:8080", "list").expect("spec");
    assert_eq!(ipv6.port, 8080);
}

#[test]
fn text_and_json_lists_both_parse() {
    let json =
        r#"{"proxies":[{"proxy":"11.22.33.44:8080"},{"address":"socks5://55.66.77.88:1080"}]}"#;
    let parsed = parse_any(json, "json-list");
    assert_eq!(parsed.len(), 2, "{parsed:?}");
    assert!(parsed.iter().any(|spec| spec.scheme == ProxyScheme::Socks5));
}

#[test]
fn duplicates_collapse_on_key() {
    let body = "1.2.3.4:8080\n1.2.3.4:8080\nhttp://1.2.3.4:8080\n";
    assert_eq!(parse_text(body, "list").len(), 1);
}

#[test]
fn judge_bodies_yield_an_ip() {
    assert_eq!(
        parse_ip_literal("203.0.113.7\n").map(|ip| ip.to_string()),
        Some("203.0.113.7".to_string())
    );
    assert_eq!(
        parse_ip_literal(r#"{"ip":"198.51.100.9"}"#).map(|ip| ip.to_string()),
        Some("198.51.100.9".to_string())
    );
    assert!(parse_ip_literal("<html>blocked</html>").is_none());
}
