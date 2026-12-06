//! Multi-node Raft consensus backend (`RaftMetaStore`) built on `openraft`.
//!
//! Architecture boundaries:
//! - Reuses the exact same deterministic `StateMachine` (`MetaCommand` /
//!   `MetaResponse` / `MetaSnapshot`) as `LocalMetaStore`.
//! - Replicates all durable state transitions across 3–5 nodes via Raft log.
//! - Serves reads and `watch_prefix` streams locally from each node's in-memory
//!   replicated state machine (microsecond reads + local SSE fan-out).
//! - Automatically forwards writes from Followers to the current Leader, and
//!   retries briefly during leader elections so failovers are transparent.
//! - Runs TTL/lease expiry sweeps ONLY on the current Leader, committing
//!   deterministic `MetaCommand::ExpireAt` entries through Raft so replicas
//!   never diverge due to local clock skew.

#![allow(clippy::result_large_err)]

use std::collections::BTreeMap;
use std::fmt::Debug;
use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, Cursor, Read, Write};
use std::ops::RangeBounds;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use openraft::error::{
    InstallSnapshotError, NetworkError, RPCError, RaftError, RemoteError, Unreachable,
};
use openraft::network::{RPCOption, RaftNetwork, RaftNetworkFactory};
use openraft::raft::{
    AppendEntriesRequest, AppendEntriesResponse, InstallSnapshotRequest, InstallSnapshotResponse,
    VoteRequest, VoteResponse,
};
use openraft::storage::{
    LogFlushed, RaftLogReader, RaftLogStorage, RaftSnapshotBuilder, RaftStateMachine,
};
use openraft::{
    BasicNode, Config, Entry, EntryPayload, LogId, LogState, OptionalSend, Raft, Snapshot,
    SnapshotMeta, StorageError, StorageIOError, StoredMembership, Vote,
};
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, Notify, RwLock};
use tokio_stream::wrappers::ReceiverStream;

use crate::command::{MetaCommand, MetaResponse, MetaSnapshot, StoredEntry};
use crate::engine::{now_ms, StateMachine};
use crate::remote::RemoteMetaStore;
use crate::types::{MetaStore, WatchEvent, WatchStream};

openraft::declare_raft_types!(
    pub TypeConfig:
        D = MetaCommand,
        R = MetaResponse,
        NodeId = u64,
        Node = BasicNode,
);

pub type NebulaRaft = Raft<TypeConfig>;

// ---------------------------------------------------------------------------
// Persistent / In-Memory Raft Log Storage
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct PersistedLogMeta {
    vote: Option<Vote<u64>>,
    committed: Option<LogId<u64>>,
    last_purged: Option<LogId<u64>>,
}

#[derive(Debug, Default)]
struct LogInner {
    meta: PersistedLogMeta,
    logs: BTreeMap<u64, Entry<TypeConfig>>,
}

#[derive(Clone)]
pub struct FileRaftLogStore {
    dir: Option<PathBuf>,
    wal_file: Arc<std::sync::Mutex<Option<File>>>,
    inner: Arc<RwLock<LogInner>>,
}

impl FileRaftLogStore {
    pub fn open(dir: Option<&Path>) -> Result<Self> {
        let mut inner = LogInner::default();
        let dir_buf = dir.map(Path::to_path_buf);
        let mut wal_handle = None;

        if let Some(d) = &dir_buf {
            fs::create_dir_all(d)?;
            let meta_path = d.join("raft-meta.json");
            if meta_path.exists() {
                let bytes = fs::read(&meta_path)?;
                inner.meta = serde_json::from_slice(&bytes)?;
            }
            let wal_path = d.join("raft-wal.log");
            if wal_path.exists() {
                let f = File::open(&wal_path)?;
                let mut reader = BufReader::new(f);
                let mut header = [0u8; 8];
                loop {
                    match reader.read_exact(&mut header) {
                        Ok(()) => {}
                        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
                        Err(e) => return Err(e.into()),
                    }
                    let len = u32::from_le_bytes(header[0..4].try_into().unwrap()) as usize;
                    let expected_crc = u32::from_le_bytes(header[4..8].try_into().unwrap());
                    let mut payload = vec![0u8; len];
                    match reader.read_exact(&mut payload) {
                        Ok(()) => {}
                        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
                        Err(e) => return Err(e.into()),
                    }
                    if crate::wal::crc32_ieee(&payload) != expected_crc {
                        tracing::warn!(path = %wal_path.display(), "stopping raft WAL replay at checksum mismatch");
                        break;
                    }
                    let entry: Entry<TypeConfig> = serde_json::from_slice(&payload)?;
                    inner.logs.insert(entry.log_id.index, entry);
                }
            }
            wal_handle = Some(
                OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&wal_path)?,
            );
        }

        Ok(Self {
            dir: dir_buf,
            wal_file: Arc::new(std::sync::Mutex::new(wal_handle)),
            inner: Arc::new(RwLock::new(inner)),
        })
    }

    fn persist_meta(&self, meta: &PersistedLogMeta) -> Result<(), StorageError<u64>> {
        let Some(dir) = &self.dir else {
            return Ok(());
        };
        let bytes = serde_json::to_vec(meta).map_err(|e| StorageIOError::write_vote(&e))?;
        let tmp = dir.join("raft-meta.json.tmp");
        let dst = dir.join("raft-meta.json");
        fs::write(&tmp, &bytes).map_err(|e| StorageIOError::write_vote(&e))?;
        fs::rename(&tmp, &dst).map_err(|e| StorageIOError::write_vote(&e))?;
        Ok(())
    }

    /// O(1) append-only CRC32-framed WAL write for normal Raft log appends.
    fn append_wal_entries(&self, entries: &[Entry<TypeConfig>]) -> Result<(), StorageError<u64>> {
        if self.dir.is_none() || entries.is_empty() {
            return Ok(());
        }
        let mut buf = Vec::new();
        for entry in entries {
            let payload = serde_json::to_vec(entry).map_err(|e| StorageIOError::write_logs(&e))?;
            let len: u32 = payload.len().try_into().map_err(|_| {
                StorageIOError::write_logs(&std::io::Error::other("raft entry > u32::MAX"))
            })?;
            let crc = crate::wal::crc32_ieee(&payload);
            buf.extend_from_slice(&len.to_le_bytes());
            buf.extend_from_slice(&crc.to_le_bytes());
            buf.extend_from_slice(&payload);
        }
        let mut guard = self.wal_file.lock().expect("raft wal mutex poisoned");
        if let Some(file) = guard.as_mut() {
            file.write_all(&buf)
                .map_err(|e| StorageIOError::write_logs(&e))?;
            file.sync_data()
                .map_err(|e| StorageIOError::write_logs(&e))?;
        }
        Ok(())
    }

    /// Compact/rewrite WAL atomically on truncate or purge.
    fn rewrite_wal_logs(
        &self,
        logs: &BTreeMap<u64, Entry<TypeConfig>>,
    ) -> Result<(), StorageError<u64>> {
        let Some(dir) = &self.dir else {
            return Ok(());
        };
        let tmp = dir.join("raft-wal.log.tmp");
        let dst = dir.join("raft-wal.log");
        {
            let mut f = File::create(&tmp).map_err(|e| StorageIOError::write_logs(&e))?;
            for entry in logs.values() {
                let payload =
                    serde_json::to_vec(entry).map_err(|e| StorageIOError::write_logs(&e))?;
                let len: u32 = payload.len().try_into().map_err(|_| {
                    StorageIOError::write_logs(&std::io::Error::other("raft entry > u32::MAX"))
                })?;
                let crc = crate::wal::crc32_ieee(&payload);
                f.write_all(&len.to_le_bytes())
                    .map_err(|e| StorageIOError::write_logs(&e))?;
                f.write_all(&crc.to_le_bytes())
                    .map_err(|e| StorageIOError::write_logs(&e))?;
                f.write_all(&payload)
                    .map_err(|e| StorageIOError::write_logs(&e))?;
            }
            f.sync_all().map_err(|e| StorageIOError::write_logs(&e))?;
        }
        fs::rename(&tmp, &dst).map_err(|e| StorageIOError::write_logs(&e))?;
        let new_file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&dst)
            .map_err(|e| StorageIOError::write_logs(&e))?;
        let mut guard = self.wal_file.lock().expect("raft wal mutex poisoned");
        *guard = Some(new_file);
        Ok(())
    }
}

impl RaftLogReader<TypeConfig> for FileRaftLogStore {
    async fn try_get_log_entries<RB: RangeBounds<u64> + Clone + Debug + OptionalSend>(
        &mut self,
        range: RB,
    ) -> Result<Vec<Entry<TypeConfig>>, StorageError<u64>> {
        let inner = self.inner.read().await;
        Ok(inner.logs.range(range).map(|(_, e)| e.clone()).collect())
    }
}

impl RaftLogStorage<TypeConfig> for FileRaftLogStore {
    type LogReader = Self;

    async fn get_log_state(&mut self) -> Result<LogState<TypeConfig>, StorageError<u64>> {
        let inner = self.inner.read().await;
        let last_log_id = inner
            .logs
            .iter()
            .next_back()
            .map(|(_, e)| e.log_id)
            .or(inner.meta.last_purged);
        Ok(LogState {
            last_purged_log_id: inner.meta.last_purged,
            last_log_id,
        })
    }

    async fn get_log_reader(&mut self) -> Self::LogReader {
        self.clone()
    }

    async fn save_vote(&mut self, vote: &Vote<u64>) -> Result<(), StorageError<u64>> {
        let mut inner = self.inner.write().await;
        inner.meta.vote = Some(*vote);
        self.persist_meta(&inner.meta)
    }

    async fn read_vote(&mut self) -> Result<Option<Vote<u64>>, StorageError<u64>> {
        Ok(self.inner.read().await.meta.vote)
    }

    async fn save_committed(
        &mut self,
        committed: Option<LogId<u64>>,
    ) -> Result<(), StorageError<u64>> {
        let mut inner = self.inner.write().await;
        inner.meta.committed = committed;
        self.persist_meta(&inner.meta)
    }

    async fn read_committed(&mut self) -> Result<Option<LogId<u64>>, StorageError<u64>> {
        Ok(self.inner.read().await.meta.committed)
    }

    async fn append<I>(
        &mut self,
        entries: I,
        callback: LogFlushed<TypeConfig>,
    ) -> Result<(), StorageError<u64>>
    where
        I: IntoIterator<Item = Entry<TypeConfig>> + OptionalSend,
        I::IntoIter: OptionalSend,
    {
        let batch: Vec<Entry<TypeConfig>> = entries.into_iter().collect();
        let mut inner = self.inner.write().await;
        for entry in &batch {
            inner.logs.insert(entry.log_id.index, entry.clone());
        }
        let res = self.append_wal_entries(&batch);
        drop(inner);
        match res {
            Ok(()) => {
                callback.log_io_completed(Ok(()));
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    async fn truncate(&mut self, log_id: LogId<u64>) -> Result<(), StorageError<u64>> {
        let mut inner = self.inner.write().await;
        let keys: Vec<u64> = inner.logs.range(log_id.index..).map(|(k, _)| *k).collect();
        for k in keys {
            inner.logs.remove(&k);
        }
        self.rewrite_wal_logs(&inner.logs)
    }

    async fn purge(&mut self, log_id: LogId<u64>) -> Result<(), StorageError<u64>> {
        let mut inner = self.inner.write().await;
        let keys: Vec<u64> = inner.logs.range(..=log_id.index).map(|(k, _)| *k).collect();
        for k in keys {
            inner.logs.remove(&k);
        }
        inner.meta.last_purged = Some(log_id);
        self.persist_meta(&inner.meta)?;
        self.rewrite_wal_logs(&inner.logs)
    }
}

// ---------------------------------------------------------------------------
// Raft State Machine wrapping shared deterministic `StateMachine`
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedSnapshot {
    meta: SnapshotMeta<u64, BasicNode>,
    data: MetaSnapshot,
}

struct SmInner {
    sm: StateMachine,
    last_applied: Option<LogId<u64>>,
    last_membership: StoredMembership<u64, BasicNode>,
    snapshot_idx: u64,
    current_snapshot: Option<PersistedSnapshot>,
}

#[derive(Clone)]
struct MetaRaftStateMachine {
    dir: Option<PathBuf>,
    inner: Arc<RwLock<SmInner>>,
    tx: broadcast::Sender<WatchEvent>,
}

impl MetaRaftStateMachine {
    fn open(dir: Option<&Path>, tx: broadcast::Sender<WatchEvent>) -> Result<Self> {
        let mut sm = StateMachine::new(65_536);
        let mut last_applied = None;
        let mut last_membership = StoredMembership::default();
        let mut current_snapshot = None;

        let dir_buf = dir.map(Path::to_path_buf);
        if let Some(d) = &dir_buf {
            fs::create_dir_all(d)?;
            let snap_path = d.join("raft-snapshot.json");
            if snap_path.exists() {
                let bytes = fs::read(&snap_path)?;
                let snap: PersistedSnapshot = serde_json::from_slice(&bytes)?;
                sm.restore(snap.data.clone());
                last_applied = snap.meta.last_log_id;
                last_membership = snap.meta.last_membership.clone();
                current_snapshot = Some(snap);
            }
        }

        Ok(Self {
            dir: dir_buf,
            inner: Arc::new(RwLock::new(SmInner {
                sm,
                last_applied,
                last_membership,
                snapshot_idx: 0,
                current_snapshot,
            })),
            tx,
        })
    }

    fn persist_snapshot(&self, snap: &PersistedSnapshot) -> Result<(), StorageError<u64>> {
        let Some(dir) = &self.dir else {
            return Ok(());
        };
        let bytes = serde_json::to_vec(snap)
            .map_err(|e| StorageIOError::write_snapshot(Some(snap.meta.signature()), &e))?;
        let tmp = dir.join("raft-snapshot.json.tmp");
        let dst = dir.join("raft-snapshot.json");
        fs::write(&tmp, &bytes)
            .map_err(|e| StorageIOError::write_snapshot(Some(snap.meta.signature()), &e))?;
        fs::rename(&tmp, &dst)
            .map_err(|e| StorageIOError::write_snapshot(Some(snap.meta.signature()), &e))?;
        Ok(())
    }
}

impl RaftSnapshotBuilder<TypeConfig> for MetaRaftStateMachine {
    async fn build_snapshot(&mut self) -> Result<Snapshot<TypeConfig>, StorageError<u64>> {
        let mut guard = self.inner.write().await;
        guard.snapshot_idx += 1;
        let snap_id = format!(
            "{}-{}",
            guard
                .last_applied
                .map(|l| format!("{}-{}", l.leader_id, l.index))
                .unwrap_or_else(|| "0".to_string()),
            guard.snapshot_idx
        );
        let meta = SnapshotMeta {
            last_log_id: guard.last_applied,
            last_membership: guard.last_membership.clone(),
            snapshot_id: snap_id,
        };
        let data = guard.sm.snapshot();
        let bytes =
            serde_json::to_vec(&data).map_err(|e| StorageIOError::read_state_machine(&e))?;
        let persisted = PersistedSnapshot {
            meta: meta.clone(),
            data,
        };
        self.persist_snapshot(&persisted)?;
        guard.current_snapshot = Some(persisted);
        Ok(Snapshot {
            meta,
            snapshot: Box::new(Cursor::new(bytes)),
        })
    }
}

impl RaftStateMachine<TypeConfig> for MetaRaftStateMachine {
    type SnapshotBuilder = Self;

    async fn applied_state(
        &mut self,
    ) -> Result<(Option<LogId<u64>>, StoredMembership<u64, BasicNode>), StorageError<u64>> {
        let guard = self.inner.read().await;
        Ok((guard.last_applied, guard.last_membership.clone()))
    }

    async fn apply<I>(&mut self, entries: I) -> Result<Vec<MetaResponse>, StorageError<u64>>
    where
        I: IntoIterator<Item = Entry<TypeConfig>> + OptionalSend,
        I::IntoIter: OptionalSend,
    {
        let mut responses = Vec::new();
        let mut all_events = Vec::new();

        {
            let mut guard = self.inner.write().await;
            for entry in entries {
                guard.last_applied = Some(entry.log_id);
                match entry.payload {
                    EntryPayload::Blank => {
                        responses.push(MetaResponse::Revision(guard.sm.revision));
                    }
                    EntryPayload::Normal(cmd) => {
                        let (resp, mut events) = guard.sm.apply(cmd);
                        all_events.append(&mut events);
                        responses.push(resp);
                    }
                    EntryPayload::Membership(m) => {
                        guard.last_membership = StoredMembership::new(Some(entry.log_id), m);
                        responses.push(MetaResponse::Revision(guard.sm.revision));
                    }
                }
            }
        }

        for ev in all_events {
            let _ = self.tx.send(ev);
        }
        Ok(responses)
    }

    async fn get_snapshot_builder(&mut self) -> Self::SnapshotBuilder {
        self.clone()
    }

    async fn begin_receiving_snapshot(
        &mut self,
    ) -> Result<Box<Cursor<Vec<u8>>>, StorageError<u64>> {
        Ok(Box::new(Cursor::new(Vec::new())))
    }

    async fn install_snapshot(
        &mut self,
        meta: &SnapshotMeta<u64, BasicNode>,
        snapshot: Box<Cursor<Vec<u8>>>,
    ) -> Result<(), StorageError<u64>> {
        let data: MetaSnapshot = serde_json::from_slice(snapshot.get_ref())
            .map_err(|e| StorageIOError::read_snapshot(Some(meta.signature()), &e))?;
        let persisted = PersistedSnapshot {
            meta: meta.clone(),
            data: data.clone(),
        };
        self.persist_snapshot(&persisted)?;

        let mut guard = self.inner.write().await;
        guard.sm.restore(data);
        guard.last_applied = meta.last_log_id;
        guard.last_membership = meta.last_membership.clone();
        guard.current_snapshot = Some(persisted);
        Ok(())
    }

    async fn get_current_snapshot(
        &mut self,
    ) -> Result<Option<Snapshot<TypeConfig>>, StorageError<u64>> {
        let guard = self.inner.read().await;
        let Some(snap) = &guard.current_snapshot else {
            return Ok(None);
        };
        let bytes = serde_json::to_vec(&snap.data)
            .map_err(|e| StorageIOError::read_snapshot(Some(snap.meta.signature()), &e))?;
        Ok(Some(Snapshot {
            meta: snap.meta.clone(),
            snapshot: Box::new(Cursor::new(bytes)),
        }))
    }
}

// ---------------------------------------------------------------------------
// HTTP Raft Network Transport (shares the same HTTP port as MetaServer)
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct HttpRaftNetworkFactory {
    client: reqwest::Client,
}

impl HttpRaftNetworkFactory {
    fn new() -> Self {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .expect("reqwest client");
        Self { client }
    }
}

struct HttpRaftNetwork {
    client: reqwest::Client,
    target_id: u64,
    target_node: BasicNode,
    target_addr: String,
}

impl RaftNetworkFactory<TypeConfig> for HttpRaftNetworkFactory {
    type Network = HttpRaftNetwork;

    async fn new_client(&mut self, target: u64, node: &BasicNode) -> Self::Network {
        HttpRaftNetwork {
            client: self.client.clone(),
            target_id: target,
            target_node: node.clone(),
            target_addr: node.addr.trim_end_matches('/').to_string(),
        }
    }
}

impl HttpRaftNetwork {
    async fn send_rpc<Req, Resp, Err>(
        &self,
        path: &str,
        req: &Req,
    ) -> Result<Resp, RPCError<u64, BasicNode, Err>>
    where
        Req: Serialize,
        Resp: serde::de::DeserializeOwned,
        Err: std::error::Error + serde::de::DeserializeOwned,
    {
        let url = format!("{}{}", self.target_addr, path);
        let resp = self
            .client
            .post(&url)
            .json(req)
            .send()
            .await
            .map_err(|e| RPCError::Unreachable(Unreachable::new(&e)))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(RPCError::Network(NetworkError::new(
                &std::io::Error::other(format!("raft rpc {path} returned {status}: {text}")),
            )));
        }
        resp.json::<Result<Resp, Err>>()
            .await
            .map_err(|e| RPCError::Network(NetworkError::new(&e)))?
            .map_err(|e| {
                RPCError::RemoteError(RemoteError::new_with_node(
                    self.target_id,
                    self.target_node.clone(),
                    e,
                ))
            })
    }
}

impl RaftNetwork<TypeConfig> for HttpRaftNetwork {
    async fn append_entries(
        &mut self,
        req: AppendEntriesRequest<TypeConfig>,
        _option: RPCOption,
    ) -> Result<AppendEntriesResponse<u64>, RPCError<u64, BasicNode, RaftError<u64>>> {
        self.send_rpc("/v1/raft/append", &req).await
    }

    async fn install_snapshot(
        &mut self,
        req: InstallSnapshotRequest<TypeConfig>,
        _option: RPCOption,
    ) -> Result<
        InstallSnapshotResponse<u64>,
        RPCError<u64, BasicNode, RaftError<u64, InstallSnapshotError>>,
    > {
        self.send_rpc("/v1/raft/snapshot", &req).await
    }

    async fn vote(
        &mut self,
        req: VoteRequest<u64>,
        _option: RPCOption,
    ) -> Result<VoteResponse<u64>, RPCError<u64, BasicNode, RaftError<u64>>> {
        self.send_rpc("/v1/raft/vote", &req).await
    }
}

// ---------------------------------------------------------------------------
// Public RaftMetaStore + HTTP Raft RPC Router
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct RaftMetaConfig {
    pub node_id: u64,
    /// Full peer map `node_id -> http://host:port`.
    pub peers: BTreeMap<u64, String>,
    /// Persistence directory (None = pure in-memory Raft for tests).
    pub data_dir: Option<PathBuf>,
    pub heartbeat_interval_ms: u64,
    pub election_timeout_min_ms: u64,
    pub election_timeout_max_ms: u64,
    /// Key prefixes handled on the in-memory telemetry fast path (bypassing Raft consensus & WAL).
    pub ephemeral_prefixes: Vec<String>,
}

impl RaftMetaConfig {
    pub fn new(node_id: u64, peers: BTreeMap<u64, String>, data_dir: Option<PathBuf>) -> Self {
        Self {
            node_id,
            peers,
            data_dir,
            heartbeat_interval_ms: 200,
            election_timeout_min_ms: 600,
            election_timeout_max_ms: 1200,
            ephemeral_prefixes: vec!["/stats/".to_string(), "/download_progress/".to_string()],
        }
    }

    pub fn with_ephemeral_prefixes(mut self, prefixes: Vec<String>) -> Self {
        self.ephemeral_prefixes = prefixes;
        self
    }
}

#[derive(Clone)]
pub struct RaftMetaStore {
    node_id: u64,
    raft: NebulaRaft,
    sm_inner: Arc<RwLock<SmInner>>,
    ephemeral_prefixes: Arc<Vec<String>>,
    ephemeral_kv: Arc<RwLock<BTreeMap<String, StoredEntry>>>,
    ephemeral_rev: Arc<AtomicU64>,
    ephemeral_writes_total: Arc<AtomicU64>,
    tx: broadcast::Sender<WatchEvent>,
    peers: Arc<BTreeMap<u64, BasicNode>>,
    _guard: Arc<SweeperShutdown>,
}

struct SweeperShutdown {
    cancel: Notify,
}

impl Drop for SweeperShutdown {
    fn drop(&mut self) {
        self.cancel.notify_waiters();
    }
}

impl RaftMetaStore {
    pub async fn start(cfg: RaftMetaConfig) -> Result<Self> {
        let raft_cfg = Config {
            cluster_name: "nebula-meta".to_string(),
            heartbeat_interval: cfg.heartbeat_interval_ms,
            election_timeout_min: cfg.election_timeout_min_ms,
            election_timeout_max: cfg.election_timeout_max_ms,
            snapshot_policy: openraft::SnapshotPolicy::LogsSinceLast(5_000),
            ..Default::default()
        };
        let raft_cfg = Arc::new(raft_cfg.validate().context("invalid raft config")?);

        let (tx, _rx) = broadcast::channel(4_096);
        let log_store = FileRaftLogStore::open(cfg.data_dir.as_deref())?;
        let state_machine = MetaRaftStateMachine::open(cfg.data_dir.as_deref(), tx.clone())?;
        let sm_inner = state_machine.inner.clone();
        let network = HttpRaftNetworkFactory::new();

        let raft = Raft::new(cfg.node_id, raft_cfg, network, log_store, state_machine)
            .await
            .context("failed to initialize openraft node")?;

        let peers: BTreeMap<u64, BasicNode> = cfg
            .peers
            .into_iter()
            .map(|(id, addr)| (id, BasicNode { addr }))
            .collect();

        let guard = Arc::new(SweeperShutdown {
            cancel: Notify::new(),
        });

        let store = Self {
            node_id: cfg.node_id,
            raft,
            sm_inner,
            ephemeral_prefixes: Arc::new(cfg.ephemeral_prefixes),
            ephemeral_kv: Arc::new(RwLock::new(BTreeMap::new())),
            ephemeral_rev: Arc::new(AtomicU64::new(0)),
            ephemeral_writes_total: Arc::new(AtomicU64::new(0)),
            tx,
            peers: Arc::new(peers),
            _guard: guard.clone(),
        };

        // Background sweeper: expires local ephemeral telemetry entries on all nodes,
        // and runs Leader-only deterministic TTL/lease sweeps on Raft state.
        let sweeper_store = store.clone();
        tokio::spawn(async move {
            let interval = Duration::from_secs(1);
            loop {
                tokio::select! {
                    _ = guard.cancel.notified() => break,
                    _ = tokio::time::sleep(interval) => {
                        let now = now_ms();
                        {
                            let mut eph = sweeper_store.ephemeral_kv.write().await;
                            eph.retain(|_, e| e.expires_at_ms.is_none_or(|exp| exp > now));
                        }
                        if sweeper_store.raft.current_leader().await != Some(sweeper_store.node_id) {
                            continue;
                        }
                        let has_expirable = {
                            let sm = sweeper_store.sm_inner.read().await;
                            sm.sm.leases.values().any(|l| l.expires_at_ms <= now)
                                || sm.sm.kv.values().any(|e| {
                                    e.expires_at_ms.is_some_and(|exp| exp <= now)
                                        || e.lease_id.is_some_and(|lid| !sm.sm.leases.contains_key(&lid))
                                })
                        };
                        if has_expirable {
                            let _ = sweeper_store.raft.client_write(MetaCommand::ExpireAt { now_ms: now }).await;
                        }
                    }
                }
            }
        });

        Ok(store)
    }

    /// Bootstrap the Raft cluster membership if not already initialized.
    pub async fn initialize_cluster(&self) -> Result<()> {
        match self.raft.initialize((*self.peers).clone()).await {
            Ok(()) => Ok(()),
            Err(RaftError::APIError(openraft::error::InitializeError::NotAllowed(_))) => Ok(()),
            Err(e) => Err(anyhow::anyhow!("raft initialize failed: {e}")),
        }
    }

    pub fn node_id(&self) -> u64 {
        self.node_id
    }

    pub async fn current_leader(&self) -> Option<u64> {
        self.raft.current_leader().await
    }

    pub fn raft_handle(&self) -> &NebulaRaft {
        &self.raft
    }

    pub fn ephemeral_writes_total(&self) -> u64 {
        self.ephemeral_writes_total.load(Ordering::Relaxed)
    }

    fn is_ephemeral(&self, key: &str) -> bool {
        self.ephemeral_prefixes
            .iter()
            .any(|prefix| key.starts_with(prefix))
    }

    async fn next_ephemeral_revision(&self) -> u64 {
        let durable_rev = self.sm_inner.read().await.sm.revision;
        let mut cur = self.ephemeral_rev.load(Ordering::Relaxed);
        loop {
            let next = cur.max(durable_rev).saturating_add(1);
            match self.ephemeral_rev.compare_exchange_weak(
                cur,
                next,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => return next,
                Err(actual) => cur = actual,
            }
        }
    }

    async fn put_ephemeral(
        &self,
        key: &str,
        value: Vec<u8>,
        ttl_ms: Option<u64>,
        lease_id: Option<i64>,
    ) -> u64 {
        let rev = self.next_ephemeral_revision().await;
        let expires_at_ms = ttl_ms.map(|ttl| now_ms().saturating_add(ttl.max(1)));
        let entry = StoredEntry {
            value: value.clone(),
            mod_revision: rev,
            expires_at_ms,
            lease_id,
        };
        {
            let mut eph = self.ephemeral_kv.write().await;
            eph.insert(key.to_string(), entry);
        }
        self.ephemeral_writes_total.fetch_add(1, Ordering::Relaxed);
        let _ = self.tx.send(WatchEvent {
            key: key.to_string(),
            value: Some(value),
            revision: rev,
        });
        rev
    }

    async fn delete_ephemeral(&self, key: &str) -> u64 {
        let rev = self.next_ephemeral_revision().await;
        let removed = {
            let mut eph = self.ephemeral_kv.write().await;
            eph.remove(key).is_some()
        };
        self.ephemeral_writes_total.fetch_add(1, Ordering::Relaxed);
        if removed {
            let _ = self.tx.send(WatchEvent {
                key: key.to_string(),
                value: None,
                revision: rev,
            });
        }
        rev
    }

    /// Axum sub-router exposing internal Raft RPCs (`/v1/raft/*`) + `/v1/raft/metrics`.
    pub fn raft_router(&self) -> Router {
        Router::new()
            .route("/v1/raft/vote", post(handle_vote))
            .route("/v1/raft/append", post(handle_append))
            .route("/v1/raft/snapshot", post(handle_snapshot))
            .route("/v1/raft/metrics", get(handle_metrics))
            .with_state(self.clone())
    }

    /// Build a combined Axum router serving both `/v1/meta/*` and `/v1/raft/*` on one port.
    pub fn build_combined_router(&self) -> Router {
        let meta_router = crate::server::build_router(Arc::new(self.clone()));
        meta_router.merge(self.raft_router())
    }

    /// Resolve a `RemoteMetaStore` pointing at the current Leader if this node is a Follower.
    async fn leader_client(&self) -> Option<RemoteMetaStore> {
        let leader_id = self.raft.current_leader().await?;
        if leader_id == self.node_id {
            return None;
        }
        let node = self.peers.get(&leader_id)?;
        RemoteMetaStore::connect(std::slice::from_ref(&node.addr)).ok()
    }

    /// Commit a write locally if Leader; returns `Ok(Some(resp))` if committed,
    /// `Ok(None)` if caller should forward to Leader.
    async fn try_local_write(&self, cmd: MetaCommand) -> Result<Option<MetaResponse>> {
        for _ in 0..20 {
            match self.raft.client_write(cmd.clone()).await {
                Ok(resp) => return Ok(Some(resp.data)),
                Err(RaftError::APIError(openraft::error::ClientWriteError::ForwardToLeader(
                    fwd,
                ))) => {
                    if fwd.leader_id.is_some() {
                        return Ok(None);
                    }
                    // Election in progress; wait briefly and retry.
                    tokio::time::sleep(Duration::from_millis(150)).await;
                }
                Err(e) => return Err(anyhow::anyhow!("raft client_write error: {e}")),
            }
        }
        anyhow::bail!("raft leader unavailable after retries")
    }
}

async fn handle_vote(
    State(store): State<RaftMetaStore>,
    Json(req): Json<VoteRequest<u64>>,
) -> Result<Json<Result<VoteResponse<u64>, RaftError<u64>>>, StatusCode> {
    Ok(Json(store.raft.vote(req).await))
}

async fn handle_append(
    State(store): State<RaftMetaStore>,
    Json(req): Json<AppendEntriesRequest<TypeConfig>>,
) -> Result<Json<Result<AppendEntriesResponse<u64>, RaftError<u64>>>, StatusCode> {
    Ok(Json(store.raft.append_entries(req).await))
}

async fn handle_snapshot(
    State(store): State<RaftMetaStore>,
    Json(req): Json<InstallSnapshotRequest<TypeConfig>>,
) -> Result<
    Json<Result<InstallSnapshotResponse<u64>, RaftError<u64, InstallSnapshotError>>>,
    StatusCode,
> {
    Ok(Json(store.raft.install_snapshot(req).await))
}

async fn handle_metrics(State(store): State<RaftMetaStore>) -> Json<serde_json::Value> {
    let m = store.raft.metrics().borrow().clone();
    Json(serde_json::json!({
        "id": m.id,
        "state": format!("{:?}", m.state),
        "current_term": m.current_term,
        "current_leader": m.current_leader,
        "last_log_index": m.last_log_index,
        "last_applied": m.last_applied.map(|l| l.index),
        "ephemeral_writes_total": store.ephemeral_writes_total(),
    }))
}

#[async_trait::async_trait]
impl MetaStore for RaftMetaStore {
    async fn put(&self, key: &str, value: Vec<u8>, ttl_ms: Option<u64>) -> Result<u64> {
        if self.is_ephemeral(key) {
            return Ok(self.put_ephemeral(key, value, ttl_ms, None).await);
        }
        let expires_at_ms = ttl_ms.map(|ttl| now_ms().saturating_add(ttl.max(1)));
        let cmd = MetaCommand::Put {
            key: key.to_string(),
            value: value.clone(),
            expires_at_ms,
            lease_id: None,
        };
        if let Some(MetaResponse::Revision(r)) = self.try_local_write(cmd).await? {
            return Ok(r);
        }
        let leader = self
            .leader_client()
            .await
            .ok_or_else(|| anyhow::anyhow!("no raft leader available for put"))?;
        leader.put(key, value, ttl_ms).await
    }

    async fn get(&self, key: &str) -> Result<Option<(Vec<u8>, u64)>> {
        let now = now_ms();
        if self.is_ephemeral(key) {
            let eph = self.ephemeral_kv.read().await;
            if let Some(entry) = eph.get(key) {
                if entry.expires_at_ms.is_none_or(|exp| exp > now) {
                    return Ok(Some((entry.value.clone(), entry.mod_revision)));
                }
            }
            return Ok(None);
        }
        let guard = self.sm_inner.read().await;
        let Some(entry) = guard.sm.kv.get(key) else {
            return Ok(None);
        };
        if entry.expires_at_ms.is_some_and(|exp| exp <= now) {
            return Ok(None);
        }
        if let Some(lid) = entry.lease_id {
            if guard
                .sm
                .leases
                .get(&lid)
                .is_none_or(|l| l.expires_at_ms <= now)
            {
                return Ok(None);
            }
        }
        Ok(Some((entry.value.clone(), entry.mod_revision)))
    }

    async fn delete(&self, key: &str) -> Result<u64> {
        if self.is_ephemeral(key) {
            return Ok(self.delete_ephemeral(key).await);
        }
        let cmd = MetaCommand::Delete {
            key: key.to_string(),
        };
        if let Some(MetaResponse::Revision(r)) = self.try_local_write(cmd).await? {
            return Ok(r);
        }
        let leader = self
            .leader_client()
            .await
            .ok_or_else(|| anyhow::anyhow!("no raft leader available for delete"))?;
        leader.delete(key).await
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
        let mut merged: BTreeMap<String, (Vec<u8>, u64)> = BTreeMap::new();
        let durable_rev = {
            let guard = self.sm_inner.read().await;
            for (k, entry) in guard
                .sm
                .kv
                .range(prefix.to_string()..)
                .take_while(|(k, _)| k.starts_with(prefix))
            {
                if entry.expires_at_ms.is_some_and(|exp| exp <= now) {
                    continue;
                }
                if let Some(lid) = entry.lease_id {
                    if guard
                        .sm
                        .leases
                        .get(&lid)
                        .is_none_or(|l| l.expires_at_ms <= now)
                    {
                        continue;
                    }
                }
                merged.insert(k.clone(), (entry.value.clone(), entry.mod_revision));
            }
            guard.sm.revision
        };
        {
            let eph = self.ephemeral_kv.read().await;
            for (k, entry) in eph
                .range(prefix.to_string()..)
                .take_while(|(k, _)| k.starts_with(prefix))
            {
                if entry.expires_at_ms.is_some_and(|exp| exp <= now) {
                    continue;
                }
                merged.insert(k.clone(), (entry.value.clone(), entry.mod_revision));
            }
        }
        let snap_rev = durable_rev.max(self.ephemeral_rev.load(Ordering::Relaxed));
        let out = merged
            .into_iter()
            .map(|(k, (v, rev))| (k, v, rev))
            .collect();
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
        let cmd = MetaCommand::CasGuarded {
            key: key.to_string(),
            expected_revision,
            value: value.clone(),
            guards: guards.to_vec(),
        };
        if let Some(MetaResponse::Cas {
            succeeded,
            revision,
        }) = self.try_local_write(cmd).await?
        {
            return Ok((succeeded, revision));
        }
        let leader = self
            .leader_client()
            .await
            .ok_or_else(|| anyhow::anyhow!("no raft leader available for cas"))?;
        leader
            .compare_and_swap_guarded(key, expected_revision, value, guards)
            .await
    }

    async fn watch_prefix(
        &self,
        prefix: &str,
        start_revision_exclusive: Option<u64>,
    ) -> Result<WatchStream> {
        let prefix = prefix.to_string();
        let (tx, rx) = tokio::sync::mpsc::channel::<WatchEvent>(1024);

        let (backlog, mut live_rx, mut last_rev, compacted) = {
            let guard = self.sm_inner.read().await;
            let live_rx = self.tx.subscribe();
            match start_revision_exclusive {
                Some(min_rev) => {
                    if min_rev < guard.sm.compacted_revision {
                        (Vec::new(), live_rx, min_rev, true)
                    } else {
                        let backlog: Vec<WatchEvent> = guard
                            .sm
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
                    Err(broadcast::error::RecvError::Lagged(_))
                    | Err(broadcast::error::RecvError::Closed) => return,
                }
            }
        });

        Ok(Box::pin(ReceiverStream::new(rx)))
    }

    async fn grant_lease(&self, ttl_secs: i64) -> Result<i64> {
        let ttl_ms = (ttl_secs.max(1) as u64).saturating_mul(1000);
        let expires_at_ms = now_ms().saturating_add(ttl_ms);
        let lease_id = {
            let mut guard = self.sm_inner.write().await;
            let id = guard.sm.next_lease_id;
            guard.sm.next_lease_id = guard.sm.next_lease_id.saturating_add(1);
            id
        };
        let cmd = MetaCommand::GrantLease {
            lease_id,
            ttl_ms,
            expires_at_ms,
        };
        if let Some(MetaResponse::LeaseGranted(id)) = self.try_local_write(cmd).await? {
            return Ok(id);
        }
        let leader = self
            .leader_client()
            .await
            .ok_or_else(|| anyhow::anyhow!("no raft leader available for grant_lease"))?;
        leader.grant_lease(ttl_secs).await
    }

    async fn put_with_lease(&self, key: &str, value: Vec<u8>, lease_id: i64) -> Result<u64> {
        if self.is_ephemeral(key) {
            return Ok(self.put_ephemeral(key, value, None, Some(lease_id)).await);
        }
        let cmd = MetaCommand::Put {
            key: key.to_string(),
            value: value.clone(),
            expires_at_ms: None,
            lease_id: Some(lease_id),
        };
        if let Some(MetaResponse::Revision(r)) = self.try_local_write(cmd).await? {
            return Ok(r);
        }
        let leader = self
            .leader_client()
            .await
            .ok_or_else(|| anyhow::anyhow!("no raft leader available for put_with_lease"))?;
        leader.put_with_lease(key, value, lease_id).await
    }

    async fn keep_alive_lease(&self, lease_id: i64) -> Result<()> {
        let ttl_ms = {
            let guard = self.sm_inner.read().await;
            guard
                .sm
                .leases
                .get(&lease_id)
                .map(|r| r.ttl_ms)
                .unwrap_or(60_000)
        };
        let expires_at_ms = now_ms().saturating_add(ttl_ms);
        let cmd = MetaCommand::KeepAliveLease {
            lease_id,
            expires_at_ms,
        };
        if let Some(MetaResponse::LeaseRenewed(ok)) = self.try_local_write(cmd).await? {
            if ok {
                return Ok(());
            }
            anyhow::bail!("lease {lease_id} not found or expired");
        }
        let leader = self
            .leader_client()
            .await
            .ok_or_else(|| anyhow::anyhow!("no raft leader available for keep_alive_lease"))?;
        leader.keep_alive_lease(lease_id).await
    }

    async fn revoke_lease(&self, lease_id: i64) -> Result<u64> {
        let cmd = MetaCommand::RevokeLease { lease_id };
        if let Some(MetaResponse::Revision(r)) = self.try_local_write(cmd).await? {
            return Ok(r);
        }
        let leader = self
            .leader_client()
            .await
            .ok_or_else(|| anyhow::anyhow!("no raft leader available for revoke_lease"))?;
        leader.revoke_lease(lease_id).await
    }
}
