//! Pool behaviour: merging, selection, cooldown, failure budget, maintenance.

use std::sync::Arc;
use std::time::Duration;

use free_proxy_gateway::config::PoolConfig;
use free_proxy_gateway::model::{ProxyScheme, ProxySpec, ProxyState, Strategy};
use free_proxy_gateway::pool::{Pool, ProxyStats};

fn spec(host: &str, port: u16) -> ProxySpec {
    ProxySpec::new(ProxyScheme::Http, host, port, "test").expect("spec")
}

fn spec_with(scheme: ProxyScheme, host: &str, port: u16) -> ProxySpec {
    ProxySpec::new(scheme, host, port, "test").expect("spec")
}

fn pool_with(cfg: PoolConfig, specs: Vec<ProxySpec>) -> Arc<Pool> {
    let pool = Pool::new(cfg);
    pool.merge(specs);
    pool
}

fn id_of(pool: &Pool, host: &str) -> u64 {
    pool.snapshot(256)
        .into_iter()
        .find(|view| view.host == host)
        .unwrap_or_else(|| panic!("host {host} not in pool"))
        .id
}

#[test]
fn merge_counts_added_duplicates_and_capacity() {
    let cfg = PoolConfig {
        max_proxies: 2,
        ..PoolConfig::default()
    };
    let pool = Pool::new(cfg);

    let first = pool.merge(vec![spec("1.1.1.1", 8080), spec("2.2.2.2", 8080)]);
    assert_eq!(first.discovered, 2);
    assert_eq!(first.added, 2);
    assert_eq!(first.duplicates, 0);
    assert_eq!(first.rejected_capacity, 0);

    let second = pool.merge(vec![
        spec("1.1.1.1", 8080),
        spec("3.3.3.3", 8080),
        spec("4.4.4.4", 8080),
    ]);
    assert_eq!(second.discovered, 3);
    assert_eq!(second.added, 0, "pool is full");
    assert_eq!(second.duplicates, 1);
    assert_eq!(second.rejected_capacity, 2);
    assert_eq!(pool.len(), 2);
}

#[test]
fn merge_treats_different_scheme_or_port_as_distinct() {
    let pool = Pool::new(PoolConfig::default());
    let outcome = pool.merge(vec![
        spec_with(ProxyScheme::Http, "1.1.1.1", 8080),
        spec_with(ProxyScheme::Socks5, "1.1.1.1", 8080),
        spec_with(ProxyScheme::Http, "1.1.1.1", 3128),
    ]);
    assert_eq!(outcome.added, 3);
    assert_eq!(pool.len(), 3);
}

#[test]
fn merge_revives_a_disabled_entry() {
    let cfg = PoolConfig {
        max_failures: 1,
        cooldown_secs: 0,
        ..PoolConfig::default()
    };
    let pool = pool_with(cfg, vec![spec("1.1.1.1", 8080)]);
    let id = id_of(&pool, "1.1.1.1");

    pool.report_failure(id, "connect refused");
    pool.report_failure(id, "connect refused");
    assert_eq!(pool.counts().disabled, 1);

    let again = pool.merge(vec![spec("1.1.1.1", 8080)]);
    assert_eq!(again.added, 0);
    assert_eq!(again.duplicates, 1);

    let view = pool.snapshot(4).remove(0);
    assert_eq!(view.id, id, "revival keeps the id");
    assert_eq!(view.state, ProxyState::Untested);
    assert_eq!(view.stats.attempts, 0);
    assert_eq!(view.stats.failures, 0);
    assert!(view.stats.last_error.is_none());
}

#[test]
fn round_robin_visits_every_eligible_entry_once() {
    let pool = pool_with(
        PoolConfig::default(),
        vec![
            spec("1.1.1.1", 8080),
            spec("2.2.2.2", 8080),
            spec("3.3.3.3", 8080),
        ],
    );
    let mut seen: Vec<u64> = Vec::new();
    for _ in 0..3 {
        let selected = pool.select(Strategy::RoundRobin, None).expect("selection");
        assert!(
            !seen.contains(&selected.id),
            "entry served twice in one lap"
        );
        seen.push(selected.id);
    }
    assert_eq!(seen.len(), 3);
}

#[test]
fn cooldown_excludes_a_failed_entry() {
    let cfg = PoolConfig {
        cooldown_secs: 300,
        ..PoolConfig::default()
    };
    let pool = pool_with(cfg, vec![spec("1.1.1.1", 8080), spec("2.2.2.2", 8080)]);
    let broken = id_of(&pool, "2.2.2.2");

    pool.report_failure(broken, "timeout");
    assert_eq!(pool.counts().cooling, 1);

    for _ in 0..10 {
        let selected = pool.select(Strategy::RoundRobin, None).expect("selection");
        assert_ne!(selected.id, broken, "cooling entry was selected");
    }
}

#[test]
fn failure_budget_disables_the_entry() {
    let cfg = PoolConfig {
        max_failures: 2,
        cooldown_secs: 0,
        ..PoolConfig::default()
    };
    let pool = pool_with(cfg, vec![spec("1.1.1.1", 8080)]);
    let id = id_of(&pool, "1.1.1.1");

    pool.report_failure(id, "boom");
    pool.report_failure(id, "boom");
    assert_eq!(pool.counts().cooling, 0);
    assert_eq!(
        pool.counts().disabled,
        0,
        "disabled only past the budget, not at it"
    );

    pool.report_failure(id, "boom");
    assert_eq!(pool.counts().disabled, 1);
    assert!(pool.select(Strategy::RoundRobin, None).is_none());
}

#[test]
fn success_clears_cooldown_and_resets_streak() {
    let cfg = PoolConfig {
        cooldown_secs: 300,
        ..PoolConfig::default()
    };
    let pool = pool_with(cfg, vec![spec("1.1.1.1", 8080)]);
    let id = id_of(&pool, "1.1.1.1");

    pool.report_failure(id, "timeout");
    assert_eq!(pool.counts().cooling, 1);

    pool.report_success(id, Duration::from_millis(120));
    let counts = pool.counts();
    assert_eq!(counts.cooling, 0);
    assert_eq!(counts.healthy, 1);

    let stats = pool.snapshot(1).remove(0).stats;
    assert_eq!(stats.consecutive_failures, 0);
    assert_eq!(stats.cooldown_until_unix, 0);
    assert_eq!(stats.successes, 1);
    assert!(stats.last_ok_unix.is_some());
    assert!(stats.last_error.is_none());
    assert!((stats.latency_ewma_ms - 120.0).abs() < 0.001);
}

#[test]
fn latency_ewma_moves_toward_new_samples() {
    let pool = pool_with(PoolConfig::default(), vec![spec("1.1.1.1", 8080)]);
    let id = id_of(&pool, "1.1.1.1");
    pool.report_success(id, Duration::from_millis(100));
    pool.report_success(id, Duration::from_millis(1_000));

    // 0.7 * 100 + 0.3 * 1000 = 370
    let ewma = pool.snapshot(1).remove(0).stats.latency_ewma_ms;
    assert!((ewma - 370.0).abs() < 0.001, "ewma was {ewma}");
}

#[test]
fn sticky_selection_is_stable_per_key() {
    let pool = pool_with(
        PoolConfig::default(),
        vec![
            spec("1.1.1.1", 8080),
            spec("2.2.2.2", 8080),
            spec("3.3.3.3", 8080),
        ],
    );
    let first = pool.select(Strategy::Sticky, Some("tenant-a")).expect("a");
    for _ in 0..16 {
        let again = pool.select(Strategy::Sticky, Some("tenant-a")).expect("a");
        assert_eq!(first.id, again.id);
    }
}

#[test]
fn select_filtered_skips_entries_the_caller_rejects() {
    let pool = pool_with(
        PoolConfig::default(),
        vec![
            spec_with(ProxyScheme::Https, "1.1.1.1", 443),
            spec_with(ProxyScheme::Http, "2.2.2.2", 8080),
        ],
    );
    for _ in 0..8 {
        let selected = pool
            .select_filtered(Strategy::RoundRobin, None, |spec| {
                spec.scheme != ProxyScheme::Https
            })
            .expect("selection");
        assert_eq!(selected.spec.scheme, ProxyScheme::Http);
    }

    assert!(
        pool.select_filtered(Strategy::RoundRobin, None, |_| false)
            .is_none(),
        "filter that accepts nothing must yield no selection"
    );
}

#[test]
fn least_latency_prefers_the_fastest_successful_entry() {
    let pool = pool_with(
        PoolConfig::default(),
        vec![
            spec("1.1.1.1", 8080),
            spec("2.2.2.2", 8080),
            spec("3.3.3.3", 8080),
        ],
    );
    pool.report_success(id_of(&pool, "1.1.1.1"), Duration::from_millis(900));
    pool.report_success(id_of(&pool, "2.2.2.2"), Duration::from_millis(80));
    let fast = id_of(&pool, "2.2.2.2");

    for _ in 0..8 {
        let selected = pool
            .select(Strategy::LeastLatency, None)
            .expect("selection");
        assert_eq!(selected.id, fast);
    }
}

#[test]
fn snapshot_ranks_by_score() {
    let pool = pool_with(
        PoolConfig::default(),
        vec![
            spec("1.1.1.1", 8080),
            spec("2.2.2.2", 8080),
            spec("3.3.3.3", 8080),
        ],
    );
    pool.report_success(id_of(&pool, "1.1.1.1"), Duration::from_millis(600));
    pool.report_success(id_of(&pool, "2.2.2.2"), Duration::from_millis(40));
    pool.report_failure(id_of(&pool, "3.3.3.3"), "reset");

    let ranked = pool.snapshot(3);
    assert_eq!(ranked.len(), 3);
    assert_eq!(ranked[0].host, "2.2.2.2", "fastest wins");
    assert_eq!(ranked[2].host, "3.3.3.3", "failing entry ranks last");
    assert!(ranked[0].score > ranked[1].score);
    assert!(ranked[1].score > ranked[2].score);
}

#[test]
fn snapshot_respects_the_limit() {
    let pool = pool_with(
        PoolConfig::default(),
        vec![spec("1.1.1.1", 8080), spec("2.2.2.2", 8080)],
    );
    assert_eq!(pool.snapshot(1).len(), 1);
    assert_eq!(pool.snapshot(0).len(), 0);
}

#[test]
fn take_for_validation_prefers_untested_and_skips_unusable() {
    let cfg = PoolConfig {
        cooldown_secs: 300,
        ..PoolConfig::default()
    };
    let pool = pool_with(
        cfg,
        vec![
            spec("1.1.1.1", 8080),
            spec("2.2.2.2", 8080),
            spec("3.3.3.3", 8080),
        ],
    );
    pool.report_success(id_of(&pool, "2.2.2.2"), Duration::from_millis(90));
    pool.report_failure(id_of(&pool, "3.3.3.3"), "timeout");

    let batch = pool.take_for_validation(16, Duration::from_secs(3_600));
    assert_eq!(batch.len(), 1, "only the untested entry is due");
    assert_eq!(batch[0].spec.host, "1.1.1.1");

    // With no staleness window every healthy entry is due again, and cooling
    // entries stay out.
    let batch = pool.take_for_validation(16, Duration::from_secs(0));
    let hosts: Vec<&str> = batch.iter().map(|item| item.spec.host.as_str()).collect();
    assert_eq!(hosts, ["1.1.1.1", "2.2.2.2"]);

    let capped = pool.take_for_validation(1, Duration::from_secs(0));
    assert_eq!(capped.len(), 1);
}

#[test]
fn sweep_purges_disabled_entries() {
    let cfg = PoolConfig {
        max_failures: 1,
        cooldown_secs: 0,
        ..PoolConfig::default()
    };
    let pool = pool_with(
        cfg,
        vec![
            spec("1.1.1.1", 8080),
            spec("2.2.2.2", 8080),
            spec("3.3.3.3", 8080),
        ],
    );
    let dead = id_of(&pool, "2.2.2.2");
    pool.report_failure(dead, "reset");
    pool.report_failure(dead, "reset");
    assert_eq!(pool.counts().disabled, 1);

    assert_eq!(pool.sweep(), 1);
    assert_eq!(pool.len(), 2);
    let hosts: Vec<String> = pool.snapshot(8).into_iter().map(|v| v.host).collect();
    assert!(!hosts.contains(&"2.2.2.2".to_string()));

    assert_eq!(pool.sweep(), 0, "second sweep has nothing to do");
}

#[test]
fn sweep_to_trims_the_worst_scores_first() {
    let pool = pool_with(
        PoolConfig::default(),
        vec![
            spec("1.1.1.1", 8080),
            spec("2.2.2.2", 8080),
            spec("3.3.3.3", 8080),
            spec("4.4.4.4", 8080),
        ],
    );
    pool.report_success(id_of(&pool, "1.1.1.1"), Duration::from_millis(100));
    pool.report_success(id_of(&pool, "2.2.2.2"), Duration::from_millis(200));
    let middling = id_of(&pool, "3.3.3.3");
    pool.report_success(middling, Duration::from_millis(100));
    pool.report_failure(middling, "sometimes down");
    pool.report_failure(id_of(&pool, "4.4.4.4"), "down");

    assert_eq!(pool.sweep_to(2), 2);
    assert_eq!(pool.len(), 2);
    let hosts: Vec<String> = pool.snapshot(8).into_iter().map(|v| v.host).collect();
    assert!(hosts.contains(&"1.1.1.1".to_string()));
    assert!(hosts.contains(&"2.2.2.2".to_string()));
}

#[test]
fn remove_and_clear_report_what_they_dropped() {
    let pool = pool_with(
        PoolConfig::default(),
        vec![spec("1.1.1.1", 8080), spec("2.2.2.2", 8080)],
    );
    let first = id_of(&pool, "1.1.1.1");

    assert!(pool.remove(first));
    assert!(!pool.remove(first), "removing twice is a no-op");
    assert_eq!(pool.len(), 1);

    // The index has to survive removal: the remaining entry still dedupes.
    let again = pool.merge(vec![spec("2.2.2.2", 8080), spec("1.1.1.1", 8080)]);
    assert_eq!(again.duplicates, 1);
    assert_eq!(again.added, 1);

    assert_eq!(pool.clear(), 2);
    assert!(pool.is_empty());
}

#[test]
fn default_stats_score_half_and_rank_mid() {
    let fresh = ProxyStats::default();
    let score = free_proxy_gateway::pool::score_of(&fresh);
    assert!((score - 49.998).abs() < 0.01, "score was {score}");

    let proven = ProxyStats {
        attempts: 4,
        successes: 4,
        latency_ewma_ms: 50.0,
        ..ProxyStats::default()
    };
    assert!(free_proxy_gateway::pool::score_of(&proven) > score);
}
