//! Prometheus metrics.
//!
//! Counters are process-local atomics; pool gauges are read from the pool at
//! scrape time so there is a single source of truth.

use std::sync::atomic::{AtomicU64, Ordering};

use crate::cache::CacheStats;
use crate::pool::PoolCounts;

/// Process-wide counters.
#[derive(Debug, Default)]
pub struct Metrics {
    /// Every HTTP request that reached the router.
    pub http_requests: AtomicU64,
    /// Requests to `/v1/fetch`.
    pub fetch_requests: AtomicU64,
    /// Successful fetches.
    pub fetch_success: AtomicU64,
    /// Failed fetches.
    pub fetch_errors: AtomicU64,
    /// Proxy attempts, successful or not.
    pub proxy_attempts: AtomicU64,
    /// Proxy attempts that returned a response.
    pub proxy_success: AtomicU64,
    /// Proxy attempts that failed at the transport level.
    pub proxy_failure: AtomicU64,
    /// Tunnel connections accepted.
    pub tunnel_connects: AtomicU64,
    /// Tunnel connections that failed.
    pub tunnel_errors: AtomicU64,
    /// Refresh passes completed.
    pub refreshes: AtomicU64,
    /// Refresh passes that discovered nothing.
    pub refresh_failures: AtomicU64,
    /// Requests currently being served.
    pub inflight: AtomicU64,
}

impl Metrics {
    /// Increment a counter by one.
    pub fn inc(counter: &AtomicU64) {
        counter.fetch_add(1, Ordering::Relaxed);
    }

    /// Increment a counter by an arbitrary amount.
    pub fn add(counter: &AtomicU64, value: u64) {
        counter.fetch_add(value, Ordering::Relaxed);
    }

    /// Render the Prometheus text exposition format.
    pub fn render(&self, pool: &PoolCounts, cache: &CacheStats, uptime_secs: u64) -> String {
        let mut out = String::with_capacity(2048);
        out.push_str("# HELP fpg_info Build identity.\n");
        out.push_str("# TYPE fpg_info gauge\n");
        let version = crate::VERSION;
        out.push_str(&format!("fpg_info{{version=\"{version}\"}} 1\n"));
        out.push_str("# HELP fpg_uptime_seconds Seconds since process start.\n");
        out.push_str("# TYPE fpg_uptime_seconds gauge\n");
        out.push_str(&format!("fpg_uptime_seconds {uptime_secs}\n"));

        push_counter(
            &mut out,
            "fpg_http_requests_total",
            "HTTP requests handled.",
            &self.http_requests,
        );
        push_counter(
            &mut out,
            "fpg_fetch_requests_total",
            "Fetch requests.",
            &self.fetch_requests,
        );
        push_counter(
            &mut out,
            "fpg_fetch_success_total",
            "Successful fetches.",
            &self.fetch_success,
        );
        push_counter(
            &mut out,
            "fpg_fetch_errors_total",
            "Failed fetches.",
            &self.fetch_errors,
        );
        push_counter(
            &mut out,
            "fpg_proxy_attempts_total",
            "Proxy attempts.",
            &self.proxy_attempts,
        );
        push_counter(
            &mut out,
            "fpg_proxy_success_total",
            "Proxy attempts that answered.",
            &self.proxy_success,
        );
        push_counter(
            &mut out,
            "fpg_proxy_failure_total",
            "Proxy attempts that failed.",
            &self.proxy_failure,
        );
        push_counter(
            &mut out,
            "fpg_tunnel_connects_total",
            "Tunnel connections.",
            &self.tunnel_connects,
        );
        push_counter(
            &mut out,
            "fpg_tunnel_errors_total",
            "Tunnel failures.",
            &self.tunnel_errors,
        );
        push_counter(
            &mut out,
            "fpg_refreshes_total",
            "Refresh passes.",
            &self.refreshes,
        );
        push_counter(
            &mut out,
            "fpg_refresh_failures_total",
            "Refresh passes with no result.",
            &self.refresh_failures,
        );

        out.push_str("# HELP fpg_inflight_requests Requests in flight.\n");
        out.push_str("# TYPE fpg_inflight_requests gauge\n");
        out.push_str(&format!(
            "fpg_inflight_requests {}\n",
            self.inflight.load(Ordering::Relaxed)
        ));

        out.push_str("# HELP fpg_pool_proxies Tracked proxies by state.\n");
        out.push_str("# TYPE fpg_pool_proxies gauge\n");
        let PoolCounts {
            healthy,
            untested,
            cooling,
            disabled,
            total,
        } = *pool;
        out.push_str(&format!(
            "fpg_pool_proxies{{state=\"healthy\"}} {healthy}\n"
        ));
        out.push_str(&format!(
            "fpg_pool_proxies{{state=\"untested\"}} {untested}\n"
        ));
        out.push_str(&format!(
            "fpg_pool_proxies{{state=\"cooling\"}} {cooling}\n"
        ));
        out.push_str(&format!(
            "fpg_pool_proxies{{state=\"disabled\"}} {disabled}\n"
        ));
        out.push_str(&format!("fpg_pool_proxies{{state=\"total\"}} {total}\n"));

        let CacheStats {
            entries,
            hits,
            misses,
            ..
        } = *cache;
        out.push_str("# HELP fpg_cache_hits_total Cache hits.\n");
        out.push_str("# TYPE fpg_cache_hits_total counter\n");
        out.push_str(&format!("fpg_cache_hits_total {hits}\n"));
        out.push_str("# HELP fpg_cache_misses_total Cache misses.\n");
        out.push_str("# TYPE fpg_cache_misses_total counter\n");
        out.push_str(&format!("fpg_cache_misses_total {misses}\n"));
        out.push_str("# HELP fpg_cache_entries Cached responses.\n");
        out.push_str("# TYPE fpg_cache_entries gauge\n");
        out.push_str(&format!("fpg_cache_entries {entries}\n"));

        out
    }
}

fn push_counter(out: &mut String, name: &str, help: &str, counter: &AtomicU64) {
    out.push_str(&format!("# HELP {name} {help}\n"));
    out.push_str(&format!("# TYPE {name} counter\n"));
    out.push_str(&format!("{name} {}\n", counter.load(Ordering::Relaxed)));
}
