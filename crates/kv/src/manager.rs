//! Unified Nebula KV Cache Manager: bridges the tiered KV tensor store
//! ([`TieredKvStore`]) with the engine-agnostic prefix index ([`PrefixIndex`])
//! and provides `/lookup`, `/pin`, `/unpin`, `/clear`, and chunk CRUD.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use bytes::Bytes;
use serde::{Deserialize, Serialize};

use crate::kv_events::PrefixIndex;
use crate::kv_hash;
use crate::store::{
    KvChunkKey, KvChunkMeta, KvStoreConfig, KvStoreError, KvStoreStats, KvTier, TieredKvStore,
};

/// Encode a 32-byte block hash into the canonical 16-char hex external chunk key
/// (matching [`kv_hash::external`]'s 8-byte keyspace).
pub fn chunk_hash_hex(full_hash: &[u8; 32]) -> String {
    let ext = kv_hash::external(full_hash);
    let mut out = String::with_capacity(16);
    for b in ext {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Compute canonical chunk hashes for a token sequence at `chunk_tokens` granularity.
pub fn token_chunk_hashes(tokens: &[u32], chunk_tokens: usize) -> Vec<String> {
    if chunk_tokens == 0 || tokens.len() < chunk_tokens {
        return Vec::new();
    }
    kv_hash::compute_block_hashes(tokens, chunk_tokens)
        .iter()
        .map(chunk_hash_hex)
        .collect()
}

/// Lookup response compatible with both Nebula KV API and router warm-signal parsing.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LookupResponse {
    pub event_id: String,
    pub model_uid: String,
    pub matched_tokens: u64,
    /// `instance_id -> [tier_name, matched_tokens]`.
    pub layout_info: BTreeMap<String, (String, u64)>,
}

/// Pin/Unpin/Clear response payload.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LifecycleResponse {
    pub event_id: String,
    pub num_tokens: u64,
}

/// Unified Rust KV Cache Manager (data plane + control plane).
pub struct NebulaKvManager {
    store: TieredKvStore,
    prefix_index: Arc<PrefixIndex>,
    event_seq: AtomicU64,
    lookup_total: AtomicU64,
    lookup_warm_total: AtomicU64,
}

impl NebulaKvManager {
    pub fn new(config: KvStoreConfig) -> Result<Self, KvStoreError> {
        let store = TieredKvStore::new(config)?;
        Ok(Self {
            store,
            prefix_index: PrefixIndex::new(),
            event_seq: AtomicU64::new(1),
            lookup_total: AtomicU64::new(0),
            lookup_warm_total: AtomicU64::new(0),
        })
    }

    pub fn store(&self) -> &TieredKvStore {
        &self.store
    }

    pub fn prefix_index(&self) -> Arc<PrefixIndex> {
        Arc::clone(&self.prefix_index)
    }

    fn next_event_id(&self, kind: &str) -> String {
        let n = self.event_seq.fetch_add(1, Ordering::Relaxed);
        format!("{kind}-{n}")
    }

    /// Store raw KV tensor bytes for `(model_uid, instance_id, chunk_hash)`.
    pub fn put_chunk(
        &self,
        model_uid: &str,
        instance_id: &str,
        chunk_hash: &str,
        data: Bytes,
        token_count: Option<u64>,
        tenant_id: Option<String>,
    ) -> Result<KvChunkMeta, KvStoreError> {
        let tokens = token_count.unwrap_or(self.store.config().chunk_tokens as u64);
        let key = KvChunkKey::new(model_uid, instance_id, chunk_hash);
        self.store.put(key, data, tokens, tenant_id)
    }

    /// Retrieve raw KV tensor bytes for `(model_uid, instance_id, chunk_hash)`.
    ///
    /// Falls back to a shared prefix chunk held by any sibling replica of the
    /// same `model_uid` so replicated engines (e.g. `xengine` multi-replica) can
    /// reuse warm prefixes without recomputing prefill.
    pub fn get_chunk(
        &self,
        model_uid: &str,
        instance_id: &str,
        chunk_hash: &str,
    ) -> Option<(Bytes, KvChunkMeta)> {
        let key = KvChunkKey::new(model_uid, instance_id, chunk_hash);
        self.store
            .get(&key)
            .or_else(|| self.store.get_shared(model_uid, chunk_hash))
    }

    /// Fast O(1) check whether any replica holds `chunk_hash` for `model_uid` in L1 or L2.
    pub fn has_shared_chunk(&self, model_uid: &str, chunk_hash: &str) -> bool {
        self.store.has_shared(model_uid, chunk_hash)
    }

    /// Retrieve raw KV tensor bytes for `(model_uid, chunk_hash)` from any
    /// replica of `model_uid` (model-scoped shared prefix retrieval).
    pub fn get_shared_chunk(
        &self,
        model_uid: &str,
        chunk_hash: &str,
    ) -> Option<(Bytes, KvChunkMeta)> {
        self.store.get_shared(model_uid, chunk_hash)
    }

    /// Check if a chunk exists and which tier holds it.
    pub fn has_chunk(
        &self,
        model_uid: &str,
        instance_id: &str,
        chunk_hash: &str,
    ) -> Option<KvTier> {
        let key = KvChunkKey::new(model_uid, instance_id, chunk_hash);
        self.store.contains(&key)
    }

    /// Delete a specific chunk.
    pub fn delete_chunk(
        &self,
        model_uid: &str,
        instance_id: &str,
        chunk_hash: &str,
    ) -> Option<u64> {
        let key = KvChunkKey::new(model_uid, instance_id, chunk_hash);
        self.store.delete(&key)
    }

    /// Look up how many prefix tokens of `tokens` are cached for `model_uid` across all
    /// instances in the tiered store (and live ZMQ `PrefixIndex` if populated).
    pub fn lookup(&self, model_uid: &str, tokens: &[u32]) -> LookupResponse {
        self.lookup_total.fetch_add(1, Ordering::Relaxed);
        let chunk_tokens = self.store.config().chunk_tokens;
        let hashes = token_chunk_hashes(tokens, chunk_tokens);

        let mut layout_info = BTreeMap::new();
        let mut max_matched = 0u64;

        if !hashes.is_empty() {
            for instance_id in self.store.instances_for_model(model_uid) {
                if let Some((tier, matched)) =
                    self.store
                        .lookup_contiguous_prefix(model_uid, &instance_id, &hashes)
                {
                    if matched > 0 {
                        max_matched = max_matched.max(matched);
                        layout_info.insert(instance_id, (tier.as_str().to_string(), matched));
                    }
                }
            }
        }

        // Also check engine-reported ZMQ prefix index (L0 GPU HBM) when populated.
        if !tokens.is_empty() {
            let block_size = self
                .prefix_index
                .observed_block_size(model_uid)
                .unwrap_or(kv_hash::DEFAULT_BLOCK_SIZE);
            let block_hashes = kv_hash::compute_block_hashes(tokens, block_size);
            if !block_hashes.is_empty() {
                let votes = self
                    .prefix_index
                    .lookup_matches_in(model_uid, &block_hashes, None);
                for (replica_id, blocks) in votes {
                    let matched = (blocks as u64) * (block_size as u64);
                    if matched > 0 {
                        let inst = format!("{model_uid}-{replica_id}");
                        let replace = layout_info
                            .get(&inst)
                            .is_none_or(|(_, existing)| matched > *existing);
                        if replace {
                            layout_info.insert(inst, ("L0Gpu".to_string(), matched));
                        }
                        max_matched = max_matched.max(matched);
                    }
                }
            }
        }

        if max_matched > 0 {
            self.lookup_warm_total.fetch_add(1, Ordering::Relaxed);
        }

        LookupResponse {
            event_id: self.next_event_id("Lookup"),
            model_uid: model_uid.to_string(),
            matched_tokens: max_matched,
            layout_info,
        }
    }

    /// Pin prefix chunks for `instance_id` with an optional tier filter and TTL.
    pub fn pin(
        &self,
        instance_id: &str,
        tier: Option<KvTier>,
        tokens: &[u32],
        ttl_sec: Option<u64>,
    ) -> LifecycleResponse {
        let hashes = token_chunk_hashes(tokens, self.store.config().chunk_tokens);
        let pinned = self.store.pin_chunks(instance_id, &hashes, tier, ttl_sec);
        LifecycleResponse {
            event_id: self.next_event_id("Pin"),
            num_tokens: pinned,
        }
    }

    /// Explicitly unpin prefix chunks for `instance_id`.
    pub fn unpin(&self, instance_id: &str, tokens: &[u32]) -> LifecycleResponse {
        let hashes = token_chunk_hashes(tokens, self.store.config().chunk_tokens);
        let unpinned_chunks = self.store.unpin_chunks(instance_id, &hashes);
        LifecycleResponse {
            event_id: self.next_event_id("Unpin"),
            num_tokens: unpinned_chunks.saturating_mul(self.store.config().chunk_tokens as u64),
        }
    }

    /// Clear all cached chunks for `instance_id` (optionally restricted to one tier).
    pub fn clear(&self, instance_id: &str, tier: Option<KvTier>) -> LifecycleResponse {
        let cleared = self.store.clear_instance(instance_id, tier);
        LifecycleResponse {
            event_id: self.next_event_id("Clear"),
            num_tokens: cleared,
        }
    }

    /// Snapshot combined store + lookup metrics.
    pub fn stats(&self) -> KvStoreStats {
        self.store.stats()
    }

    /// Prometheus text exposition for `/metrics`.
    pub fn prometheus_metrics(&self) -> String {
        let s = self.store.stats();
        let lookups = self.lookup_total.load(Ordering::Relaxed);
        let warm = self.lookup_warm_total.load(Ordering::Relaxed);
        format!(
            "# HELP nebula_kv_l1_bytes Current bytes stored in L1 DRAM.\n\
             # TYPE nebula_kv_l1_bytes gauge\n\
             nebula_kv_l1_bytes {}\n\
             # HELP nebula_kv_l2_bytes Current bytes stored in L2 disk.\n\
             # TYPE nebula_kv_l2_bytes gauge\n\
             nebula_kv_l2_bytes {}\n\
             # HELP nebula_kv_chunks Current KV chunks stored by tier.\n\
             # TYPE nebula_kv_chunks gauge\n\
             nebula_kv_chunks{{tier=\"l1\"}} {}\n\
             nebula_kv_chunks{{tier=\"l2\"}} {}\n\
             # HELP nebula_kv_pinned_chunks Current actively pinned KV chunks.\n\
             # TYPE nebula_kv_pinned_chunks gauge\n\
             nebula_kv_pinned_chunks {}\n\
             # HELP nebula_kv_put_total Total chunk puts by result.\n\
             # TYPE nebula_kv_put_total counter\n\
             nebula_kv_put_total{{result=\"ok\"}} {}\n\
             nebula_kv_put_total{{result=\"failed\"}} {}\n\
             # HELP nebula_kv_get_total Total chunk gets by outcome.\n\
             # TYPE nebula_kv_get_total counter\n\
             nebula_kv_get_total{{result=\"l1_hit\"}} {}\n\
             nebula_kv_get_total{{result=\"l2_hit\"}} {}\n\
             nebula_kv_get_total{{result=\"miss\"}} {}\n\
             # HELP nebula_kv_evict_total Total chunk evictions by action.\n\
             # TYPE nebula_kv_evict_total counter\n\
             nebula_kv_evict_total{{action=\"l1_to_l2\"}} {}\n\
             nebula_kv_evict_total{{action=\"drop\"}} {}\n\
             # HELP nebula_kv_lookup_total Total prefix lookups.\n\
             # TYPE nebula_kv_lookup_total counter\n\
             nebula_kv_lookup_total {}\n\
             # HELP nebula_kv_lookup_warm_total Total warm prefix lookups.\n\
             # TYPE nebula_kv_lookup_warm_total counter\n\
             nebula_kv_lookup_warm_total {}\n\
             # HELP nebula_kv_dedup_hit_total Cross-replica prefix chunk deduplication hits.\n\
             # TYPE nebula_kv_dedup_hit_total counter\n\
             nebula_kv_dedup_hit_total {}\n\
             # HELP nebula_kv_shared_get_hit_total Cross-replica shared prefix chunk reads.\n\
             # TYPE nebula_kv_shared_get_hit_total counter\n\
             nebula_kv_shared_get_hit_total {}\n\
             # HELP nebula_kv_l2_recovered_chunks Persisted L2 disk chunks recovered at startup.\n\
             # TYPE nebula_kv_l2_recovered_chunks gauge\n\
             nebula_kv_l2_recovered_chunks {}\n",
            s.l1_bytes,
            s.l2_bytes,
            s.l1_chunks,
            s.l2_chunks,
            s.pinned_chunks,
            s.put_ok_total,
            s.put_failed_total,
            s.get_l1_hit_total,
            s.get_l2_hit_total,
            s.get_miss_total,
            s.evict_l1_to_l2_total,
            s.evict_drop_total,
            lookups,
            warm,
            s.dedup_hit_total,
            s.shared_get_hit_total,
            s.l2_recovered_chunks,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn put_lookup_pin_unpin_clear_lifecycle() {
        let mgr = NebulaKvManager::new(KvStoreConfig {
            l1_max_bytes: 1024 * 1024,
            chunk_tokens: 16,
            ..Default::default()
        })
        .unwrap();

        let tokens: Vec<u32> = (1..=48).collect(); // 3 full chunks of 16 tokens
        let hashes = token_chunk_hashes(&tokens, 16);
        assert_eq!(hashes.len(), 3);

        // Store first 2 chunks for qwen-0.
        for h in &hashes[..2] {
            mgr.put_chunk(
                "qwen",
                "qwen-0",
                h,
                Bytes::from(vec![7u8; 64]),
                Some(16),
                None,
            )
            .unwrap();
        }

        // Lookup finds 32 contiguous tokens in L1Dram.
        let resp = mgr.lookup("qwen", &tokens);
        assert_eq!(resp.matched_tokens, 32);
        assert_eq!(
            resp.layout_info.get("qwen-0"),
            Some(&("L1Dram".to_string(), 32))
        );

        // Pin returns 32 tokens; unpin releases both chunks; clear wipes them.
        assert_eq!(mgr.pin("qwen-0", None, &tokens, Some(120)).num_tokens, 32);
        assert_eq!(mgr.unpin("qwen-0", &tokens).num_tokens, 32);
        assert_eq!(mgr.clear("qwen-0", None).num_tokens, 32);
        assert_eq!(mgr.lookup("qwen", &tokens).matched_tokens, 0);
    }
}
