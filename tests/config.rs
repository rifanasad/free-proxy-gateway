//! Configuration parsing and validation.

use free_proxy_gateway::config::Config;

#[test]
fn defaults_are_self_consistent() {
    let cfg = Config::default();
    cfg.validate().expect("default config must validate");
    assert!(cfg.cache.enabled);
    assert!(cfg.fetch.allow_direct);
    assert_eq!(cfg.server.bind.port(), 8787);
    assert_eq!(cfg.server.connect_bind.map(|addr| addr.port()), Some(8788));
}

#[test]
fn toml_round_trip_keeps_values() {
    let mut cfg = Config::default();
    cfg.pool.max_proxies = 123;
    cfg.fetch.retries = 1;
    let text = cfg.to_toml();
    let parsed: Config = toml::from_str(&text).expect("parse");
    assert_eq!(parsed.pool.max_proxies, 123);
    assert_eq!(parsed.fetch.retries, 1);
}

#[test]
fn out_of_range_values_are_rejected() {
    let mut cfg = Config::default();
    cfg.fetch.retries = 99;
    assert!(cfg.validate().is_err());

    let mut cfg = Config::default();
    cfg.pool.max_proxies = 0;
    assert!(cfg.validate().is_err());

    let mut cfg = Config::default();
    cfg.cache.enabled = true;
    cfg.cache.max_entries = 0;
    assert!(cfg.validate().is_err());

    let mut cfg = Config::default();
    cfg.pool.judge_url = "ftp://example.com/ip".to_string();
    assert!(cfg.validate().is_err());
}

#[test]
fn refresh_without_sources_is_rejected() {
    let mut cfg = Config::default();
    cfg.pool.sources.clear();
    cfg.pool.refresh_interval_secs = 60;
    assert!(cfg.validate().is_err());

    cfg.pool.refresh_interval_secs = 0;
    cfg.validate().expect("no sources but refresh off");
}
