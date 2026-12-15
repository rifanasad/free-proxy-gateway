//! Application state and process lifecycle.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;
use tokio::sync::Mutex as AsyncMutex;

use crate::cache::ResponseCache;
use crate::config::Config;
use crate::error::Result;
use crate::fetcher::Fetcher;
use crate::metrics::Metrics;
use crate::model::now_unix;
use crate::pool::Pool;
use crate::sources::{self, SourceFetcher, SourceReport};
use crate::validate::Validator;

/// Shared state for every handler and background task.
#[derive(Clone)]
pub struct AppState {
    /// Effective configuration.
    pub cfg: Arc<Config>,
    /// Proxy pool.
    pub pool: Arc<Pool>,
    /// Fetch engine.
    pub fetcher: Arc<Fetcher>,
    /// Counters.
    pub metrics: Arc<Metrics>,
    /// Response cache.
    pub cache: Arc<ResponseCache>,
    /// List downloader.
    pub sources: Arc<SourceFetcher>,
    /// Proxy prober.
    pub validator: Arc<Validator>,
    /// Refresh coordinator.
    pub refresher: Arc<Refresher>,
    /// Process start.
    pub started: Instant,
}

impl AppState {
    /// Wire every component together.
    pub fn new(cfg: Config) -> Result<Self> {
        let pool = Pool::new(cfg.pool.clone());
        let metrics = Arc::new(Metrics::default());
        let cache = Arc::new(ResponseCache::new(
            cfg.cache_ttl(),
            cfg.cache.max_entries,
            cfg.cache.enabled,
        ));
        let fetcher = Arc::new(Fetcher::new(
            cfg.fetch.clone(),
            Arc::clone(&pool),
            Arc::clone(&metrics),
            Arc::clone(&cache),
        )?);
        let sources = Arc::new(SourceFetcher::new(
            cfg.fetch_timeout(),
            &cfg.fetch.user_agent,
        )?);
        let validator = Arc::new(Validator::new(
            cfg.pool.judge_url.clone(),
            cfg.validate_timeout(),
            cfg.fetch.user_agent.clone(),
        )?);
        Ok(Self {
            cfg: Arc::new(cfg),
            pool,
            fetcher,
            metrics,
            cache,
            sources,
            validator,
            refresher: Arc::new(Refresher::new()),
            started: Instant::now(),
        })
    }

    /// Seconds since process start.
    pub fn uptime_secs(&self) -> u64 {
        self.started.elapsed().as_secs()
    }
}

/// Outcome of one discovery plus validation pass.
#[derive(Debug, Clone, Serialize)]
pub struct RefreshReport {
    /// Unix seconds when the pass started.
    pub started_unix: u64,
    /// Wall-clock milliseconds.
    pub duration_ms: u64,
    /// Per-source results.
    pub sources: Vec<SourceReport>,
    /// Candidates discovered across all sources.
    pub discovered: usize,
    /// New entries added to the pool.
    pub added: usize,
    /// Candidates already tracked.
    pub duplicates: usize,
    /// Candidates probed.
    pub probed: usize,
    /// Probes that carried traffic.
    pub alive: usize,
    /// Probes that failed.
    pub dead: usize,
    /// Pool size after the pass.
    pub pool_total: usize,
    /// Healthy entries after the pass.
    pub pool_healthy: usize,
}

/// Serialises refresh passes and remembers the last one.
pub struct Refresher {
    gate: AsyncMutex<()>,
    last: Mutex<Option<RefreshReport>>,
}

impl Refresher {
    /// Empty refresher.
    pub fn new() -> Self {
        Self {
            gate: AsyncMutex::new(()),
            last: Mutex::new(None),
        }
    }

    /// Last completed pass, if any.
    pub fn last(&self) -> Option<RefreshReport> {
        self.last.lock().ok().and_then(|last| last.clone())
    }

    /// Download every source, merge, probe, sweep, and report.
    ///
    /// Concurrent callers serialise on an async mutex: one pass at a time,
    /// the rest wait and then run their own pass. That is the intended cost of
    /// an explicit refresh request.
    pub async fn run(&self, state: &AppState) -> RefreshReport {
        let _guard = self.gate.lock().await;
        let started = Instant::now();
        let started_unix = now_unix();

        let (specs, source_reports) =
            sources::collect(&state.cfg.pool.sources, &state.sources, 4).await;
        let merge = state.pool.merge(specs);

        let candidates = state
            .pool
            .take_for_validation(state.cfg.pool.validate_batch, Duration::from_secs(1_800));
        let mut id_by_key = std::collections::HashMap::with_capacity(candidates.len());
        for candidate in &candidates {
            id_by_key.insert(candidate.spec.key(), candidate.id);
        }
        let specs_to_probe: Vec<_> = candidates.iter().map(|c| c.spec.clone()).collect();
        let probed = specs_to_probe.len();
        let outcomes = state
            .validator
            .probe_many(specs_to_probe, state.cfg.pool.validate_concurrency)
            .await;

        let mut alive = 0_usize;
        let mut dead = 0_usize;
        for (spec, outcome) in outcomes {
            let Some(id) = id_by_key.get(&spec.key()).copied() else {
                continue;
            };
            if outcome.alive {
                state
                    .pool
                    .report_success(id, Duration::from_millis(outcome.latency_ms));
                alive += 1;
            } else {
                let reason = outcome
                    .error
                    .clone()
                    .unwrap_or_else(|| "probe failed".to_string());
                state.pool.report_failure(id, &reason);
                dead += 1;
            }
        }
        state.pool.sweep();

        let counts = state.pool.counts();
        Metrics::inc(&state.metrics.refreshes);
        if merge.added == 0 {
            Metrics::inc(&state.metrics.refresh_failures);
        }

        let report = RefreshReport {
            started_unix,
            duration_ms: started.elapsed().as_millis() as u64,
            sources: source_reports,
            discovered: merge.discovered,
            added: merge.added,
            duplicates: merge.duplicates,
            probed,
            alive,
            dead,
            pool_total: counts.total,
            pool_healthy: counts.healthy,
        };
        if let Ok(mut last) = self.last.lock() {
            *last = Some(report.clone());
        }
        report
    }
}

impl Default for Refresher {
    fn default() -> Self {
        Self::new()
    }
}

/// Bind both listeners and serve until a shutdown signal arrives.
pub async fn run(cfg: Config) -> Result<()> {
    let state = AppState::new(cfg)?;
    let bind = state.cfg.server.bind;
    let connect_bind = state.cfg.server.connect_bind;
    let router = crate::http::api::router(state.clone());
    let listener = tokio::net::TcpListener::bind(bind).await?;
    tracing::info!(%bind, "api listening");

    if let Some(address) = connect_bind {
        let connect_state = state.clone();
        tokio::spawn(async move {
            if let Err(err) = crate::http::connect::serve(address, connect_state).await {
                tracing::error!(error = %err, "connect listener stopped");
            }
        });
    }

    if state.cfg.pool.refresh_interval_secs > 0 {
        let worker = state.clone();
        tokio::spawn(async move { refresh_loop(worker).await });
    }

    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    tracing::info!("api stopped");
    Ok(())
}

async fn refresh_loop(state: AppState) {
    tokio::time::sleep(Duration::from_secs(1)).await;
    loop {
        let report = state.refresher.run(&state).await;
        tracing::info!(
            discovered = report.discovered,
            added = report.added,
            alive = report.alive,
            dead = report.dead,
            total = report.pool_total,
            elapsed_ms = report.duration_ms,
            "refresh finished"
        );
        let seconds = state.cfg.pool.refresh_interval_secs.max(30);
        tokio::time::sleep(Duration::from_secs(seconds)).await;
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut signal) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            signal.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
    tracing::info!("shutdown signal received");
}
