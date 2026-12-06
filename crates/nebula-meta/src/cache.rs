//! Composable Read-Through / Watch Fan-out Cache decorator (`CachedMetaStore`).
//!
//! Designed for 1,000–10,000+ GPU clusters:
//! - Maintains a reactive in-memory mirror of selected prefixes backed by a single
//!   upstream `watch_prefix` stream per prefix (with automatic snapshot resync on
//!   disconnect or compaction).
//! - Serves `get`, `list_prefix`, `list_prefix_snapshot`, and `watch_prefix` for
//!   synced prefixes directly from memory with O(1) upstream watch fan-out.
//! - Forwards all writes (`put`, `delete`, `compare_and_swap*`, leases) directly
//!   to the authoritative upstream `MetaStore`.
//! - When mounted behind `server::build_router`, turns `nebula-metad` into a
//!   stateless Watch Fan-out Proxy tier for large clusters.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use tokio::sync::{broadcast, Notify, RwLock};
use tokio_stream::wrappers::ReceiverStream;
use tokio_stream::StreamExt;

use crate::types::{MetaStore, WatchEvent, WatchStream};

const DEFAULT_CACHE_RING_CAPACITY: usize = 32_768;
const DEFAULT_CACHE_BROADCAST_CAPACITY: usize = 4_096;

#[derive(Debug, Clone)]
pub struct CacheConfig {
    /// Prefixes mirrored locally via upstream `list_prefix_snapshot` + `watch_prefix`.
    pub cached_prefixes: Vec<String>,
    /// Maximum historical events retained per cached store for downstream catch-up.
    pub event_ring_capacity: usize,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            cached_prefixes: vec![
                "/endpoints/".to_string(),
                "/placements/".to_string(),
                "/models/".to_string(),
                "/deployments/".to_string(),
                "/tenants/".to_string(),
            ],
            event_ring_capacity: DEFAULT_CACHE_RING_CAPACITY,
        }
    }
}

#[derive(Clone)]
pub struct CachedMetaStore {
    upstream: Arc<dyn MetaStore>,
    prefixes: Arc<Vec<String>>,
    mirrors: Arc<Vec<Arc<PrefixMirror>>>,
    _guard: Arc<ShutdownGuard>,
}

struct ShutdownGuard {
    cancel: Notify,
}

impl Drop for ShutdownGuard {
    fn drop(&mut self) {
        self.cancel.notify_waiters();
    }
}

struct PrefixMirror {
    prefix: String,
    state: RwLock<MirrorState>,
    tx: broadcast::Sender<WatchEvent>,
    synced_notify: Notify,
}

struct MirrorState {
    synced: bool,
    revision: u64,
    compacted_revision: u64,
    kv: BTreeMap<String, (Vec<u8>, u64)>,
    history: VecDeque<WatchEvent>,
    ring_capacity: usize,
}

impl MirrorState {
    fn new(ring_capacity: usize) -> Self {
        Self {
            synced: false,
            revision: 0,
            compacted_revision: 0,
            kv: BTreeMap::new(),
            history: VecDeque::new(),
            ring_capacity: ring_capacity.max(16),
        }
    }

    fn apply_event(&mut self, ev: WatchEvent) {
        if ev.revision > self.revision {
            self.revision = ev.revision;
        }
        match &ev.value {
            Some(val) => {
                self.kv.insert(ev.key.clone(), (val.clone(), ev.revision));
            }
            None => {
                self.kv.remove(&ev.key);
            }
        }
        if self.history.len() >= self.ring_capacity {
            if let Some(dropped) = self.history.pop_front() {
                self.compacted_revision = self.compacted_revision.max(dropped.revision);
            }
        }
        self.history.push_back(ev);
    }
}

impl CachedMetaStore {
    /// Start a reactive cache wrapping `upstream` for the configured prefixes.
    pub fn start(upstream: Arc<dyn MetaStore>, config: CacheConfig) -> Self {
        let mut prefixes = config.cached_prefixes;
        // Sort longest-first for deterministic matching.
        prefixes.sort_by_key(|b| std::cmp::Reverse(b.len()));
        prefixes.dedup();

        let guard = Arc::new(ShutdownGuard {
            cancel: Notify::new(),
        });

        let mut mirrors = Vec::with_capacity(prefixes.len());
        for prefix in &prefixes {
            let (tx, _rx) = broadcast::channel(DEFAULT_CACHE_BROADCAST_CAPACITY);
            let mirror = Arc::new(PrefixMirror {
                prefix: prefix.clone(),
                state: RwLock::new(MirrorState::new(config.event_ring_capacity)),
                tx,
                synced_notify: Notify::new(),
            });
            mirrors.push(mirror.clone());

            let upstream_clone = upstream.clone();
            let cancel_guard = guard.clone();
            tokio::spawn(async move {
                run_mirror_loop(upstream_clone, mirror, cancel_guard).await;
            });
        }

        Self {
            upstream,
            prefixes: Arc::new(prefixes),
            mirrors: Arc::new(mirrors),
            _guard: guard,
        }
    }

    /// Wait until all configured prefixes have completed at least one initial snapshot sync.
    pub async fn wait_initial_sync(&self, timeout: Duration) -> bool {
        let fut = async {
            for mirror in self.mirrors.iter() {
                loop {
                    let notified = mirror.synced_notify.notified();
                    if mirror.state.read().await.synced {
                        break;
                    }
                    notified.await;
                }
            }
        };
        tokio::time::timeout(timeout, fut).await.is_ok()
    }

    fn find_mirror(&self, key_or_prefix: &str) -> Option<&Arc<PrefixMirror>> {
        for (idx, p) in self.prefixes.iter().enumerate() {
            if key_or_prefix.starts_with(p) {
                return self.mirrors.get(idx);
            }
        }
        None
    }
}

async fn run_mirror_loop(
    upstream: Arc<dyn MetaStore>,
    mirror: Arc<PrefixMirror>,
    guard: Arc<ShutdownGuard>,
) {
    let mut backoff = Duration::from_millis(100);
    loop {
        let sync_res = tokio::select! {
            _ = guard.cancel.notified() => return,
            res = upstream.list_prefix_snapshot(&mirror.prefix) => res,
        };

        let (items, snap_rev) = match sync_res {
            Ok(v) => {
                backoff = Duration::from_millis(100);
                v
            }
            Err(e) => {
                tracing::warn!(prefix = %mirror.prefix, error = %e, "cache mirror snapshot failed");
                tokio::select! {
                    _ = guard.cancel.notified() => return,
                    _ = tokio::time::sleep(backoff) => {}
                }
                backoff = (backoff * 2).min(Duration::from_secs(5));
                continue;
            }
        };

        {
            let mut st = mirror.state.write().await;
            st.kv.clear();
            for (k, v, rev) in items {
                st.kv.insert(k, (v, rev));
            }
            st.revision = snap_rev;
            st.compacted_revision = snap_rev;
            st.history.clear();
            st.synced = true;
        }
        mirror.synced_notify.notify_waiters();

        let watch_res = tokio::select! {
            _ = guard.cancel.notified() => return,
            res = upstream.watch_prefix(&mirror.prefix, Some(snap_rev)) => res,
        };

        let mut stream = match watch_res {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(prefix = %mirror.prefix, error = %e, "cache mirror watch failed");
                tokio::select! {
                    _ = guard.cancel.notified() => return,
                    _ = tokio::time::sleep(backoff) => {}
                }
                backoff = (backoff * 2).min(Duration::from_secs(5));
                continue;
            }
        };

        loop {
            let next_ev = tokio::select! {
                _ = guard.cancel.notified() => return,
                ev = stream.next() => ev,
            };
            match next_ev {
                Some(ev) => {
                    {
                        let mut st = mirror.state.write().await;
                        st.apply_event(ev.clone());
                    }
                    let _ = mirror.tx.send(ev);
                }
                None => {
                    tracing::info!(prefix = %mirror.prefix, "cache mirror upstream watch ended; resyncing");
                    break;
                }
            }
        }
    }
}

#[async_trait::async_trait]
impl MetaStore for CachedMetaStore {
    async fn put(&self, key: &str, value: Vec<u8>, ttl_ms: Option<u64>) -> Result<u64> {
        self.upstream.put(key, value, ttl_ms).await
    }

    async fn get(&self, key: &str) -> Result<Option<(Vec<u8>, u64)>> {
        if let Some(mirror) = self.find_mirror(key) {
            let st = mirror.state.read().await;
            if st.synced {
                return Ok(st.kv.get(key).map(|(v, rev)| (v.clone(), *rev)));
            }
        }
        self.upstream.get(key).await
    }

    async fn delete(&self, key: &str) -> Result<u64> {
        self.upstream.delete(key).await
    }

    async fn list_prefix(&self, prefix: &str) -> Result<Vec<(String, Vec<u8>, u64)>> {
        let (items, _) = self.list_prefix_snapshot(prefix).await?;
        Ok(items)
    }

    async fn list_prefix_snapshot(
        &self,
        prefix: &str,
    ) -> Result<(Vec<(String, Vec<u8>, u64)>, u64)> {
        if let Some(mirror) = self.find_mirror(prefix) {
            let st = mirror.state.read().await;
            if st.synced {
                let items = st
                    .kv
                    .range(prefix.to_string()..)
                    .take_while(|(k, _)| k.starts_with(prefix))
                    .map(|(k, (v, rev))| (k.clone(), v.clone(), *rev))
                    .collect();
                return Ok((items, st.revision));
            }
        }
        self.upstream.list_prefix_snapshot(prefix).await
    }

    async fn compare_and_swap(
        &self,
        key: &str,
        expected_revision: u64,
        value: Vec<u8>,
    ) -> Result<(bool, u64)> {
        self.upstream
            .compare_and_swap(key, expected_revision, value)
            .await
    }

    async fn compare_and_swap_guarded(
        &self,
        key: &str,
        expected_revision: u64,
        value: Vec<u8>,
        guards: &[(String, u64)],
    ) -> Result<(bool, u64)> {
        self.upstream
            .compare_and_swap_guarded(key, expected_revision, value, guards)
            .await
    }

    async fn watch_prefix(
        &self,
        prefix: &str,
        start_revision_exclusive: Option<u64>,
    ) -> Result<WatchStream> {
        if let Some(mirror) = self.find_mirror(prefix) {
            let (synced, backlog, mut live_rx, mut last_rev, compacted) = {
                let st = mirror.state.read().await;
                if !st.synced {
                    (false, Vec::new(), mirror.tx.subscribe(), 0, false)
                } else {
                    let live_rx = mirror.tx.subscribe();
                    match start_revision_exclusive {
                        Some(min_rev) if min_rev < st.compacted_revision => {
                            (true, Vec::new(), live_rx, min_rev, true)
                        }
                        Some(min_rev) => {
                            let backlog: Vec<WatchEvent> = st
                                .history
                                .iter()
                                .filter(|ev| ev.revision > min_rev && ev.key.starts_with(prefix))
                                .cloned()
                                .collect();
                            let last = backlog.last().map(|e| e.revision).unwrap_or(min_rev);
                            (true, backlog, live_rx, last, false)
                        }
                        None => (true, Vec::new(), live_rx, 0, false),
                    }
                }
            };

            if synced {
                let (tx, rx) = tokio::sync::mpsc::channel::<WatchEvent>(1024);
                if compacted {
                    drop(tx);
                    return Ok(Box::pin(ReceiverStream::new(rx)));
                }
                let prefix = prefix.to_string();
                tokio::spawn(async move {
                    for ev in backlog {
                        if tx.send(ev).await.is_err() {
                            return;
                        }
                    }
                    loop {
                        match live_rx.recv().await {
                            Ok(ev) => {
                                if ev.revision <= last_rev {
                                    continue;
                                }
                                if ev.key.starts_with(&prefix) {
                                    last_rev = ev.revision;
                                    if tx.send(ev).await.is_err() {
                                        return;
                                    }
                                }
                            }
                            Err(broadcast::error::RecvError::Lagged(_))
                            | Err(broadcast::error::RecvError::Closed) => return,
                        }
                    }
                });
                return Ok(Box::pin(ReceiverStream::new(rx)));
            }
        }
        self.upstream
            .watch_prefix(prefix, start_revision_exclusive)
            .await
    }

    async fn grant_lease(&self, ttl_secs: i64) -> Result<i64> {
        self.upstream.grant_lease(ttl_secs).await
    }

    async fn put_with_lease(&self, key: &str, value: Vec<u8>, lease_id: i64) -> Result<u64> {
        self.upstream.put_with_lease(key, value, lease_id).await
    }

    async fn keep_alive_lease(&self, lease_id: i64) -> Result<()> {
        self.upstream.keep_alive_lease(lease_id).await
    }

    async fn revoke_lease(&self, lease_id: i64) -> Result<u64> {
        self.upstream.revoke_lease(lease_id).await
    }
}
