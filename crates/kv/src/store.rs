//! Tiered Rust KV tensor storage engine (L1 Host DRAM + L2 Local NVMe/Disk).
//!
//! Replaces external LMCache data-plane storage with a native, engine-agnostic
//! store enforcing:
//! - Hard L1/L2 capacity limits with LRU eviction
//! - Automatic L1 -> L2 demotion under memory pressure and L2 -> L1 promotion on hit
//! - Pin lease protection with bounded TTL (pinned chunks are never evicted until expiry)
//! - Optional per-tenant byte quota isolation
//! - Atomic success/failure/eviction/hit counters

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
    /// Optional L2 disk directory for NVMe/SSD spill-over.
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

/// Unique key addressing one KV tensor chunk.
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

    /// Safe deterministic filename for L2 disk persistence.
    fn disk_filename(&self) -> String {
        let mut h = Sha256::new();
        h.update(self.model_uid.as_bytes());
        h.update(b"\0");
        h.update(self.instance_id.as_bytes());
        h.update(b"\0");
        h.update(self.chunk_hash.as_bytes());
        let digest = h.finalize();
        let mut hex = String::with_capacity(67);
        for b in digest {
            use std::fmt::Write;
            let _ = write!(&mut hex, "{b:02x}");
        }
        hex.push_str(".kv");
        hex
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

#[derive(Debug, Clone)]
struct L1Entry {
    data: Bytes,
    meta: KvChunkMeta,
}

#[derive(Debug, Clone)]
struct L2Entry {
    path: PathBuf,
    meta: KvChunkMeta,
}

#[derive(Default)]
struct StoreMetrics {
    l1_bytes: AtomicU64,
    l2_bytes: AtomicU64,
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

fn is_pinned(meta: &KvChunkMeta, now: u64) -> bool {
    meta.pin_expires_at_ms.is_some_and(|exp| exp > now)
}

/// Thread-safe L1 DRAM + L2 Disk tiered KV tensor store.
pub struct TieredKvStore {
    config: KvStoreConfig,
    l1: DashMap<KvChunkKey, L1Entry>,
    l2: DashMap<KvChunkKey, L2Entry>,
    tenant_bytes: DashMap<String, u64>,
    metrics: StoreMetrics,
}

impl TieredKvStore {
    pub fn new(config: KvStoreConfig) -> Result<Self, KvStoreError> {
        if let Some(ref dir) = config.l2_disk_dir {
            if config.l2_max_bytes > 0 {
                std::fs::create_dir_all(dir)?;
            }
        }
        Ok(Self {
            config,
            l1: DashMap::new(),
            l2: DashMap::new(),
            tenant_bytes: DashMap::new(),
            metrics: StoreMetrics::default(),
        })
    }

    pub fn config(&self) -> &KvStoreConfig {
        &self.config
    }

    fn l2_enabled(&self) -> bool {
        self.config.l2_disk_dir.is_some() && self.config.l2_max_bytes > 0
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
    /// Deduplicates identical `(model_uid, chunk_hash)` payloads across replicas
    /// (e.g. replicated `zstep` instances sharing the same system/prompt prefix):
    /// if another replica of the same `model_uid` already stored `chunk_hash` in
    /// L1 with identical length, the new entry shares the existing zero-copy
    /// `Bytes` buffer without double-counting L1 memory.
    pub fn put(
        &self,
        key: KvChunkKey,
        data: Bytes,
        token_count: u64,
        tenant_id: Option<String>,
    ) -> Result<KvChunkMeta, KvStoreError> {
        let size = data.len() as u64;
        let now = now_ms();

        // Replace existing entry first so capacity/quota accounting is accurate.
        let existing_bytes = self.remove_internal(&key);

        // Cross-replica prefix deduplication: reuse existing Bytes buffer for the
        // same `(model_uid, chunk_hash)` when another replica already cached it.
        let dedup_source = self
            .l1
            .iter()
            .find(|e| {
                e.key().model_uid == key.model_uid
                    && e.key().chunk_hash == key.chunk_hash
                    && e.key().instance_id != key.instance_id
                    && e.data.len() == data.len()
            })
            .map(|e| e.data.clone());
        let (data, is_dedup) = match dedup_source {
            Some(shared_bytes) => {
                self.metrics.dedup_hit.fetch_add(1, Ordering::Relaxed);
                (shared_bytes, true)
            }
            None => (data, false),
        };
        let accounted_size = if is_dedup { 0 } else { size };

        if let (Some(limit), Some(ref t)) = (self.config.per_tenant_max_bytes, &tenant_id) {
            let used = self.tenant_bytes.get(t).map(|v| *v).unwrap_or(0);
            if used.saturating_add(accounted_size) > limit {
                self.metrics.put_failed.fetch_add(1, Ordering::Relaxed);
                return Err(KvStoreError::TenantQuotaExceeded {
                    tenant_id: t.clone(),
                    used,
                    incoming: accounted_size,
                    limit,
                });
            }
        }
        let _ = existing_bytes;

        if self.config.l1_max_bytes > 0 {
            if accounted_size > self.config.l1_max_bytes {
                // If too large for L1 but fits L2, place directly in L2.
                if self.l2_enabled() && size <= self.config.l2_max_bytes {
                    return self.put_l2(key, data, token_count, tenant_id, now, None);
                }
                self.metrics.put_failed.fetch_add(1, Ordering::Relaxed);
                return Err(KvStoreError::ChunkTooLarge {
                    size,
                    capacity: self.config.l1_max_bytes.max(self.config.l2_max_bytes),
                });
            }

            if accounted_size > 0 {
                if let Err(e) = self.ensure_l1_space(accounted_size, now) {
                    self.metrics.put_failed.fetch_add(1, Ordering::Relaxed);
                    return Err(e);
                }
            }

            let meta = KvChunkMeta {
                model_uid: key.model_uid.clone(),
                instance_id: key.instance_id.clone(),
                tenant_id: tenant_id.clone(),
                chunk_hash: key.chunk_hash.clone(),
                token_count,
                byte_len: accounted_size,
                tier: KvTier::L1Dram,
                created_at_ms: now,
                last_accessed_ms: now,
                pin_expires_at_ms: None,
            };
            self.l1.insert(
                key,
                L1Entry {
                    data,
                    meta: meta.clone(),
                },
            );
            if accounted_size > 0 {
                self.metrics
                    .l1_bytes
                    .fetch_add(accounted_size, Ordering::Relaxed);
                self.add_tenant_bytes(&tenant_id, accounted_size);
            }
            self.metrics.put_ok.fetch_add(1, Ordering::Relaxed);
            Ok(meta)
        } else if self.l2_enabled() {
            if size > self.config.l2_max_bytes {
                self.metrics.put_failed.fetch_add(1, Ordering::Relaxed);
                return Err(KvStoreError::ChunkTooLarge {
                    size,
                    capacity: self.config.l2_max_bytes,
                });
            }
            self.put_l2(key, data, token_count, tenant_id, now, None)
        } else {
            self.metrics.put_failed.fetch_add(1, Ordering::Relaxed);
            Err(KvStoreError::ChunkTooLarge { size, capacity: 0 })
        }
    }

    fn put_l2(
        &self,
        key: KvChunkKey,
        data: Bytes,
        token_count: u64,
        tenant_id: Option<String>,
        now: u64,
        pin_expires_at_ms: Option<u64>,
    ) -> Result<KvChunkMeta, KvStoreError> {
        let size = data.len() as u64;
        self.ensure_l2_space(size, now)?;
        let dir =
            self.config.l2_disk_dir.as_ref().ok_or_else(|| {
                KvStoreError::Io(std::io::Error::other("l2_disk_dir not configured"))
            })?;
        let path = dir.join(key.disk_filename());
        write_atomic(&path, &data)?;

        let meta = KvChunkMeta {
            model_uid: key.model_uid.clone(),
            instance_id: key.instance_id.clone(),
            tenant_id: tenant_id.clone(),
            chunk_hash: key.chunk_hash.clone(),
            token_count,
            byte_len: size,
            tier: KvTier::L2Disk,
            created_at_ms: now,
            last_accessed_ms: now,
            pin_expires_at_ms,
        };
        self.l2.insert(
            key,
            L2Entry {
                path,
                meta: meta.clone(),
            },
        );
        self.metrics.l2_bytes.fetch_add(size, Ordering::Relaxed);
        self.add_tenant_bytes(&tenant_id, size);
        self.metrics.put_ok.fetch_add(1, Ordering::Relaxed);
        Ok(meta)
    }

    /// Retrieve a KV chunk, checking L1 first and promoting from L2 on L2 hit.
    pub fn get(&self, key: &KvChunkKey) -> Option<(Bytes, KvChunkMeta)> {
        let now = now_ms();
        if let Some(mut entry) = self.l1.get_mut(key) {
            entry.meta.last_accessed_ms = now;
            self.metrics.get_l1_hit.fetch_add(1, Ordering::Relaxed);
            return Some((entry.data.clone(), entry.meta.clone()));
        }

        if let Some(entry) = self.l2.get(key) {
            let path = entry.path.clone();
            let mut meta = entry.meta.clone();
            drop(entry);

            if let Ok(raw) = std::fs::read(&path) {
                let data = Bytes::from(raw);
                meta.last_accessed_ms = now;
                self.metrics.get_l2_hit.fetch_add(1, Ordering::Relaxed);

                // Best-effort promote L2 -> L1 when L1 is enabled and chunk fits.
                if self.config.l1_max_bytes >= meta.byte_len
                    && self.ensure_l1_space(meta.byte_len, now).is_ok()
                {
                    if let Some((_, removed)) = self.l2.remove(key) {
                        let _ = std::fs::remove_file(&removed.path);
                        self.metrics
                            .l2_bytes
                            .fetch_sub(removed.meta.byte_len, Ordering::Relaxed);
                        meta.tier = KvTier::L1Dram;
                        self.l1.insert(
                            key.clone(),
                            L1Entry {
                                data: data.clone(),
                                meta: meta.clone(),
                            },
                        );
                        self.metrics
                            .l1_bytes
                            .fetch_add(meta.byte_len, Ordering::Relaxed);
                    }
                } else if let Some(mut e) = self.l2.get_mut(key) {
                    e.meta.last_accessed_ms = now;
                }
                return Some((data, meta));
            }
        }

        self.metrics.get_miss.fetch_add(1, Ordering::Relaxed);
        None
    }

    /// Fetch a shared KV chunk for `(model_uid, chunk_hash)` written by *any* replica
    /// of the same model (enables cross-replica prefix sharing for replicated engines
    /// such as `zstep`, `vllm`, and `sglang`).
    pub fn get_shared(&self, model_uid: &str, chunk_hash: &str) -> Option<(Bytes, KvChunkMeta)> {
        let key = self
            .l1
            .iter()
            .find(|e| e.key().model_uid == model_uid && e.key().chunk_hash == chunk_hash)
            .map(|e| e.key().clone())
            .or_else(|| {
                self.l2
                    .iter()
                    .find(|e| e.key().model_uid == model_uid && e.key().chunk_hash == chunk_hash)
                    .map(|e| e.key().clone())
            })?;
        let res = self.get(&key);
        if res.is_some() {
            self.metrics.shared_get_hit.fetch_add(1, Ordering::Relaxed);
        }
        res
    }

    /// Check whether a chunk exists and which tier holds it.
    pub fn contains(&self, key: &KvChunkKey) -> Option<KvTier> {
        if self.l1.contains_key(key) {
            return Some(KvTier::L1Dram);
        }
        if self.l2.contains_key(key) {
            return Some(KvTier::L2Disk);
        }
        None
    }

    /// Delete a specific chunk, returning its token count if it existed.
    pub fn delete(&self, key: &KvChunkKey) -> Option<u64> {
        self.remove_internal(key)
    }

    fn remove_internal(&self, key: &KvChunkKey) -> Option<u64> {
        if let Some((_, entry)) = self.l1.remove(key) {
            self.metrics
                .l1_bytes
                .fetch_sub(entry.meta.byte_len, Ordering::Relaxed);
            self.sub_tenant_bytes(&entry.meta.tenant_id, entry.meta.byte_len);
            return Some(entry.meta.token_count);
        }
        if let Some((_, entry)) = self.l2.remove(key) {
            let _ = std::fs::remove_file(&entry.path);
            self.metrics
                .l2_bytes
                .fetch_sub(entry.meta.byte_len, Ordering::Relaxed);
            self.sub_tenant_bytes(&entry.meta.tenant_id, entry.meta.byte_len);
            return Some(entry.meta.token_count);
        }
        None
    }

    /// Pin matching chunks for an instance until `now + ttl_sec`.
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
                    if entry.key().instance_id == instance_id && entry.key().chunk_hash == *hash {
                        entry.meta.pin_expires_at_ms = Some(expires_at);
                        pinned_tokens += entry.meta.token_count;
                        matched = true;
                    }
                }
            }
            if !matched && (tier_filter.is_none() || tier_filter == Some(KvTier::L2Disk)) {
                for mut entry in self.l2.iter_mut() {
                    if entry.key().instance_id == instance_id && entry.key().chunk_hash == *hash {
                        entry.meta.pin_expires_at_ms = Some(expires_at);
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

    /// Explicitly unpin matching chunks for an instance. Returns number of chunks unpinned.
    pub fn unpin_chunks(&self, instance_id: &str, chunk_hashes: &[String]) -> u64 {
        let mut unpinned = 0u64;
        for hash in chunk_hashes {
            for mut entry in self.l1.iter_mut() {
                if entry.key().instance_id == instance_id
                    && entry.key().chunk_hash == *hash
                    && entry.meta.pin_expires_at_ms.take().is_some()
                {
                    unpinned += 1;
                }
            }
            for mut entry in self.l2.iter_mut() {
                if entry.key().instance_id == instance_id
                    && entry.key().chunk_hash == *hash
                    && entry.meta.pin_expires_at_ms.take().is_some()
                {
                    unpinned += 1;
                }
            }
        }
        self.metrics.unpin_ok.fetch_add(1, Ordering::Relaxed);
        unpinned
    }

    /// Clear all chunks belonging to `instance_id` (optionally filtered by tier).
    /// Returns total cleared tokens.
    pub fn clear_instance(&self, instance_id: &str, tier_filter: Option<KvTier>) -> u64 {
        let mut cleared_tokens = 0u64;

        if tier_filter.is_none() || tier_filter == Some(KvTier::L1Dram) {
            let keys: Vec<KvChunkKey> = self
                .l1
                .iter()
                .filter(|e| e.key().instance_id == instance_id)
                .map(|e| e.key().clone())
                .collect();
            for k in keys {
                if let Some((_, entry)) = self.l1.remove(&k) {
                    self.metrics
                        .l1_bytes
                        .fetch_sub(entry.meta.byte_len, Ordering::Relaxed);
                    self.sub_tenant_bytes(&entry.meta.tenant_id, entry.meta.byte_len);
                    cleared_tokens += entry.meta.token_count;
                }
            }
        }

        if tier_filter.is_none() || tier_filter == Some(KvTier::L2Disk) {
            let keys: Vec<KvChunkKey> = self
                .l2
                .iter()
                .filter(|e| e.key().instance_id == instance_id)
                .map(|e| e.key().clone())
                .collect();
            for k in keys {
                if let Some((_, entry)) = self.l2.remove(&k) {
                    let _ = std::fs::remove_file(&entry.path);
                    self.metrics
                        .l2_bytes
                        .fetch_sub(entry.meta.byte_len, Ordering::Relaxed);
                    self.sub_tenant_bytes(&entry.meta.tenant_id, entry.meta.byte_len);
                    cleared_tokens += entry.meta.token_count;
                }
            }
        }

        self.metrics.clear_ok.fetch_add(1, Ordering::Relaxed);
        cleared_tokens
    }

    /// List all distinct `instance_id`s currently holding chunks for `model_uid`.
    pub fn instances_for_model(&self, model_uid: &str) -> Vec<String> {
        let mut set = std::collections::BTreeSet::new();
        for e in self.l1.iter() {
            if e.key().model_uid == model_uid {
                set.insert(e.key().instance_id.clone());
            }
        }
        for e in self.l2.iter() {
            if e.key().model_uid == model_uid {
                set.insert(e.key().instance_id.clone());
            }
        }
        set.into_iter().collect()
    }

    /// Count contiguous prefix chunks starting at index 0 held by `instance_id` for `model_uid`.
    /// Returns `(dominant_tier, matched_tokens)` where `dominant_tier` is `L1Dram` if any chunk
    /// is in L1, otherwise `L2Disk`.
    pub fn lookup_contiguous_prefix(
        &self,
        model_uid: &str,
        instance_id: &str,
        chunk_hashes: &[String],
    ) -> Option<(KvTier, u64)> {
        let mut matched_tokens = 0u64;
        let mut best_tier: Option<KvTier> = None;

        for hash in chunk_hashes {
            let key = KvChunkKey::new(model_uid, instance_id, hash);
            if let Some(e) = self.l1.get(&key) {
                matched_tokens += e.meta.token_count;
                best_tier = Some(KvTier::L1Dram);
            } else if let Some(e) = self.l2.get(&key) {
                matched_tokens += e.meta.token_count;
                if best_tier.is_none() {
                    best_tier = Some(KvTier::L2Disk);
                }
            } else {
                break;
            }
        }

        best_tier.map(|tier| (tier, matched_tokens))
    }

    /// Clear expired pin timestamps (does not evict data; simply makes chunks evictable again).
    pub fn sweep_expired_pins(&self) -> usize {
        let now = now_ms();
        let mut swept = 0usize;
        for mut e in self.l1.iter_mut() {
            if e.meta.pin_expires_at_ms.is_some_and(|exp| exp <= now) {
                e.meta.pin_expires_at_ms = None;
                swept += 1;
            }
        }
        for mut e in self.l2.iter_mut() {
            if e.meta.pin_expires_at_ms.is_some_and(|exp| exp <= now) {
                e.meta.pin_expires_at_ms = None;
                swept += 1;
            }
        }
        swept
    }

    /// Snapshot current store metrics.
    pub fn stats(&self) -> KvStoreStats {
        let now = now_ms();
        let pinned_l1 = self.l1.iter().filter(|e| is_pinned(&e.meta, now)).count();
        let pinned_l2 = self.l2.iter().filter(|e| is_pinned(&e.meta, now)).count();
        KvStoreStats {
            l1_bytes: self.metrics.l1_bytes.load(Ordering::Relaxed),
            l1_max_bytes: self.config.l1_max_bytes,
            l1_chunks: self.l1.len(),
            l2_bytes: self.metrics.l2_bytes.load(Ordering::Relaxed),
            l2_max_bytes: self.config.l2_max_bytes,
            l2_chunks: self.l2.len(),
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
            // Find the least-recently-used unpinned L1 chunk.
            let victim = self
                .l1
                .iter()
                .filter(|e| !is_pinned(&e.meta, now))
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
                        let path = dir.join(victim_key.disk_filename());
                        if write_atomic(&path, &removed.data).is_ok() {
                            let mut meta = removed.meta;
                            meta.tier = KvTier::L2Disk;
                            let bytes = meta.byte_len;
                            self.l2.insert(victim_key, L2Entry { path, meta });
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
                .filter(|e| !is_pinned(&e.meta, now))
                .min_by_key(|e| e.meta.last_accessed_ms)
                .map(|e| e.key().clone());

            let Some(victim_key) = victim else {
                return Err(KvStoreError::NoEvictableCapacity);
            };

            if let Some((_, removed)) = self.l2.remove(&victim_key) {
                let _ = std::fs::remove_file(&removed.path);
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
    let tmp = path.with_extension("kv.tmp");
    std::fs::write(&tmp, data)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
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
}
