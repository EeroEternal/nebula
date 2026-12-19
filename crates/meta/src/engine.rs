//! Deterministic, in-memory-indexed MetaStore engine with pluggable `LogStorage`.
//!
//! Design properties:
//! - Single-writer state machine (`apply_command`) that can be driven directly
//!   by a local WAL today or by a consensus log (e.g. OpenRaft) tomorrow.
//! - Bounded ring buffer of recent `WatchEvent`s so `watch_prefix(prefix, Some(rev))`
//!   replays missed deltas seamlessly before switching to live broadcast events.
//!   If a watcher falls behind the retained ring window, the stream closes cleanly
//!   so callers resync via `list_prefix_snapshot` (matching MetaStore compaction semantics).
//! - Native shared leases & per-key TTLs with deterministic expiry commands.
//! - Optional `ephemeral_prefixes`: writes under those prefixes skip durable WAL
//!   append (hot/cold separation for high-frequency telemetry like `/stats/`).

use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use tokio::sync::{broadcast, RwLock};
use tokio_stream::wrappers::ReceiverStream;

use crate::command::{LeaseRecord, MetaCommand, MetaResponse, MetaSnapshot, StoredEntry};
use crate::types::{MetaStore, WatchEvent, WatchStream};
use crate::wal::{LogStorage, NullStorage, WalStorage};

const DEFAULT_EVENT_RING_CAPACITY: usize = 65_536;
const DEFAULT_BROADCAST_CAPACITY: usize = 4_096;
const DEFAULT_SNAPSHOT_INTERVAL_WAL: usize = 10_000;
const DEFAULT_SWEEP_INTERVAL_MS: u64 = 1_000;

#[derive(Debug, Clone)]
pub struct LocalMetaConfig {
    /// Maximum number of historical watch events kept for catch-up replay.
    pub event_ring_capacity: usize,
    /// Trigger an automatic snapshot + WAL compaction after this many WAL appends.
    pub snapshot_every_n_writes: usize,
    /// Interval for background TTL/lease expiry sweeps (0 disables automatic sweeping).
    pub sweep_interval_ms: u64,
    /// Key prefixes that are kept in memory + replicated/watched but skip durable WAL writes.
    pub ephemeral_prefixes: Vec<String>,
}

impl Default for LocalMetaConfig {
    fn default() -> Self {
        Self {
            event_ring_capacity: DEFAULT_EVENT_RING_CAPACITY,
            snapshot_every_n_writes: DEFAULT_SNAPSHOT_INTERVAL_WAL,
            sweep_interval_ms: DEFAULT_SWEEP_INTERVAL_MS,
            ephemeral_prefixes: Vec::new(),
        }
    }
}

#[derive(Clone)]
pub struct LocalMetaStore {
    inner: Arc<RwLock<StateMachine>>,
    storage: Arc<dyn LogStorage>,
    tx: broadcast::Sender<WatchEvent>,
    config: Arc<LocalMetaConfig>,
    _sweeper_guard: Arc<SweeperGuard>,
}

struct SweeperGuard {
    cancel: tokio::sync::Notify,
}

impl Drop for SweeperGuard {
    fn drop(&mut self) {
        self.cancel.notify_waiters();
    }
}

#[derive(Debug)]
pub(crate) struct StateMachine {
    pub(crate) revision: u64,
    pub(crate) next_lease_id: i64,
    pub(crate) kv: BTreeMap<String, StoredEntry>,
    pub(crate) leases: BTreeMap<i64, LeaseRecord>,
    /// Bounded history of emitted watch events in strictly increasing revision order.
    pub(crate) history: VecDeque<WatchEvent>,
    /// Lowest revision still guaranteed to be covered by `history` (0 if never truncated).
    pub(crate) compacted_revision: u64,
    pub(crate) event_ring_capacity: usize,
}

impl StateMachine {
    pub(crate) fn new(event_ring_capacity: usize) -> Self {
        Self {
            revision: 0,
            next_lease_id: 1,
            kv: BTreeMap::new(),
            leases: BTreeMap::new(),
            history: VecDeque::new(),
            compacted_revision: 0,
            event_ring_capacity: event_ring_capacity.max(16),
        }
    }

    pub(crate) fn restore(&mut self, snap: MetaSnapshot) {
        self.revision = snap.revision;
        self.next_lease_id = snap.next_lease_id.max(1);
        self.kv = snap.kv;
        self.leases = snap.leases;
        self.history.clear();
        self.compacted_revision = snap.revision;
    }

    pub(crate) fn snapshot(&self) -> MetaSnapshot {
        MetaSnapshot {
            revision: self.revision,
            next_lease_id: self.next_lease_id,
            kv: self.kv.clone(),
            leases: self.leases.clone(),
        }
    }

    fn next_revision(&mut self) -> u64 {
        self.revision = self.revision.saturating_add(1);
        self.revision
    }

    fn record_event(&mut self, ev: WatchEvent, out: &mut Vec<WatchEvent>) {
        if self.history.len() >= self.event_ring_capacity {
            if let Some(dropped) = self.history.pop_front() {
                self.compacted_revision = self.compacted_revision.max(dropped.revision);
            }
        }
        self.history.push_back(ev.clone());
        out.push(ev);
    }

    /// Pure deterministic state transition. Returns `(response, emitted_events)`.
    pub(crate) fn apply(&mut self, cmd: MetaCommand) -> (MetaResponse, Vec<WatchEvent>) {
        let mut events = Vec::new();
        let resp = match cmd {
            MetaCommand::Put {
                key,
                value,
                expires_at_ms,
                lease_id,
            } => {
                // If bound to a lease that no longer exists, drop silently? No: callers
                // expect put_with_lease on an invalid lease to fail at API level; during
                // WAL replay we preserve determinism by honoring the command if lease exists
                // or if lease_id is None.
                let rev = self.next_revision();
                self.kv.insert(
                    key.clone(),
                    StoredEntry {
                        value: value.clone(),
                        mod_revision: rev,
                        expires_at_ms,
                        lease_id,
                    },
                );
                self.record_event(
                    WatchEvent {
                        key,
                        value: Some(value),
                        revision: rev,
                    },
                    &mut events,
                );
                MetaResponse::Revision(rev)
            }
            MetaCommand::Delete { key } => {
                let existed = self.kv.remove(&key).is_some();
                let rev = self.next_revision();
                if existed {
                    self.record_event(
                        WatchEvent {
                            key,
                            value: None,
                            revision: rev,
                        },
                        &mut events,
                    );
                }
                MetaResponse::Revision(rev)
            }
            MetaCommand::CasGuarded {
                key,
                expected_revision,
                value,
                guards,
            } => {
                let current_rev = self.kv.get(&key).map(|e| e.mod_revision).unwrap_or(0);
                let guards_ok = guards.iter().all(|(gk, expected)| {
                    self.kv.get(gk).map_or(0, |e| e.mod_revision) == *expected
                });
                if current_rev != expected_revision || !guards_ok {
                    MetaResponse::Cas {
                        succeeded: false,
                        revision: current_rev,
                    }
                } else {
                    let rev = self.next_revision();
                    self.kv.insert(
                        key.clone(),
                        StoredEntry {
                            value: value.clone(),
                            mod_revision: rev,
                            expires_at_ms: None,
                            lease_id: None,
                        },
                    );
                    self.record_event(
                        WatchEvent {
                            key,
                            value: Some(value),
                            revision: rev,
                        },
                        &mut events,
                    );
                    MetaResponse::Cas {
                        succeeded: true,
                        revision: rev,
                    }
                }
            }
            MetaCommand::GrantLease {
                lease_id,
                ttl_ms,
                expires_at_ms,
            } => {
                if lease_id >= self.next_lease_id {
                    self.next_lease_id = lease_id.saturating_add(1);
                }
                self.leases.insert(
                    lease_id,
                    LeaseRecord {
                        ttl_ms,
                        expires_at_ms,
                    },
                );
                MetaResponse::LeaseGranted(lease_id)
            }
            MetaCommand::KeepAliveLease {
                lease_id,
                expires_at_ms,
            } => {
                if let Some(rec) = self.leases.get_mut(&lease_id) {
                    rec.expires_at_ms = expires_at_ms;
                    MetaResponse::LeaseRenewed(true)
                } else {
                    MetaResponse::LeaseRenewed(false)
                }
            }
            MetaCommand::RevokeLease { lease_id } => {
                self.leases.remove(&lease_id);
                let keys_to_remove: Vec<String> = self
                    .kv
                    .iter()
                    .filter(|(_, e)| e.lease_id == Some(lease_id))
                    .map(|(k, _)| k.clone())
                    .collect();
                let mut rev = self.revision;
                for k in keys_to_remove {
                    if self.kv.remove(&k).is_some() {
                        rev = self.next_revision();
                        self.record_event(
                            WatchEvent {
                                key: k,
                                value: None,
                                revision: rev,
                            },
                            &mut events,
                        );
                    }
                }
                MetaResponse::Revision(rev)
            }
            MetaCommand::ExpireAt { now_ms } => {
                let expired_leases: Vec<i64> = self
                    .leases
                    .iter()
                    .filter(|(_, rec)| rec.expires_at_ms <= now_ms)
                    .map(|(id, _)| *id)
                    .collect();
                for id in &expired_leases {
                    self.leases.remove(id);
                }

                let expired_keys: Vec<String> = self
                    .kv
                    .iter()
                    .filter(|(_, e)| {
                        let key_expired = e.expires_at_ms.is_some_and(|exp| exp <= now_ms);
                        let lease_expired = e
                            .lease_id
                            .is_some_and(|lid| !self.leases.contains_key(&lid));
                        key_expired || lease_expired
                    })
                    .map(|(k, _)| k.clone())
                    .collect();

                let mut rev = self.revision;
                for k in expired_keys {
                    if self.kv.remove(&k).is_some() {
                        rev = self.next_revision();
                        self.record_event(
                            WatchEvent {
                                key: k,
                                value: None,
                                revision: rev,
                            },
                            &mut events,
                        );
                    }
                }
                MetaResponse::Revision(rev)
            }
        };
        (resp, events)
    }
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

impl LocalMetaStore {
    /// Create a pure in-memory store with default configuration.
    pub fn in_memory() -> Self {
        Self::with_storage(Arc::new(NullStorage), LocalMetaConfig::default())
            .expect("NullStorage open cannot fail")
    }

    /// Open a durable WAL+Snapshot store at `dir`.
    pub fn open_wal(dir: impl AsRef<Path>, config: LocalMetaConfig) -> Result<Self> {
        let storage = Arc::new(WalStorage::open(dir, true)?);
        Self::with_storage(storage, config)
    }

    /// Open with any custom `LogStorage` implementation (WAL, Raft log, etc.).
    pub fn with_storage(storage: Arc<dyn LogStorage>, config: LocalMetaConfig) -> Result<Self> {
        let mut sm = StateMachine::new(config.event_ring_capacity);
        let (snap, wal_cmds) = storage.load()?;
        if let Some(s) = snap {
            sm.restore(s);
        }
        for cmd in wal_cmds {
            let _ = sm.apply(cmd);
        }
        // Replay history starts fresh at current revision so watchers resync cleanly after restart.
        sm.history.clear();
        sm.compacted_revision = sm.revision;

        let (tx, _rx) = broadcast::channel(DEFAULT_BROADCAST_CAPACITY);
        let inner = Arc::new(RwLock::new(sm));
        let config = Arc::new(config);
        let guard = Arc::new(SweeperGuard {
            cancel: tokio::sync::Notify::new(),
        });

        let store = Self {
            inner,
            storage,
            tx,
            config: config.clone(),
            _sweeper_guard: guard.clone(),
        };

        if config.sweep_interval_ms > 0 {
            let weak_inner = Arc::downgrade(&store.inner);
            let storage_clone = store.storage.clone();
            let tx_clone = store.tx.clone();
            let interval = Duration::from_millis(config.sweep_interval_ms.max(50));
            let cancel = guard;
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = cancel.cancel.notified() => break,
                        _ = tokio::time::sleep(interval) => {
                            let Some(inner) = weak_inner.upgrade() else { break };
                            let now = now_ms();
                            let has_expirable = {
                                let sm = inner.read().await;
                                sm.leases.values().any(|l| l.expires_at_ms <= now)
                                    || sm.kv.values().any(|e| {
                                        e.expires_at_ms.is_some_and(|exp| exp <= now)
                                            || e.lease_id.is_some_and(|lid| !sm.leases.contains_key(&lid))
                                    })
                            };
                            if !has_expirable {
                                continue;
                            }
                            let cmd = MetaCommand::ExpireAt { now_ms: now };
                            let events = {
                                let mut sm = inner.write().await;
                                if let Err(e) = storage_clone.append(&cmd) {
                                    tracing::warn!(error=%e, "failed to persist expiry command");
                                }
                                let (_resp, events) = sm.apply(cmd);
                                events
                            };
                            for ev in events {
                                let _ = tx_clone.send(ev);
                            }
                        }
                    }
                }
            });
        }

        Ok(store)
    }

    fn is_ephemeral_key(&self, key: &str) -> bool {
        self.config
            .ephemeral_prefixes
            .iter()
            .any(|p| key.starts_with(p))
    }

    fn should_persist(&self, cmd: &MetaCommand) -> bool {
        match cmd {
            MetaCommand::Put { key, .. }
            | MetaCommand::Delete { key }
            | MetaCommand::CasGuarded { key, .. } => !self.is_ephemeral_key(key),
            // KeepAlive only refreshes an in-memory deadline; skipping WAL avoids write amplification.
            MetaCommand::KeepAliveLease { .. } => false,
            MetaCommand::GrantLease { .. }
            | MetaCommand::RevokeLease { .. }
            | MetaCommand::ExpireAt { .. } => true,
        }
    }

    /// Execute a deterministic command against the engine (persisting if durable)
    /// and broadcast resulting watch events.
    pub async fn execute(&self, cmd: MetaCommand) -> Result<MetaResponse> {
        let persist = self.should_persist(&cmd);
        let (resp, events, maybe_snap) = {
            let mut sm = self.inner.write().await;
            if persist {
                self.storage.append(&cmd)?;
            }
            let (resp, events) = sm.apply(cmd);
            let maybe_snap = if persist
                && self.config.snapshot_every_n_writes > 0
                && self.storage.wal_entries_since_snapshot() >= self.config.snapshot_every_n_writes
            {
                Some(sm.snapshot())
            } else {
                None
            };
            (resp, events, maybe_snap)
        };

        if let Some(snap) = maybe_snap {
            if let Err(e) = self.storage.save_snapshot(&snap) {
                tracing::warn!(error=%e, "meta snapshot compaction failed");
            }
        }
        for ev in events {
            let _ = self.tx.send(ev);
        }
        Ok(resp)
    }

    /// Force an immediate snapshot + WAL compaction.
    pub async fn compact_snapshot(&self) -> Result<()> {
        let snap = self.inner.read().await.snapshot();
        self.storage.save_snapshot(&snap)
    }

    /// Manually drive expiry to a specific timestamp (useful for deterministic tests).
    pub async fn expire_at(&self, ts_ms: u64) -> Result<u64> {
        match self
            .execute(MetaCommand::ExpireAt { now_ms: ts_ms })
            .await?
        {
            MetaResponse::Revision(r) => Ok(r),
            _ => unreachable!(),
        }
    }
}

#[async_trait::async_trait]
impl MetaStore for LocalMetaStore {
    async fn put(&self, key: &str, value: Vec<u8>, ttl_ms: Option<u64>) -> Result<u64> {
        let expires_at_ms = ttl_ms.map(|ttl| now_ms().saturating_add(ttl.max(1)));
        match self
            .execute(MetaCommand::Put {
                key: key.to_string(),
                value,
                expires_at_ms,
                lease_id: None,
            })
            .await?
        {
            MetaResponse::Revision(r) => Ok(r),
            _ => unreachable!(),
        }
    }

    async fn get(&self, key: &str) -> Result<Option<(Vec<u8>, u64)>> {
        let now = now_ms();
        let sm = self.inner.read().await;
        let Some(entry) = sm.kv.get(key) else {
            return Ok(None);
        };
        if entry.expires_at_ms.is_some_and(|exp| exp <= now) {
            return Ok(None);
        }
        if let Some(lid) = entry.lease_id {
            if sm.leases.get(&lid).is_none_or(|l| l.expires_at_ms <= now) {
                return Ok(None);
            }
        }
        Ok(Some((entry.value.clone(), entry.mod_revision)))
    }

    async fn delete(&self, key: &str) -> Result<u64> {
        match self
            .execute(MetaCommand::Delete {
                key: key.to_string(),
            })
            .await?
        {
            MetaResponse::Revision(r) => Ok(r),
            _ => unreachable!(),
        }
    }

    async fn list_prefix(&self, prefix: &str) -> Result<Vec<(String, Vec<u8>, u64)>> {
        let (items, _) = self.list_prefix_snapshot(prefix).await?;
        Ok(items)
    }

    async fn list_prefix_snapshot(
        &self,
        prefix: &str,
    ) -> Result<(Vec<(String, Vec<u8>, u64)>, u64)> {
        let now = now_ms();
        let sm = self.inner.read().await;
        let snap_rev = sm.revision;
        let mut out = Vec::new();
        for (k, entry) in sm
            .kv
            .range(prefix.to_string()..)
            .take_while(|(k, _)| k.starts_with(prefix))
        {
            if entry.expires_at_ms.is_some_and(|exp| exp <= now) {
                continue;
            }
            if let Some(lid) = entry.lease_id {
                if sm.leases.get(&lid).is_none_or(|l| l.expires_at_ms <= now) {
                    continue;
                }
            }
            out.push((k.clone(), entry.value.clone(), entry.mod_revision));
        }
        Ok((out, snap_rev))
    }

    async fn compare_and_swap(
        &self,
        key: &str,
        expected_revision: u64,
        value: Vec<u8>,
    ) -> Result<(bool, u64)> {
        self.compare_and_swap_guarded(key, expected_revision, value, &[])
            .await
    }

    async fn compare_and_swap_guarded(
        &self,
        key: &str,
        expected_revision: u64,
        value: Vec<u8>,
        guards: &[(String, u64)],
    ) -> Result<(bool, u64)> {
        match self
            .execute(MetaCommand::CasGuarded {
                key: key.to_string(),
                expected_revision,
                value,
                guards: guards.to_vec(),
            })
            .await?
        {
            MetaResponse::Cas {
                succeeded,
                revision,
            } => Ok((succeeded, revision)),
            _ => unreachable!(),
        }
    }

    async fn watch_prefix(
        &self,
        prefix: &str,
        start_revision_exclusive: Option<u64>,
    ) -> Result<WatchStream> {
        let prefix = prefix.to_string();
        let (tx, rx) = tokio::sync::mpsc::channel::<WatchEvent>(1024);

        // Subscribe and capture catch-up backlog atomically under read lock so
        // no event between backlog and live stream can be missed.
        let (backlog, mut live_rx, mut last_rev, compacted) = {
            let sm = self.inner.read().await;
            let live_rx = self.tx.subscribe();
            match start_revision_exclusive {
                Some(min_rev) => {
                    if min_rev < sm.compacted_revision {
                        (Vec::new(), live_rx, min_rev, true)
                    } else {
                        let backlog: Vec<WatchEvent> = sm
                            .history
                            .iter()
                            .filter(|ev| ev.revision > min_rev && ev.key.starts_with(&prefix))
                            .cloned()
                            .collect();
                        let last = backlog.last().map(|e| e.revision).unwrap_or(min_rev);
                        (backlog, live_rx, last, false)
                    }
                }
                None => (Vec::new(), live_rx, 0, false),
            }
        };

        if compacted {
            // Closing the stream immediately mirrors MetaStore's watch cancel on compaction,
            // prompting the caller to resync via `list_prefix_snapshot`.
            drop(tx);
            return Ok(Box::pin(ReceiverStream::new(rx)));
        }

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
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        tracing::warn!(
                            prefix = %prefix,
                            skipped,
                            "local meta watch lagged; closing stream so caller resyncs"
                        );
                        return;
                    }
                    Err(broadcast::error::RecvError::Closed) => return,
                }
            }
        });

        Ok(Box::pin(ReceiverStream::new(rx)))
    }

    async fn grant_lease(&self, ttl_secs: i64) -> Result<i64> {
        let ttl_ms = (ttl_secs.max(1) as u64).saturating_mul(1000);
        let expires_at_ms = now_ms().saturating_add(ttl_ms);
        let lease_id = {
            let mut sm = self.inner.write().await;
            let id = sm.next_lease_id;
            sm.next_lease_id = sm.next_lease_id.saturating_add(1);
            id
        };
        match self
            .execute(MetaCommand::GrantLease {
                lease_id,
                ttl_ms,
                expires_at_ms,
            })
            .await?
        {
            MetaResponse::LeaseGranted(id) => Ok(id),
            _ => unreachable!(),
        }
    }

    async fn put_with_lease(&self, key: &str, value: Vec<u8>, lease_id: i64) -> Result<u64> {
        {
            let sm = self.inner.read().await;
            if !sm.leases.contains_key(&lease_id) {
                anyhow::bail!("lease {lease_id} not found or expired");
            }
        }
        match self
            .execute(MetaCommand::Put {
                key: key.to_string(),
                value,
                expires_at_ms: None,
                lease_id: Some(lease_id),
            })
            .await?
        {
            MetaResponse::Revision(r) => Ok(r),
            _ => unreachable!(),
        }
    }

    async fn keep_alive_lease(&self, lease_id: i64) -> Result<()> {
        let ttl_ms = {
            let sm = self.inner.read().await;
            match sm.leases.get(&lease_id) {
                Some(rec) => rec.ttl_ms,
                None => anyhow::bail!("lease {lease_id} not found or expired"),
            }
        };
        let expires_at_ms = now_ms().saturating_add(ttl_ms);
        match self
            .execute(MetaCommand::KeepAliveLease {
                lease_id,
                expires_at_ms,
            })
            .await?
        {
            MetaResponse::LeaseRenewed(true) => Ok(()),
            MetaResponse::LeaseRenewed(false) => {
                anyhow::bail!("lease {lease_id} not found or expired")
            }
            _ => unreachable!(),
        }
    }

    async fn revoke_lease(&self, lease_id: i64) -> Result<u64> {
        match self.execute(MetaCommand::RevokeLease { lease_id }).await? {
            MetaResponse::Revision(r) => Ok(r),
            _ => unreachable!(),
        }
    }
}
