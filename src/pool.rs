//! Proxy pool: storage, scoring, selection and health accounting.

use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use rand::Rng;
use serde::Serialize;

use crate::config::PoolConfig;
use crate::model::{now_unix, ProxyScheme, ProxySpec, ProxyState, Strategy};

/// Counters and derived health for one proxy.
#[derive(Debug, Clone, Serialize)]
pub struct ProxyStats {
    /// Attempts recorded, successful or not.
    pub attempts: u64,
    /// Successful attempts.
    pub successes: u64,
    /// Failed attempts.
    pub failures: u64,
    /// Failures since the last success.
    pub consecutive_failures: u32,
    /// Exponential moving average of successful latency.
    pub latency_ewma_ms: f64,
    /// Unix seconds of the last success.
    pub last_ok_unix: Option<u64>,
    /// Last failure text, cleared on success.
    pub last_error: Option<String>,
    /// Unix seconds until which the entry is excluded.
    pub cooldown_until_unix: u64,
}

impl Default for ProxyStats {
    fn default() -> Self {
        Self {
            attempts: 0,
            successes: 0,
            failures: 0,
            consecutive_failures: 0,
            latency_ewma_ms: 0.0,
            last_ok_unix: None,
            last_error: None,
            cooldown_until_unix: 0,
        }
    }
}

/// One pool member.
#[derive(Debug, Clone)]
pub struct ProxyEntry {
    /// Stable id, assigned on insertion.
    pub id: u64,
    /// Proxy identity.
    pub spec: ProxySpec,
    /// Health counters.
    pub stats: ProxyStats,
}

impl ProxyEntry {
    fn state(&self, cfg: &PoolConfig, now: u64) -> ProxyState {
        state_of(cfg, &self.stats, now)
    }

    fn view(&self, cfg: &PoolConfig, now: u64) -> ProxyView {
        ProxyView {
            id: self.id,
            url: self.spec.redacted_url(),
            scheme: self.spec.scheme,
            host: self.spec.host.clone(),
            port: self.spec.port,
            source: self.spec.source.clone(),
            state: self.state(cfg, now),
            score: score_of(&self.stats),
            stats: self.stats.clone(),
        }
    }
}

/// Public snapshot of one entry.
#[derive(Debug, Clone, Serialize)]
pub struct ProxyView {
    /// Pool id.
    pub id: u64,
    /// Proxy URL without credentials.
    pub url: String,
    /// Transport.
    pub scheme: ProxyScheme,
    /// Host.
    pub host: String,
    /// Port.
    pub port: u16,
    /// List URL the entry came from.
    pub source: String,
    /// Derived state.
    pub state: ProxyState,
    /// Ranking score, higher is better.
    pub score: f64,
    /// Raw counters.
    pub stats: ProxyStats,
}

/// Aggregate pool counters.
#[derive(Debug, Clone, Copy, Serialize, Default)]
pub struct PoolCounts {
    /// Total tracked entries.
    pub total: usize,
    /// Entries with at least one success and no cooldown.
    pub healthy: usize,
    /// Entries never validated.
    pub untested: usize,
    /// Entries in cooldown.
    pub cooling: usize,
    /// Entries past the failure budget.
    pub disabled: usize,
}

/// Result of merging a discovery batch into the pool.
#[derive(Debug, Clone, Copy, Serialize, Default)]
pub struct MergeOutcome {
    /// Candidates presented.
    pub discovered: usize,
    /// New entries accepted.
    pub added: usize,
    /// Candidates already tracked.
    pub duplicates: usize,
    /// Candidates refused because the pool is full.
    pub rejected_capacity: usize,
}

/// Snapshot of one selected proxy, cheap to clone per request.
#[derive(Debug, Clone)]
pub struct Selected {
    /// Pool id.
    pub id: u64,
    /// Proxy identity.
    pub spec: ProxySpec,
}

/// The pool. Reads take `RwLock` read access and never await.
pub struct Pool {
    cfg: PoolConfig,
    inner: RwLock<Inner>,
    cursor: AtomicU64,
    next_id: AtomicU64,
}

#[derive(Default)]
struct Inner {
    entries: Vec<ProxyEntry>,
    index: HashMap<String, usize>,
}

impl Inner {
    fn rebuild_index(&mut self) {
        self.index.clear();
        for (position, entry) in self.entries.iter().enumerate() {
            self.index.insert(entry.spec.key(), position);
        }
    }
}

impl std::fmt::Debug for Pool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pool").field("len", &self.len()).finish()
    }
}

impl Pool {
    /// Build an empty pool.
    pub fn new(cfg: PoolConfig) -> Arc<Self> {
        Arc::new(Self {
            cfg,
            inner: RwLock::new(Inner::default()),
            cursor: AtomicU64::new(0),
            next_id: AtomicU64::new(1),
        })
    }

    /// Configuration in force.
    pub fn config(&self) -> &PoolConfig {
        &self.cfg
    }

    /// Number of tracked entries.
    pub fn len(&self) -> usize {
        self.inner
            .read()
            .map(|inner| inner.entries.len())
            .unwrap_or(0)
    }

    /// True when nothing is tracked.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Add newly discovered proxies, de-duplicating by key.
    ///
    /// A duplicate in the `Disabled` state is reset: lists republish the same
    /// addresses, and a proxy that failed an hour ago deserves a fresh probe
    /// once the next refresh cycle arrives.
    pub fn merge(&self, specs: Vec<ProxySpec>) -> MergeOutcome {
        let mut outcome = MergeOutcome {
            discovered: specs.len(),
            ..MergeOutcome::default()
        };
        let Ok(mut inner) = self.inner.write() else {
            return outcome;
        };
        let now = now_unix();
        for spec in specs {
            let key = spec.key();
            let existing = inner.index.get(&key).copied();
            if let Some(position) = existing {
                outcome.duplicates += 1;
                let revive = {
                    let entry = &inner.entries[position];
                    state_of(&self.cfg, &entry.stats, now) == ProxyState::Disabled
                };
                if revive {
                    if let Some(entry) = inner.entries.get_mut(position) {
                        entry.stats = ProxyStats::default();
                    }
                }
                continue;
            }
            if inner.entries.len() >= self.cfg.max_proxies {
                outcome.rejected_capacity += 1;
                continue;
            }
            let id = self.next_id.fetch_add(1, Ordering::Relaxed);
            let position = inner.entries.len();
            inner.entries.push(ProxyEntry {
                id,
                spec: spec.clone(),
                stats: ProxyStats::default(),
            });
            inner.index.insert(key, position);
            outcome.added += 1;
        }
        outcome
    }

    /// Pick a proxy according to `strategy`.
    ///
    /// Returns `None` when no entry is eligible.
    pub fn select(&self, strategy: Strategy, key: Option<&str>) -> Option<Selected> {
        self.select_filtered(strategy, key, |_| true)
    }

    /// Pick a proxy, excluding entries the caller cannot use.
    ///
    /// The `CONNECT` listener passes a filter that drops HTTPS proxies: a raw
    /// tunnel would have to terminate TLS to the proxy itself, which the fetch
    /// path already does through `reqwest`.
    pub fn select_filtered<F>(
        &self,
        strategy: Strategy,
        key: Option<&str>,
        allow: F,
    ) -> Option<Selected>
    where
        F: Fn(&ProxySpec) -> bool,
    {
        let inner = self.inner.read().ok()?;
        if inner.entries.is_empty() {
            return None;
        }
        let now = now_unix();
        let eligible: Vec<&ProxyEntry> = inner
            .entries
            .iter()
            .filter(|entry| entry.state(&self.cfg, now).is_eligible())
            .filter(|entry| allow(&entry.spec))
            .collect();
        if eligible.is_empty() {
            return None;
        }
        let position = match strategy {
            Strategy::RoundRobin => {
                let tick = self.cursor.fetch_add(1, Ordering::Relaxed);
                (tick as usize) % eligible.len()
            }
            Strategy::LeastLatency => {
                let mut best: Option<(usize, f64)> = None;
                for (index, entry) in eligible.iter().enumerate() {
                    if entry.stats.successes == 0 {
                        continue;
                    }
                    let latency = entry.stats.latency_ewma_ms;
                    match best {
                        Some((_, current)) if latency >= current => {}
                        _ => best = Some((index, latency)),
                    }
                }
                best.map(|(index, _)| index).unwrap_or(0)
            }
            Strategy::Random => rand::thread_rng().gen_range(0..eligible.len()),
            Strategy::Sticky => {
                let mut hasher = DefaultHasher::new();
                key.unwrap_or_default().hash(&mut hasher);
                (hasher.finish() as usize) % eligible.len()
            }
        };
        let entry = eligible[position];
        Some(Selected {
            id: entry.id,
            spec: entry.spec.clone(),
        })
    }

    /// Record a successful use.
    pub fn report_success(&self, id: u64, latency: Duration) {
        let Ok(mut inner) = self.inner.write() else {
            return;
        };
        let Some(entry) = inner.entries.iter_mut().find(|entry| entry.id == id) else {
            return;
        };
        let millis = latency.as_secs_f64() * 1000.0;
        entry.stats.attempts = entry.stats.attempts.saturating_add(1);
        entry.stats.successes = entry.stats.successes.saturating_add(1);
        entry.stats.consecutive_failures = 0;
        entry.stats.cooldown_until_unix = 0;
        entry.stats.last_ok_unix = Some(now_unix());
        entry.stats.latency_ewma_ms = if entry.stats.latency_ewma_ms <= 0.0 {
            millis
        } else {
            0.7 * entry.stats.latency_ewma_ms + 0.3 * millis
        };
        entry.stats.last_error = None;
    }

    /// Record a failed use and apply exponential cooldown.
    pub fn report_failure(&self, id: u64, reason: &str) {
        let Ok(mut inner) = self.inner.write() else {
            return;
        };
        let base = self.cfg.cooldown_secs as f64;
        let cap = 1_800.0_f64;
        let Some(entry) = inner.entries.iter_mut().find(|entry| entry.id == id) else {
            return;
        };
        entry.stats.attempts = entry.stats.attempts.saturating_add(1);
        entry.stats.failures = entry.stats.failures.saturating_add(1);
        entry.stats.consecutive_failures = entry.stats.consecutive_failures.saturating_add(1);
        entry.stats.last_error = Some(truncate(reason, 240));
        let exponent = entry.stats.consecutive_failures.saturating_sub(1).min(6);
        let cooldown = (base * 2.0_f64.powi(exponent as i32)).min(cap);
        entry.stats.cooldown_until_unix = now_unix().saturating_add(cooldown as u64);
    }

    /// Remove one entry by id.
    pub fn remove(&self, id: u64) -> bool {
        let Ok(mut inner) = self.inner.write() else {
            return false;
        };
        let before = inner.entries.len();
        inner.entries.retain(|entry| entry.id != id);
        if inner.entries.len() == before {
            return false;
        }
        inner.rebuild_index();
        true
    }

    /// Drop every entry.
    pub fn clear(&self) -> usize {
        let Ok(mut inner) = self.inner.write() else {
            return 0;
        };
        let removed = inner.entries.len();
        inner.entries.clear();
        inner.index.clear();
        removed
    }

    /// Entries worth probing on this refresh: never-tested first, then
    /// healthy entries whose last success is older than `stale_after`.
    pub fn take_for_validation(&self, limit: usize, stale_after: Duration) -> Vec<Selected> {
        let Ok(inner) = self.inner.read() else {
            return Vec::new();
        };
        let now = now_unix();
        let stale_before = now.saturating_sub(stale_after.as_secs());
        let mut chosen = Vec::new();
        for entry in &inner.entries {
            if chosen.len() >= limit {
                break;
            }
            let state = entry.state(&self.cfg, now);
            let wants_probe = match state {
                ProxyState::Untested => true,
                ProxyState::Healthy => entry
                    .stats
                    .last_ok_unix
                    .map(|last| last <= stale_before)
                    .unwrap_or(true),
                ProxyState::Cooling | ProxyState::Disabled => false,
            };
            if wants_probe {
                chosen.push(Selected {
                    id: entry.id,
                    spec: entry.spec.clone(),
                });
            }
        }
        chosen
    }

    /// Counts by state.
    pub fn counts(&self) -> PoolCounts {
        let Ok(inner) = self.inner.read() else {
            return PoolCounts::default();
        };
        let now = now_unix();
        let mut counts = PoolCounts {
            total: inner.entries.len(),
            ..PoolCounts::default()
        };
        for entry in &inner.entries {
            match entry.state(&self.cfg, now) {
                ProxyState::Healthy => counts.healthy += 1,
                ProxyState::Untested => counts.untested += 1,
                ProxyState::Cooling => counts.cooling += 1,
                ProxyState::Disabled => counts.disabled += 1,
            }
        }
        counts
    }

    /// Entries ranked by score, best first.
    pub fn snapshot(&self, limit: usize) -> Vec<ProxyView> {
        let Ok(inner) = self.inner.read() else {
            return Vec::new();
        };
        let now = now_unix();
        let mut views: Vec<ProxyView> = inner
            .entries
            .iter()
            .map(|entry| entry.view(&self.cfg, now))
            .collect();
        views.sort_by(|left, right| {
            right
                .score
                .partial_cmp(&left.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        views.truncate(limit);
        views
    }

    /// Maintenance pass: drop entries that exhausted their failure budget, then
    /// trim back to `max_proxies` by score.
    ///
    /// `merge` revives a disabled entry when a list republishes it, but an
    /// address that stays dead never comes back. Left in place it holds a
    /// capacity slot forever and crowds out newly discovered candidates, so the
    /// sweep is what lets the pool recycle.
    pub fn sweep(&self) -> usize {
        self.sweep_to(self.cfg.max_proxies)
    }

    /// Same as [`Pool::sweep`] but with an explicit capacity.
    pub fn sweep_to(&self, capacity: usize) -> usize {
        let Ok(mut inner) = self.inner.write() else {
            return 0;
        };
        let now = now_unix();
        let before = inner.entries.len();
        inner
            .entries
            .retain(|entry| state_of(&self.cfg, &entry.stats, now) != ProxyState::Disabled);
        if inner.entries.len() > capacity {
            // Highest score wins; ties keep the earlier entry so sweep is stable.
            inner.entries.sort_by(|left, right| {
                score_of(&right.stats)
                    .partial_cmp(&score_of(&left.stats))
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            inner.entries.truncate(capacity);
        }
        let removed = before - inner.entries.len();
        if removed > 0 {
            inner.rebuild_index();
        }
        removed
    }
}

/// Ranking score in `0..=100`: success rate dominates, latency breaks ties.
pub fn score_of(stats: &ProxyStats) -> f64 {
    let attempts = stats.attempts as f64;
    let rate = (stats.successes as f64 + 1.0) / (attempts + 2.0);
    let latency = stats.latency_ewma_ms.max(1.0);
    let penalty = (latency / 500.0).min(20.0);
    (100.0 * rate - penalty).clamp(0.0, 100.0)
}

/// Derive the lifecycle state from counters.
pub fn state_of(cfg: &PoolConfig, stats: &ProxyStats, now: u64) -> ProxyState {
    if stats.consecutive_failures > cfg.max_failures {
        ProxyState::Disabled
    } else if stats.cooldown_until_unix > now {
        ProxyState::Cooling
    } else if stats.successes > 0 {
        ProxyState::Healthy
    } else {
        ProxyState::Untested
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(host: &str, port: u16) -> ProxySpec {
        ProxySpec::new(ProxyScheme::Http, host, port, "test").expect("spec")
    }

    #[test]
    fn score_prefers_success_and_speed() {
        let fast = ProxyStats {
            attempts: 10,
            successes: 10,
            latency_ewma_ms: 100.0,
            ..ProxyStats::default()
        };
        let slow = ProxyStats {
            attempts: 10,
            successes: 10,
            latency_ewma_ms: 4_000.0,
            ..ProxyStats::default()
        };
        let flaky = ProxyStats {
            attempts: 10,
            successes: 2,
            latency_ewma_ms: 100.0,
            ..ProxyStats::default()
        };

        assert!(score_of(&fast) > score_of(&slow));
        assert!(score_of(&fast) > score_of(&flaky));
    }

    #[test]
    fn round_robin_rotates_and_skips_cooling() {
        let pool = Pool::new(PoolConfig::default());
        pool.merge(vec![spec("1.2.3.4", 8080), spec("5.6.7.8", 8080)]);
        let first = pool.select(Strategy::RoundRobin, None).expect("first");
        let second = pool.select(Strategy::RoundRobin, None).expect("second");
        assert_ne!(first.id, second.id);

        pool.report_failure(second.id, "boom");
        for _ in 0..8 {
            let selected = pool.select(Strategy::RoundRobin, None).expect("selection");
            assert_eq!(selected.id, first.id, "cooling entry was selected");
        }
    }

    #[test]
    fn failure_budget_disables_entry() {
        let cfg = PoolConfig {
            max_failures: 2,
            cooldown_secs: 0,
            ..PoolConfig::default()
        };
        let pool = Pool::new(cfg);
        pool.merge(vec![spec("1.2.3.4", 8080)]);
        let id = pool
            .select(Strategy::RoundRobin, None)
            .expect("selection")
            .id;
        for _ in 0..3 {
            pool.report_failure(id, "boom");
        }
        let counts = pool.counts();
        assert_eq!(counts.disabled, 1);
        assert!(pool.select(Strategy::RoundRobin, None).is_none());
    }

    #[test]
    fn merging_twice_does_not_duplicate() {
        let pool = Pool::new(PoolConfig::default());
        let first = pool.merge(vec![spec("1.2.3.4", 8080)]);
        let second = pool.merge(vec![spec("1.2.3.4", 8080)]);
        assert_eq!(first.added, 1);
        assert_eq!(second.added, 0);
        assert_eq!(second.duplicates, 1);
        assert_eq!(pool.len(), 1);
    }

    #[test]
    fn sticky_selection_is_stable_per_key() {
        let pool = Pool::new(PoolConfig::default());
        pool.merge(vec![
            spec("1.2.3.4", 8080),
            spec("5.6.7.8", 8080),
            spec("9.9.9.9", 8080),
        ]);
        let first = pool.select(Strategy::Sticky, Some("tenant-a")).expect("a");
        let again = pool.select(Strategy::Sticky, Some("tenant-a")).expect("a");
        assert_eq!(first.id, again.id);
    }
}
