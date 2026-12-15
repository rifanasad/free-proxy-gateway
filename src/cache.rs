//! In-memory GET response cache.
//!
//! Free proxies are slow and flaky, so a short TTL cache in front of them is
//! the difference between "works" and "times out". Only successful `GET`
//! responses are stored, keyed by method and URL.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use bytes::Bytes;

/// One cached response.
#[derive(Debug, Clone)]
pub struct CachedResponse {
    /// Upstream status.
    pub status: u16,
    /// Response headers.
    pub headers: Vec<(String, String)>,
    /// Response body.
    pub body: Bytes,
    stored_at: Instant,
}

/// Cache counters.
#[derive(Debug, Clone, Copy, Default, serde::Serialize)]
pub struct CacheStats {
    /// Entries currently held.
    pub entries: usize,
    /// Lookups served from memory.
    pub hits: u64,
    /// Lookups that missed or had expired.
    pub misses: u64,
    /// Responses stored.
    pub stores: u64,
}

/// Bounded TTL cache.
#[derive(Debug)]
pub struct ResponseCache {
    ttl: Duration,
    max_entries: usize,
    enabled: bool,
    inner: Mutex<HashMap<String, CachedResponse>>,
    hits: AtomicU64,
    misses: AtomicU64,
    stores: AtomicU64,
}

impl ResponseCache {
    /// Build a cache. `max_entries` of zero disables storage.
    pub fn new(ttl: Duration, max_entries: usize, enabled: bool) -> Self {
        Self {
            ttl,
            max_entries,
            enabled: enabled && max_entries > 0,
            inner: Mutex::new(HashMap::new()),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            stores: AtomicU64::new(0),
        }
    }

    /// Whether the cache will store anything.
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Cache key for a request.
    pub fn key(method: &str, url: &str) -> String {
        format!("{} {url}", method.to_ascii_uppercase())
    }

    /// Look up a live entry.
    pub fn get(&self, key: &str) -> Option<CachedResponse> {
        if !self.enabled {
            return None;
        }
        let Ok(mut inner) = self.inner.lock() else {
            return None;
        };
        match inner.get(key) {
            Some(entry) if entry.stored_at.elapsed() <= self.ttl => {
                self.hits.fetch_add(1, Ordering::Relaxed);
                Some(entry.clone())
            }
            Some(_) => {
                inner.remove(key);
                self.misses.fetch_add(1, Ordering::Relaxed);
                None
            }
            None => {
                self.misses.fetch_add(1, Ordering::Relaxed);
                None
            }
        }
    }

    /// Store a response, evicting the oldest entry when full.
    pub fn put(&self, key: String, status: u16, headers: Vec<(String, String)>, body: Bytes) {
        if !self.enabled {
            return;
        }
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        if inner.len() >= self.max_entries {
            inner.retain(|_, entry| entry.stored_at.elapsed() <= self.ttl);
            if inner.len() >= self.max_entries {
                if let Some(oldest) = inner
                    .iter()
                    .min_by_key(|(_, entry)| entry.stored_at)
                    .map(|(key, _)| key.clone())
                {
                    inner.remove(&oldest);
                }
            }
        }
        inner.insert(
            key,
            CachedResponse {
                status,
                headers,
                body,
                stored_at: Instant::now(),
            },
        );
        self.stores.fetch_add(1, Ordering::Relaxed);
    }

    /// Current counters.
    pub fn stats(&self) -> CacheStats {
        let entries = self
            .inner
            .lock()
            .map(|inner| inner.len())
            .unwrap_or_default();
        CacheStats {
            entries,
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            stores: self.stores.load(Ordering::Relaxed),
        }
    }

    /// Flush everything.
    pub fn clear(&self) -> usize {
        match self.inner.lock() {
            Ok(mut inner) => {
                let removed = inner.len();
                inner.clear();
                removed
            }
            Err(_) => 0,
        }
    }
}
