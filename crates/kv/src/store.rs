//! Tiered Rust KV tensor storage engine (L1 Host DRAM + L2 Local NVMe/Disk).
//!
//! Native, engine-agnostic Rust KV tensor storage engine enforcing:
//! - Content-addressed storage keyed by `(model_uid, chunk_hash)` with exact
//!   multi-replica holder reference counting (`holders: BTreeSet<String>`) so
//!   identical prefix chunks across replicas share one physical buffer and never
//!   drift capacity accounting when individual replicas are cleared
//! - Hard L1/L2 capacity limits with LRU eviction
//! - Automatic L1 -> L2 demotion under memory pressure and L2 -> L1 promotion on hit
//! - L2 disk metadata sidecar persistence (`.meta.json`) so restarting
//!   `nebula serve kv` automatically recovers all persisted L2 NVMe chunks
//! - Per-instance pin lease protection with bounded TTL (pinned chunks are never
//!   evicted until all active pins expire or are unpinned)
//! - Optional per-tenant byte quota isolation
//! - Atomic success/failure/eviction/hit/dedup/recovery counters

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use dashmap::DashMap;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Default KV chunk size in tokens.
pub const DEFAULT_CHUNK_TOKENS: usize = 256;

/// Storage tier for a KV chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum KvTier {
    /// Host RAM (L1).
    L1Dram,
    /// Local NVMe / SSD disk (L2).
    L2Disk,
}

impl KvTier {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::L1Dram => "L1Dram",
            Self::L2Disk => "L2Disk",
        }
    }

    /// Parse tier names case-insensitively (`L1Dram`, `l1`, `dram`, `L2Disk`, `l2`, `disk`, `nvme`).
    pub fn parse_loose(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "l1dram" | "l1" | "dram" | "cpu" | "ram" => Some(Self::L1Dram),
            "l2disk" | "l2" | "disk" | "nvme" | "localdisk" => Some(Self::L2Disk),
            _ => None,
        }
    }
}

/// Configuration for [`TieredKvStore`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KvStoreConfig {
    /// Maximum bytes held in L1 Host DRAM (0 disables L1 caching).
    pub l1_max_bytes: u64,
    /// Optional L2 disk directory for NVMe/SSD spill-over & restart recovery.
    pub l2_disk_dir: Option<PathBuf>,
    /// Maximum bytes held in L2 disk (0 disables L2).
    pub l2_max_bytes: u64,
    /// Default TTL in seconds for pin leases.
    pub default_pin_timeout_sec: u64,
    /// Optional per-tenant byte quota across L1 + L2.
    pub per_tenant_max_bytes: Option<u64>,
    /// Chunk alignment in tokens (default 256).
    pub chunk_tokens: usize,
}

impl Default for KvStoreConfig {
    fn default() -> Self {
        Self {
            l1_max_bytes: 5 * 1024 * 1024 * 1024, // 5 GiB
            l2_disk_dir: None,
            l2_max_bytes: 0,
            default_pin_timeout_sec: 300,
            per_tenant_max_bytes: None,
            chunk_tokens: DEFAULT_CHUNK_TOKENS,
        }
    }
}

/// Replica-scoped key addressing a KV chunk on behalf of an instance.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct KvChunkKey {
    pub model_uid: String,
    pub instance_id: String,
    pub chunk_hash: String,
}

impl KvChunkKey {
    pub fn new(
        model_uid: impl Into<String>,
        instance_id: impl Into<String>,
        chunk_hash: impl Into<String>,
    ) -> Self {
        Self {
            model_uid: model_uid.into(),
            instance_id: instance_id.into(),
            chunk_hash: chunk_hash.into(),
        }
    }

    fn blob_key(&self) -> BlobKey {
        BlobKey {
            model_uid: self.model_uid.clone(),
            chunk_hash: self.chunk_hash.clone(),
        }
    }
}

/// Content-addressed key for a unique physical KV chunk blob shared across replicas
/// of the same `model_uid`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
struct BlobKey {
    model_uid: String,
    chunk_hash: String,
}

impl BlobKey {
    fn new(model_uid: impl Into<String>, chunk_hash: impl Into<String>) -> Self {
        Self {
            model_uid: model_uid.into(),
            chunk_hash: chunk_hash.into(),
        }
    }

    fn disk_stem(&self) -> String {
        let mut h = Sha256::new();
        h.update(self.model_uid.as_bytes());
        h.update(b"\0");
        h.update(self.chunk_hash.as_bytes());
        let digest = h.finalize();
        let mut hex = String::with_capacity(64);
        for b in digest {
            use std::fmt::Write;
            let _ = write!(&mut hex, "{b:02x}");
        }
        hex
    }

    fn disk_paths(&self, dir: &Path) -> (PathBuf, PathBuf) {
        let stem = self.disk_stem();
        (
            dir.join(format!("{stem}.kv")),
            dir.join(format!("{stem}.meta.json")),
        )
    }
}

/// Public metadata describing a stored KV chunk.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KvChunkMeta {
    pub model_uid: String,
    pub instance_id: String,
    pub tenant_id: Option<String>,
    pub chunk_hash: String,
    pub token_count: u64,
    pub byte_len: u64,
    pub tier: KvTier,
    pub created_at_ms: u64,
    pub last_accessed_ms: u64,
    pub pin_expires_at_ms: Option<u64>,
}

/// Errors returned by [`TieredKvStore`].
#[derive(Debug, thiserror::Error)]
pub enum KvStoreError {
    #[error("chunk size ({size} bytes) exceeds configured capacity ({capacity} bytes)")]
    ChunkTooLarge { size: u64, capacity: u64 },
    #[error(
        "tenant '{tenant_id}' KV quota exceeded (used={used}, incoming={incoming}, limit={limit})"
    )]
    TenantQuotaExceeded {
        tenant_id: String,
        used: u64,
        incoming: u64,
        limit: u64,
    },
    #[error("insufficient evictable space in KV store (all remaining chunks are pinned)")]
    NoEvictableCapacity,
    #[error("L2 disk I/O error: {0}")]
    Io(#[from] std::io::Error),
}

/// Snapshot of store metrics for JSON stats and Prometheus export.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct KvStoreStats {
    pub l1_bytes: u64,
    pub l1_max_bytes: u64,
    pub l1_chunks: usize,
    pub l2_bytes: u64,
    pub l2_max_bytes: u64,
    pub l2_chunks: usize,
    pub l2_recovered_chunks: u64,
    pub pinned_chunks: usize,
    pub dedup_hit_total: u64,
    pub shared_get_hit_total: u64,
    pub put_ok_total: u64,
    pub put_failed_total: u64,
    pub get_l1_hit_total: u64,
    pub get_l2_hit_total: u64,
    pub get_miss_total: u64,
    pub evict_l1_to_l2_total: u64,
    pub evict_drop_total: u64,
    pub pin_ok_total: u64,
    pub pin_failed_total: u64,
    pub unpin_ok_total: u64,
    pub clear_ok_total: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BlobMeta {
    model_uid: String,
    chunk_hash: String,
    tenant_id: Option<String>,
    token_count: u64,
    byte_len: u64,
    created_at_ms: u64,
    last_accessed_ms: u64,
    /// Distinct replica `instance_id`s referencing this physical chunk.
    holders: BTreeSet<String>,
    /// Active per-instance pin leases (`instance_id -> expires_at_ms`).
    pins: BTreeMap<String, u64>,
}

impl BlobMeta {
    fn max_active_pin(&self, now: u64) -> Option<u64> {
        self.pins.values().copied().filter(|&exp| exp > now).max()
    }

    fn is_pinned(&self, now: u64) -> bool {
        self.max_active_pin(now).is_some()
    }

    fn to_chunk_meta(&self, instance_id: &str, tier: KvTier, now: u64) -> KvChunkMeta {
        KvChunkMeta {
            model_uid: self.model_uid.clone(),
            instance_id: instance_id.to_string(),
            tenant_id: self.tenant_id.clone(),
            chunk_hash: self.chunk_hash.clone(),
            token_count: self.token_count,
            byte_len: self.byte_len,
            tier,
            created_at_ms: self.created_at_ms,
            last_accessed_ms: self.last_accessed_ms,
            pin_expires_at_ms: self.max_active_pin(now),
        }
    }
}

#[derive(Debug, Clone)]
struct L1Blob {
    data: Bytes,
    meta: BlobMeta,
}

#[derive(Debug, Clone)]
struct L2Blob {
    data_path: PathBuf,
    meta_path: PathBuf,
    meta: BlobMeta,
}

#[derive(Default)]
struct StoreMetrics {
    l1_bytes: AtomicU64,
    l2_bytes: AtomicU64,
    l2_recovered_chunks: AtomicU64,
    dedup_hit: AtomicU64,
    shared_get_hit: AtomicU64,
    put_ok: AtomicU64,
    put_failed: AtomicU64,
    get_l1_hit: AtomicU64,
    get_l2_hit: AtomicU64,
    get_miss: AtomicU64,
    evict_l1_to_l2: AtomicU64,
    evict_drop: AtomicU64,
    pin_ok: AtomicU64,
    pin_failed: AtomicU64,
    unpin_ok: AtomicU64,
    clear_ok: AtomicU64,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Thread-safe content-addressed L1 DRAM + persistent L2 Disk tiered KV tensor store.
pub struct TieredKvStore {
    config: KvStoreConfig,
    l1: DashMap<BlobKey, L1Blob>,
    l2: DashMap<BlobKey, L2Blob>,
    tenant_bytes: DashMap<String, u64>,
    metrics: StoreMetrics,
}

impl TieredKvStore {
    /// Construct a new store, automatically recovering any valid L2 chunks persisted
    /// in `config.l2_disk_dir` from a previous run of `nebula serve kv`.
    pub fn new(config: KvStoreConfig) -> Result<Self, KvStoreError> {
        if let Some(ref dir) = config.l2_disk_dir {
            if config.l2_max_bytes > 0 {
                std::fs::create_dir_all(dir)?;
            }
        }
        let store = Self {
            config,
            l1: DashMap::new(),
            l2: DashMap::new(),
            tenant_bytes: DashMap::new(),
            metrics: StoreMetrics::default(),
        };
        store.recover_l2_from_disk()?;
        Ok(store)
    }

    pub fn config(&self) -> &KvStoreConfig {
        &self.config
    }

    fn l2_enabled(&self) -> bool {
        self.config.l2_disk_dir.is_some() && self.config.l2_max_bytes > 0
    }

    /// Scan `l2_disk_dir` for `.meta.json` + `.kv` pairs and rebuild the L2 index.
    fn recover_l2_from_disk(&self) -> Result<(), KvStoreError> {
        if !self.l2_enabled() {
            return Ok(());
        }
        let Some(ref dir) = self.config.l2_disk_dir else {
            return Ok(());
        };
        let now = now_ms();
        let mut candidates: Vec<(BlobKey, PathBuf, PathBuf, BlobMeta)> = Vec::new();

        for entry in std::fs::read_dir(dir)? {
            let Ok(entry) = entry else { continue };
            let meta_path = entry.path();
            let Some(name) = meta_path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            let Some(stem) = name.strip_suffix(".meta.json") else {
                continue;
            };
            let data_path = dir.join(format!("{stem}.kv"));
            let Ok(data_meta) = std::fs::metadata(&data_path) else {
                // Orphan sidecar without backing blob file: clean up.
                let _ = std::fs::remove_file(&meta_path);
                continue;
            };
            let Ok(raw) = std::fs::read(&meta_path) else {
                continue;
            };
            let Ok(mut blob_meta) = serde_json::from_slice::<BlobMeta>(&raw) else {
                continue;
            };
            if data_meta.len() != blob_meta.byte_len || blob_meta.holders.is_empty() {
                continue;
            }
            // Drop expired pin leases on recovery.
            blob_meta.pins.retain(|_, exp| *exp > now);
            let key = BlobKey::new(blob_meta.model_uid.clone(), blob_meta.chunk_hash.clone());
            candidates.push((key, data_path, meta_path, blob_meta));
        }

        // Load most-recently-accessed chunks first so we never exceed `l2_max_bytes`.
        candidates.sort_by(|a, b| b.3.last_accessed_ms.cmp(&a.3.last_accessed_ms));

        let mut recovered = 0u64;
        for (key, data_path, meta_path, blob_meta) in candidates {
            let cur = self.metrics.l2_bytes.load(Ordering::Relaxed);
            if cur.saturating_add(blob_meta.byte_len) > self.config.l2_max_bytes {
                // Excess persisted chunks beyond configured cap are pruned on boot.
                let _ = std::fs::remove_file(&data_path);
                let _ = std::fs::remove_file(&meta_path);
                continue;
            }
            let bytes = blob_meta.byte_len;
            let tenant = blob_meta.tenant_id.clone();
            self.l2.insert(
                key,
                L2Blob {
                    data_path,
                    meta_path,
                    meta: blob_meta,
                },
            );
            self.metrics.l2_bytes.fetch_add(bytes, Ordering::Relaxed);
            self.add_tenant_bytes(&tenant, bytes);
            recovered += 1;
        }

        if recovered > 0 {
            self.metrics
                .l2_recovered_chunks
                .store(recovered, Ordering::Relaxed);
            tracing::info!(
                recovered_chunks = recovered,
                l2_bytes = self.metrics.l2_bytes.load(Ordering::Relaxed),
                dir = %dir.display(),
                "recovered persisted L2 KV chunks from disk"
            );
        }
        Ok(())
    }

    fn add_tenant_bytes(&self, tenant_id: &Option<String>, delta: u64) {
        if let Some(t) = tenant_id {
            let mut entry = self.tenant_bytes.entry(t.clone()).or_insert(0);
            *entry = entry.saturating_add(delta);
        }
    }

    fn sub_tenant_bytes(&self, tenant_id: &Option<String>, delta: u64) {
        if let Some(t) = tenant_id {
            if let Some(mut entry) = self.tenant_bytes.get_mut(t) {
                *entry = entry.saturating_sub(delta);
            }
        }
    }

    /// Store a KV tensor chunk into L1 DRAM (or directly to L2 if L1 is disabled).
    ///
    /// Content-addressed by `(model_uid, chunk_hash)`: if another replica of the
    /// same `model_uid` already stored this chunk with identical byte length, the
    /// new replica is attached to the existing blob's `holders` set without
    /// duplicating memory or disk usage.
    pub fn put(
        &self,
        key: KvChunkKey,
        data: Bytes,
        token_count: u64,
        tenant_id: Option<String>,
    ) -> Result<KvChunkMeta, KvStoreError> {
        let size = data.len() as u64;
        let now = now_ms();
        let blob_key = key.blob_key();

        // Fast path: chunk already exists in L1 with identical byte length -> attach holder (zero-copy dedup).
        if let Some(mut entry) = self.l1.get_mut(&blob_key) {
            if entry.meta.byte_len == size {
                let inserted_new_holder = entry.meta.holders.insert(key.instance_id.clone());
                entry.meta.last_accessed_ms = now;
                if inserted_new_holder {
                    self.metrics.dedup_hit.fetch_add(1, Ordering::Relaxed);
                }
                self.metrics.put_ok.fetch_add(1, Ordering::Relaxed);
                return Ok(entry
                    .meta
                    .to_chunk_meta(&key.instance_id, KvTier::L1Dram, now));
            }
        }

        // Fast path: chunk already exists in L2 with identical byte length -> attach holder & persist sidecar.
        if let Some(mut entry) = self.l2.get_mut(&blob_key) {
            if entry.meta.byte_len == size {
                let inserted_new_holder = entry.meta.holders.insert(key.instance_id.clone());
                entry.meta.last_accessed_ms = now;
                let _ = write_sidecar(&entry.meta_path, &entry.meta);
                if inserted_new_holder {
                    self.metrics.dedup_hit.fetch_add(1, Ordering::Relaxed);
                }
                self.metrics.put_ok.fetch_add(1, Ordering::Relaxed);
                return Ok(entry
                    .meta
                    .to_chunk_meta(&key.instance_id, KvTier::L2Disk, now));
            }
        }

        // Different payload length for same `(model_uid, chunk_hash)`: replace physical blob cleanly.
        self.remove_blob_physical(&blob_key);

        if let (Some(limit), Some(ref t)) = (self.config.per_tenant_max_bytes, &tenant_id) {
            let used = self.tenant_bytes.get(t).map(|v| *v).unwrap_or(0);
            if used.saturating_add(size) > limit {
                self.metrics.put_failed.fetch_add(1, Ordering::Relaxed);
                return Err(KvStoreError::TenantQuotaExceeded {
                    tenant_id: t.clone(),
                    used,
                    incoming: size,
                    limit,
                });
            }
        }

        let mut holders = BTreeSet::new();
        holders.insert(key.instance_id.clone());
        let blob_meta = BlobMeta {
            model_uid: key.model_uid.clone(),
            chunk_hash: key.chunk_hash.clone(),
            tenant_id: tenant_id.clone(),
            token_count,
            byte_len: size,
            created_at_ms: now,
            last_accessed_ms: now,
            holders,
            pins: BTreeMap::new(),
        };

        if self.config.l1_max_bytes > 0 {
            if size > self.config.l1_max_bytes {
                if self.l2_enabled() && size <= self.config.l2_max_bytes {
                    return self.put_l2(blob_key, &key.instance_id, data, blob_meta, now);
                }
                self.metrics.put_failed.fetch_add(1, Ordering::Relaxed);
                return Err(KvStoreError::ChunkTooLarge {
                    size,
                    capacity: self.config.l1_max_bytes.max(self.config.l2_max_bytes),
                });
            }

            if let Err(e) = self.ensure_l1_space(size, now) {
                self.metrics.put_failed.fetch_add(1, Ordering::Relaxed);
                return Err(e);
            }

            let out = blob_meta.to_chunk_meta(&key.instance_id, KvTier::L1Dram, now);
            self.l1.insert(
                blob_key,
                L1Blob {
                    data,
                    meta: blob_meta,
                },
            );
            self.metrics.l1_bytes.fetch_add(size, Ordering::Relaxed);
            self.add_tenant_bytes(&tenant_id, size);
            self.metrics.put_ok.fetch_add(1, Ordering::Relaxed);
            Ok(out)
        } else if self.l2_enabled() {
            if size > self.config.l2_max_bytes {
                self.metrics.put_failed.fetch_add(1, Ordering::Relaxed);
                return Err(KvStoreError::ChunkTooLarge {
                    size,
                    capacity: self.config.l2_max_bytes,
                });
            }
            self.put_l2(blob_key, &key.instance_id, data, blob_meta, now)
        } else {
            self.metrics.put_failed.fetch_add(1, Ordering::Relaxed);
            Err(KvStoreError::ChunkTooLarge { size, capacity: 0 })
        }
    }

    fn put_l2(
        &self,
        blob_key: BlobKey,
        instance_id: &str,
        data: Bytes,
        blob_meta: BlobMeta,
        now: u64,
    ) -> Result<KvChunkMeta, KvStoreError> {
        let size = blob_meta.byte_len;
        if let Err(e) = self.ensure_l2_space(size, now) {
            self.metrics.put_failed.fetch_add(1, Ordering::Relaxed);
            return Err(e);
        }
        let dir =
            self.config.l2_disk_dir.as_ref().ok_or_else(|| {
                KvStoreError::Io(std::io::Error::other("l2_disk_dir not configured"))
            })?;
        let (data_path, meta_path) = blob_key.disk_paths(dir);
        write_atomic(&data_path, &data)?;
        write_sidecar(&meta_path, &blob_meta)?;

        let out = blob_meta.to_chunk_meta(instance_id, KvTier::L2Disk, now);
        let tenant = blob_meta.tenant_id.clone();
        self.l2.insert(
            blob_key,
            L2Blob {
                data_path,
                meta_path,
                meta: blob_meta,
            },
        );
        self.metrics.l2_bytes.fetch_add(size, Ordering::Relaxed);
        self.add_tenant_bytes(&tenant, size);
        self.metrics.put_ok.fetch_add(1, Ordering::Relaxed);
        Ok(out)
    }

    /// Retrieve a KV chunk held by `key.instance_id`, checking L1 first and promoting
    /// from L2 on L2 hit. Returns `None` if `key.instance_id` is not a holder (callers
    /// wanting cross-replica prefix sharing should use [`Self::get_shared`]).
    pub fn get(&self, key: &KvChunkKey) -> Option<(Bytes, KvChunkMeta)> {
        let blob_key = key.blob_key();
        let is_holder = self
            .l1
            .get(&blob_key)
            .is_some_and(|e| e.meta.holders.contains(&key.instance_id))
            || self
                .l2
                .get(&blob_key)
                .is_some_and(|e| e.meta.holders.contains(&key.instance_id));
        if !is_holder {
            self.metrics.get_miss.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        self.get_blob(&blob_key, &key.instance_id)
    }

    /// Fetch a shared KV chunk for `(model_uid, chunk_hash)` written by *any* replica
    /// of the same model (enables cross-replica prefix sharing for replicated engines
    /// such as `xengine`, `vllm`, and `sglang`).
    /// Fast O(1) existence check across L1 DRAM and L2 NVMe for shared cross-replica chunks.
    pub fn has_shared(&self, model_uid: &str, chunk_hash: &str) -> bool {
        let blob_key = BlobKey::new(model_uid, chunk_hash);
        self.l1.contains_key(&blob_key) || self.l2.contains_key(&blob_key)
    }

    pub fn get_shared(&self, model_uid: &str, chunk_hash: &str) -> Option<(Bytes, KvChunkMeta)> {
        let blob_key = BlobKey::new(model_uid, chunk_hash);
        let first_holder = self
            .l1
            .get(&blob_key)
            .and_then(|e| e.meta.holders.iter().next().cloned())
            .or_else(|| {
                self.l2
                    .get(&blob_key)
                    .and_then(|e| e.meta.holders.iter().next().cloned())
            })?;
        let res = self.get_blob(&blob_key, &first_holder);
        if res.is_some() {
            self.metrics.shared_get_hit.fetch_add(1, Ordering::Relaxed);
        }
        res
    }

    fn get_blob(&self, blob_key: &BlobKey, report_instance: &str) -> Option<(Bytes, KvChunkMeta)> {
        let now = now_ms();
        if let Some(mut entry) = self.l1.get_mut(blob_key) {
            entry.meta.last_accessed_ms = now;
            self.metrics.get_l1_hit.fetch_add(1, Ordering::Relaxed);
            return Some((
                entry.data.clone(),
                entry
                    .meta
                    .to_chunk_meta(report_instance, KvTier::L1Dram, now),
            ));
        }

        if let Some(entry) = self.l2.get(blob_key) {
            let data_path = entry.data_path.clone();
            let mut blob_meta = entry.meta.clone();
            drop(entry);

            if let Ok(raw) = std::fs::read(&data_path) {
                let data = Bytes::from(raw);
                blob_meta.last_accessed_ms = now;
                self.metrics.get_l2_hit.fetch_add(1, Ordering::Relaxed);

                // Best-effort promote L2 -> L1 when L1 is enabled and chunk fits.
                if self.config.l1_max_bytes >= blob_meta.byte_len
                    && self.ensure_l1_space(blob_meta.byte_len, now).is_ok()
                {
                    if let Some((_, removed)) = self.l2.remove(blob_key) {
                        let _ = std::fs::remove_file(&removed.data_path);
                        let _ = std::fs::remove_file(&removed.meta_path);
                        self.metrics
                            .l2_bytes
                            .fetch_sub(removed.meta.byte_len, Ordering::Relaxed);
                        let out = blob_meta.to_chunk_meta(report_instance, KvTier::L1Dram, now);
                        let bytes = blob_meta.byte_len;
                        self.l1.insert(
                            blob_key.clone(),
                            L1Blob {
                                data: data.clone(),
                                meta: blob_meta,
                            },
                        );
                        self.metrics.l1_bytes.fetch_add(bytes, Ordering::Relaxed);
                        return Some((data, out));
                    }
                } else if let Some(mut e) = self.l2.get_mut(blob_key) {
                    e.meta.last_accessed_ms = now;
                    let _ = write_sidecar(&e.meta_path, &e.meta);
                }
                let out = blob_meta.to_chunk_meta(report_instance, KvTier::L2Disk, now);
                return Some((data, out));
            }
        }

        self.metrics.get_miss.fetch_add(1, Ordering::Relaxed);
        None
    }

    /// Check whether a chunk exists for `key.instance_id` and which tier holds it.
    pub fn contains(&self, key: &KvChunkKey) -> Option<KvTier> {
        let blob_key = key.blob_key();
        if self
            .l1
            .get(&blob_key)
            .is_some_and(|e| e.meta.holders.contains(&key.instance_id))
        {
            return Some(KvTier::L1Dram);
        }
        if self
            .l2
            .get(&blob_key)
            .is_some_and(|e| e.meta.holders.contains(&key.instance_id))
        {
            return Some(KvTier::L2Disk);
        }
        None
    }

    /// Detach `key.instance_id` from a chunk; frees physical storage only when the
    /// last holder detaches. Returns the chunk's token count if `instance_id` held it.
    pub fn delete(&self, key: &KvChunkKey) -> Option<u64> {
        let blob_key = key.blob_key();
        self.detach_holder(&blob_key, &key.instance_id, None)
    }

    /// Detach `instance_id` from `blob_key` (optionally restricted to `tier_filter`).
    /// Frees the physical blob and reclaims L1/L2 + tenant bytes iff no holders remain.
    fn detach_holder(
        &self,
        blob_key: &BlobKey,
        instance_id: &str,
        tier_filter: Option<KvTier>,
    ) -> Option<u64> {
        if tier_filter.is_none() || tier_filter == Some(KvTier::L1Dram) {
            let mut should_remove = false;
            let mut tokens = None;
            if let Some(mut entry) = self.l1.get_mut(blob_key) {
                if entry.meta.holders.remove(instance_id) {
                    entry.meta.pins.remove(instance_id);
                    tokens = Some(entry.meta.token_count);
                    should_remove = entry.meta.holders.is_empty();
                }
            }
            if should_remove {
                if let Some((_, removed)) = self.l1.remove(blob_key) {
                    self.metrics
                        .l1_bytes
                        .fetch_sub(removed.meta.byte_len, Ordering::Relaxed);
                    self.sub_tenant_bytes(&removed.meta.tenant_id, removed.meta.byte_len);
                }
            }
            if tokens.is_some() {
                return tokens;
            }
        }

        if tier_filter.is_none() || tier_filter == Some(KvTier::L2Disk) {
            let mut should_remove = false;
            let mut tokens = None;
            if let Some(mut entry) = self.l2.get_mut(blob_key) {
                if entry.meta.holders.remove(instance_id) {
                    entry.meta.pins.remove(instance_id);
                    tokens = Some(entry.meta.token_count);
                    should_remove = entry.meta.holders.is_empty();
                    if !should_remove {
                        let _ = write_sidecar(&entry.meta_path, &entry.meta);
                    }
                }
            }
            if should_remove {
                if let Some((_, removed)) = self.l2.remove(blob_key) {
                    let _ = std::fs::remove_file(&removed.data_path);
                    let _ = std::fs::remove_file(&removed.meta_path);
                    self.metrics
                        .l2_bytes
                        .fetch_sub(removed.meta.byte_len, Ordering::Relaxed);
                    self.sub_tenant_bytes(&removed.meta.tenant_id, removed.meta.byte_len);
                }
            }
            if tokens.is_some() {
                return tokens;
            }
        }

        None
    }

    fn remove_blob_physical(&self, blob_key: &BlobKey) {
        if let Some((_, removed)) = self.l1.remove(blob_key) {
            self.metrics
                .l1_bytes
                .fetch_sub(removed.meta.byte_len, Ordering::Relaxed);
            self.sub_tenant_bytes(&removed.meta.tenant_id, removed.meta.byte_len);
        }
        if let Some((_, removed)) = self.l2.remove(blob_key) {
            let _ = std::fs::remove_file(&removed.data_path);
            let _ = std::fs::remove_file(&removed.meta_path);
            self.metrics
                .l2_bytes
                .fetch_sub(removed.meta.byte_len, Ordering::Relaxed);
            self.sub_tenant_bytes(&removed.meta.tenant_id, removed.meta.byte_len);
        }
    }

    /// Pin matching chunks held by `instance_id` until `now + ttl_sec`.
    /// Returns total pinned tokens.
    pub fn pin_chunks(
        &self,
        instance_id: &str,
        chunk_hashes: &[String],
        tier_filter: Option<KvTier>,
        ttl_sec: Option<u64>,
    ) -> u64 {
        let ttl = ttl_sec.unwrap_or(self.config.default_pin_timeout_sec);
        let expires_at = now_ms().saturating_add(ttl.saturating_mul(1_000));
        let mut pinned_tokens = 0u64;

        for hash in chunk_hashes {
            let mut matched = false;
            if tier_filter.is_none() || tier_filter == Some(KvTier::L1Dram) {
                for mut entry in self.l1.iter_mut() {
                    if entry.key().chunk_hash == *hash && entry.meta.holders.contains(instance_id) {
                        entry.meta.pins.insert(instance_id.to_string(), expires_at);
                        pinned_tokens += entry.meta.token_count;
                        matched = true;
                    }
                }
            }
            if !matched && (tier_filter.is_none() || tier_filter == Some(KvTier::L2Disk)) {
                for mut entry in self.l2.iter_mut() {
                    if entry.key().chunk_hash == *hash && entry.meta.holders.contains(instance_id) {
                        entry.meta.pins.insert(instance_id.to_string(), expires_at);
                        let _ = write_sidecar(&entry.meta_path, &entry.meta);
                        pinned_tokens += entry.meta.token_count;
                    }
                }
            }
        }

        if pinned_tokens > 0 {
            self.metrics.pin_ok.fetch_add(1, Ordering::Relaxed);
        } else {
            self.metrics.pin_failed.fetch_add(1, Ordering::Relaxed);
        }
        pinned_tokens
    }

    /// Explicitly unpin matching chunks for `instance_id`. Returns number of chunks unpinned.
    pub fn unpin_chunks(&self, instance_id: &str, chunk_hashes: &[String]) -> u64 {
        let mut unpinned = 0u64;
        for hash in chunk_hashes {
            for mut entry in self.l1.iter_mut() {
                if entry.key().chunk_hash == *hash && entry.meta.pins.remove(instance_id).is_some()
                {
                    unpinned += 1;
                }
            }
            for mut entry in self.l2.iter_mut() {
                if entry.key().chunk_hash == *hash && entry.meta.pins.remove(instance_id).is_some()
                {
                    let _ = write_sidecar(&entry.meta_path, &entry.meta);
                    unpinned += 1;
                }
            }
        }
        self.metrics.unpin_ok.fetch_add(1, Ordering::Relaxed);
        unpinned
    }

    /// Clear all chunk references belonging to `instance_id` (optionally filtered by tier).
    /// Physical blobs still referenced by sibling replicas stay alive with exact byte accounting!
    /// Returns total detached tokens for `instance_id`.
    pub fn clear_instance(&self, instance_id: &str, tier_filter: Option<KvTier>) -> u64 {
        let mut cleared_tokens = 0u64;

        if tier_filter.is_none() || tier_filter == Some(KvTier::L1Dram) {
            let keys: Vec<BlobKey> = self
                .l1
                .iter()
                .filter(|e| e.meta.holders.contains(instance_id))
                .map(|e| e.key().clone())
                .collect();
            for k in keys {
                if let Some(t) = self.detach_holder(&k, instance_id, Some(KvTier::L1Dram)) {
                    cleared_tokens += t;
                }
            }
        }

        if tier_filter.is_none() || tier_filter == Some(KvTier::L2Disk) {
            let keys: Vec<BlobKey> = self
                .l2
                .iter()
                .filter(|e| e.meta.holders.contains(instance_id))
                .map(|e| e.key().clone())
                .collect();
            for k in keys {
                if let Some(t) = self.detach_holder(&k, instance_id, Some(KvTier::L2Disk)) {
                    cleared_tokens += t;
                }
            }
        }

        self.metrics.clear_ok.fetch_add(1, Ordering::Relaxed);
        cleared_tokens
    }

    /// List all distinct `instance_id`s currently holding chunks for `model_uid`.
    pub fn instances_for_model(&self, model_uid: &str) -> Vec<String> {
        let mut set = BTreeSet::new();
        for e in self.l1.iter() {
            if e.key().model_uid == model_uid {
                for h in &e.meta.holders {
                    set.insert(h.clone());
                }
            }
        }
        for e in self.l2.iter() {
            if e.key().model_uid == model_uid {
                for h in &e.meta.holders {
                    set.insert(h.clone());
                }
            }
        }
        set.into_iter().collect()
    }

    /// Count contiguous prefix chunks starting at index 0 held by `instance_id` for `model_uid`.
    pub fn lookup_contiguous_prefix(
        &self,
        model_uid: &str,
        instance_id: &str,
        chunk_hashes: &[String],
    ) -> Option<(KvTier, u64)> {
        let mut matched_tokens = 0u64;
        let mut best_tier: Option<KvTier> = None;

        for hash in chunk_hashes {
            let key = BlobKey::new(model_uid, hash);
            if let Some(e) = self.l1.get(&key) {
                if e.meta.holders.contains(instance_id) {
                    matched_tokens += e.meta.token_count;
                    best_tier = Some(KvTier::L1Dram);
                    continue;
                }
            }
            if let Some(e) = self.l2.get(&key) {
                if e.meta.holders.contains(instance_id) {
                    matched_tokens += e.meta.token_count;
                    if best_tier.is_none() {
                        best_tier = Some(KvTier::L2Disk);
                    }
                    continue;
                }
            }
            break;
        }

        best_tier.map(|tier| (tier, matched_tokens))
    }

    /// Clear expired pin timestamps (does not evict data; makes chunks evictable again).
    pub fn sweep_expired_pins(&self) -> usize {
        let now = now_ms();
        let mut swept = 0usize;
        for mut e in self.l1.iter_mut() {
            let before = e.meta.pins.len();
            e.meta.pins.retain(|_, exp| *exp > now);
            swept += before.saturating_sub(e.meta.pins.len());
        }
        for mut e in self.l2.iter_mut() {
            let before = e.meta.pins.len();
            e.meta.pins.retain(|_, exp| *exp > now);
            let removed = before.saturating_sub(e.meta.pins.len());
            if removed > 0 {
                let _ = write_sidecar(&e.meta_path, &e.meta);
                swept += removed;
            }
        }
        swept
    }

    /// Snapshot current store metrics.
    pub fn stats(&self) -> KvStoreStats {
        let now = now_ms();
        let pinned_l1 = self.l1.iter().filter(|e| e.meta.is_pinned(now)).count();
        let pinned_l2 = self.l2.iter().filter(|e| e.meta.is_pinned(now)).count();
        KvStoreStats {
            l1_bytes: self.metrics.l1_bytes.load(Ordering::Relaxed),
            l1_max_bytes: self.config.l1_max_bytes,
            l1_chunks: self.l1.len(),
            l2_bytes: self.metrics.l2_bytes.load(Ordering::Relaxed),
            l2_max_bytes: self.config.l2_max_bytes,
            l2_chunks: self.l2.len(),
            l2_recovered_chunks: self.metrics.l2_recovered_chunks.load(Ordering::Relaxed),
            pinned_chunks: pinned_l1 + pinned_l2,
            dedup_hit_total: self.metrics.dedup_hit.load(Ordering::Relaxed),
            shared_get_hit_total: self.metrics.shared_get_hit.load(Ordering::Relaxed),
            put_ok_total: self.metrics.put_ok.load(Ordering::Relaxed),
            put_failed_total: self.metrics.put_failed.load(Ordering::Relaxed),
            get_l1_hit_total: self.metrics.get_l1_hit.load(Ordering::Relaxed),
            get_l2_hit_total: self.metrics.get_l2_hit.load(Ordering::Relaxed),
            get_miss_total: self.metrics.get_miss.load(Ordering::Relaxed),
            evict_l1_to_l2_total: self.metrics.evict_l1_to_l2.load(Ordering::Relaxed),
            evict_drop_total: self.metrics.evict_drop.load(Ordering::Relaxed),
            pin_ok_total: self.metrics.pin_ok.load(Ordering::Relaxed),
            pin_failed_total: self.metrics.pin_failed.load(Ordering::Relaxed),
            unpin_ok_total: self.metrics.unpin_ok.load(Ordering::Relaxed),
            clear_ok_total: self.metrics.clear_ok.load(Ordering::Relaxed),
        }
    }

    fn ensure_l1_space(&self, needed: u64, now: u64) -> Result<(), KvStoreError> {
        while self
            .metrics
            .l1_bytes
            .load(Ordering::Relaxed)
            .saturating_add(needed)
            > self.config.l1_max_bytes
        {
            let victim = self
                .l1
                .iter()
                .filter(|e| !e.meta.is_pinned(now))
                .min_by_key(|e| e.meta.last_accessed_ms)
                .map(|e| e.key().clone());

            let Some(victim_key) = victim else {
                return Err(KvStoreError::NoEvictableCapacity);
            };

            if let Some((_, removed)) = self.l1.remove(&victim_key) {
                self.metrics
                    .l1_bytes
                    .fetch_sub(removed.meta.byte_len, Ordering::Relaxed);

                // Spill to L2 disk if configured and chunk fits.
                if self.l2_enabled()
                    && removed.meta.byte_len <= self.config.l2_max_bytes
                    && self.ensure_l2_space(removed.meta.byte_len, now).is_ok()
                {
                    if let Some(ref dir) = self.config.l2_disk_dir {
                        let (data_path, meta_path) = victim_key.disk_paths(dir);
                        if write_atomic(&data_path, &removed.data).is_ok()
                            && write_sidecar(&meta_path, &removed.meta).is_ok()
                        {
                            let bytes = removed.meta.byte_len;
                            self.l2.insert(
                                victim_key,
                                L2Blob {
                                    data_path,
                                    meta_path,
                                    meta: removed.meta,
                                },
                            );
                            self.metrics.l2_bytes.fetch_add(bytes, Ordering::Relaxed);
                            self.metrics.evict_l1_to_l2.fetch_add(1, Ordering::Relaxed);
                            continue;
                        }
                    }
                }

                // Otherwise drop permanently and reclaim tenant accounting.
                self.sub_tenant_bytes(&removed.meta.tenant_id, removed.meta.byte_len);
                self.metrics.evict_drop.fetch_add(1, Ordering::Relaxed);
            }
        }
        Ok(())
    }

    fn ensure_l2_space(&self, needed: u64, now: u64) -> Result<(), KvStoreError> {
        while self
            .metrics
            .l2_bytes
            .load(Ordering::Relaxed)
            .saturating_add(needed)
            > self.config.l2_max_bytes
        {
            let victim = self
                .l2
                .iter()
                .filter(|e| !e.meta.is_pinned(now))
                .min_by_key(|e| e.meta.last_accessed_ms)
                .map(|e| e.key().clone());

            let Some(victim_key) = victim else {
                return Err(KvStoreError::NoEvictableCapacity);
            };

            if let Some((_, removed)) = self.l2.remove(&victim_key) {
                let _ = std::fs::remove_file(&removed.data_path);
                let _ = std::fs::remove_file(&removed.meta_path);
                self.metrics
                    .l2_bytes
                    .fetch_sub(removed.meta.byte_len, Ordering::Relaxed);
                self.sub_tenant_bytes(&removed.meta.tenant_id, removed.meta.byte_len);
                self.metrics.evict_drop.fetch_add(1, Ordering::Relaxed);
            }
        }
        Ok(())
    }
}

fn write_atomic(path: &Path, data: &[u8]) -> Result<(), std::io::Error> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, data)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn write_sidecar(path: &Path, meta: &BlobMeta) -> Result<(), std::io::Error> {
    let encoded = serde_json::to_vec(meta).map_err(std::io::Error::other)?;
    write_atomic(path, &encoded)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "nebula-kv-test-{tag}-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn l1_put_get_and_lru_eviction_to_l2_and_promotion() {
        let l2_dir = tmp_dir("l1-l2");
        let store = TieredKvStore::new(KvStoreConfig {
            l1_max_bytes: 100,
            l2_disk_dir: Some(l2_dir.clone()),
            l2_max_bytes: 200,
            ..Default::default()
        })
        .unwrap();

        let k1 = KvChunkKey::new("qwen", "qwen-0", "h1");
        let k2 = KvChunkKey::new("qwen", "qwen-0", "h2");
        let k3 = KvChunkKey::new("qwen", "qwen-0", "h3");

        store
            .put(k1.clone(), Bytes::from(vec![1u8; 60]), 256, None)
            .unwrap();
        // k2 forces k1 to spill to L2 (60 + 60 > 100)
        store
            .put(k2.clone(), Bytes::from(vec![2u8; 60]), 256, None)
            .unwrap();

        assert_eq!(store.contains(&k1), Some(KvTier::L2Disk));
        assert_eq!(store.contains(&k2), Some(KvTier::L1Dram));

        // Reading k1 hits L2 and promotes it back to L1 (spilling k2 to L2).
        let (data, meta) = store.get(&k1).unwrap();
        assert_eq!(data.len(), 60);
        assert_eq!(data[0], 1);
        assert_eq!(meta.tier, KvTier::L1Dram);
        assert_eq!(store.contains(&k1), Some(KvTier::L1Dram));
        assert_eq!(store.contains(&k2), Some(KvTier::L2Disk));

        // k3 fits in L1 by spilling k1 to L2; L2 holds k1 + k2 = 120 <= 200.
        store
            .put(k3.clone(), Bytes::from(vec![3u8; 60]), 256, None)
            .unwrap();
        assert_eq!(store.stats().l1_chunks, 1);
        assert_eq!(store.stats().l2_chunks, 2);

        let _ = std::fs::remove_dir_all(&l2_dir);
    }

    #[test]
    fn pinned_chunks_resist_eviction_until_unpinned() {
        let store = TieredKvStore::new(KvStoreConfig {
            l1_max_bytes: 100,
            l2_disk_dir: None,
            l2_max_bytes: 0,
            ..Default::default()
        })
        .unwrap();

        let k1 = KvChunkKey::new("qwen", "qwen-0", "h1");
        let k2 = KvChunkKey::new("qwen", "qwen-0", "h2");
        store
            .put(k1.clone(), Bytes::from(vec![1u8; 60]), 256, None)
            .unwrap();

        let pinned = store.pin_chunks("qwen-0", &["h1".to_string()], None, Some(60));
        assert_eq!(pinned, 256);

        // k2 cannot evict pinned k1.
        let err = store.put(k2.clone(), Bytes::from(vec![2u8; 60]), 256, None);
        assert!(matches!(err, Err(KvStoreError::NoEvictableCapacity)));

        // Unpin k1 -> k2 now succeeds by evicting k1.
        assert_eq!(store.unpin_chunks("qwen-0", &["h1".to_string()]), 1);
        store
            .put(k2.clone(), Bytes::from(vec![2u8; 60]), 256, None)
            .unwrap();
        assert_eq!(store.contains(&k1), None);
        assert_eq!(store.contains(&k2), Some(KvTier::L1Dram));
    }

    #[test]
    fn per_tenant_quota_is_enforced_and_reclaimed_on_clear() {
        let store = TieredKvStore::new(KvStoreConfig {
            l1_max_bytes: 1024,
            per_tenant_max_bytes: Some(100),
            ..Default::default()
        })
        .unwrap();

        let k1 = KvChunkKey::new("qwen", "qwen-0", "h1");
        let k2 = KvChunkKey::new("qwen", "qwen-0", "h2");
        store
            .put(k1, Bytes::from(vec![1u8; 70]), 256, Some("t1".into()))
            .unwrap();
        let err = store.put(
            k2.clone(),
            Bytes::from(vec![2u8; 50]),
            256,
            Some("t1".into()),
        );
        assert!(matches!(err, Err(KvStoreError::TenantQuotaExceeded { .. })));

        // Another tenant is unaffected.
        store
            .put(
                KvChunkKey::new("qwen", "qwen-0", "h3"),
                Bytes::from(vec![3u8; 50]),
                256,
                Some("t2".into()),
            )
            .unwrap();

        // Clearing instance reclaims tenant bytes.
        assert_eq!(store.clear_instance("qwen-0", None), 512);
        store
            .put(k2, Bytes::from(vec![2u8; 50]), 256, Some("t1".into()))
            .unwrap();
    }

    #[test]
    fn content_addressed_refcount_keeps_exact_bytes_across_replica_clears() {
        let store = TieredKvStore::new(KvStoreConfig {
            l1_max_bytes: 1024,
            ..Default::default()
        })
        .unwrap();

        let r0 = KvChunkKey::new("xengine-qwen", "xengine-qwen-0", "shared_h1");
        let r1 = KvChunkKey::new("xengine-qwen", "xengine-qwen-1", "shared_h1");

        store
            .put(r0.clone(), Bytes::from(vec![0xAAu8; 256]), 256, None)
            .unwrap();
        store
            .put(r1.clone(), Bytes::from(vec![0xAAu8; 256]), 256, None)
            .unwrap();

        assert_eq!(store.stats().l1_chunks, 1);
        assert_eq!(store.stats().l1_bytes, 256);
        assert_eq!(store.stats().dedup_hit_total, 1);

        // Clearing replica 0 detaches its reference, but replica 1 still holds the blob:
        // byte accounting remains exact (256 bytes) and replica 1 can still read it!
        assert_eq!(store.clear_instance("xengine-qwen-0", None), 256);
        assert_eq!(store.contains(&r0), None);
        assert_eq!(store.contains(&r1), Some(KvTier::L1Dram));
        assert_eq!(store.stats().l1_chunks, 1);
        assert_eq!(store.stats().l1_bytes, 256);
        let (data, _) = store.get(&r1).unwrap();
        assert_eq!(data.len(), 256);

        // Clearing replica 1 removes the last holder and frees physical bytes cleanly to 0.
        assert_eq!(store.clear_instance("xengine-qwen-1", None), 256);
        assert_eq!(store.contains(&r1), None);
        assert_eq!(store.stats().l1_chunks, 0);
        assert_eq!(store.stats().l1_bytes, 0);
    }

    #[test]
    fn l2_disk_chunks_and_pins_survive_store_restart() {
        let l2_dir = tmp_dir("l2-recover");
        let cfg = KvStoreConfig {
            l1_max_bytes: 0, // force directly to L2 disk
            l2_disk_dir: Some(l2_dir.clone()),
            l2_max_bytes: 1024,
            ..Default::default()
        };

        let k0 = KvChunkKey::new("xengine-qwen", "xengine-qwen-0", "h_persist");
        let k1 = KvChunkKey::new("xengine-qwen", "xengine-qwen-1", "h_persist");
        {
            let store1 = TieredKvStore::new(cfg.clone()).unwrap();
            store1
                .put(
                    k0.clone(),
                    Bytes::from(vec![0x5Au8; 300]),
                    256,
                    Some("t1".into()),
                )
                .unwrap();
            // Dedup attach second replica on L2 too.
            store1
                .put(
                    k1.clone(),
                    Bytes::from(vec![0x5Au8; 300]),
                    256,
                    Some("t1".into()),
                )
                .unwrap();
            assert_eq!(
                store1.pin_chunks("xengine-qwen-0", &["h_persist".into()], None, Some(120)),
                256
            );
            assert_eq!(store1.stats().l2_chunks, 1);
            assert_eq!(store1.stats().l2_bytes, 300);
        }

        // Simulate `nebula serve kv` restart against the same L2 directory.
        let store2 = TieredKvStore::new(cfg).unwrap();
        let st = store2.stats();
        assert_eq!(st.l2_recovered_chunks, 1);
        assert_eq!(st.l2_chunks, 1);
        assert_eq!(st.l2_bytes, 300);
        assert_eq!(st.pinned_chunks, 1);
        assert_eq!(store2.contains(&k0), Some(KvTier::L2Disk));
        assert_eq!(store2.contains(&k1), Some(KvTier::L2Disk));

        let (bytes, meta) = store2.get_shared("xengine-qwen", "h_persist").unwrap();
        assert_eq!(bytes.len(), 300);
        assert_eq!(bytes[0], 0x5A);
        assert_eq!(meta.tier, KvTier::L2Disk);

        let _ = std::fs::remove_dir_all(&l2_dir);
    }
}
