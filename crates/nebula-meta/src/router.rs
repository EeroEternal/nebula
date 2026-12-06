//! Composable prefix-routing MetaStore for hot/cold separation and cluster sharding.
//!
//! At 1,000–10,000+ GPU scale, control-plane traffic naturally splits into:
//! - Cold, strongly consistent coordination keys (`/deployments/`, `/placements/`,
//!   `/models/`, `/nebula/election/`) -> durable consensus backend.
//! - Hot, high-churn telemetry/ephemeral keys (`/stats/`, `/download_progress/`,
//!   `/nodes/`) -> dedicated high-throughput or sharded backend.
//!
//! `PrefixRouterMetaStore` composes arbitrary `MetaStore` backends behind a single
//! `MetaStore` trait using longest-prefix matching, keeping all callers agnostic.

use std::sync::Arc;

use anyhow::Result;

use crate::types::{MetaStore, WatchStream};

#[derive(Clone)]
pub struct PrefixRouterMetaStore {
    default_backend: Arc<dyn MetaStore>,
    /// Sorted by descending prefix length for deterministic longest-prefix match.
    routes: Vec<(String, Arc<dyn MetaStore>)>,
}

impl PrefixRouterMetaStore {
    pub fn new(default_backend: Arc<dyn MetaStore>) -> Self {
        Self {
            default_backend,
            routes: Vec::new(),
        }
    }

    /// Route all keys matching `prefix` to `backend`.
    pub fn with_route(mut self, prefix: impl Into<String>, backend: Arc<dyn MetaStore>) -> Self {
        self.routes.push((prefix.into(), backend));
        self.routes.sort_by(|a, b| b.0.len().cmp(&a.0.len()));
        self
    }

    fn resolve(&self, key_or_prefix: &str) -> &Arc<dyn MetaStore> {
        for (prefix, backend) in &self.routes {
            if key_or_prefix.starts_with(prefix) {
                return backend;
            }
        }
        &self.default_backend
    }
}

#[async_trait::async_trait]
impl MetaStore for PrefixRouterMetaStore {
    async fn put(&self, key: &str, value: Vec<u8>, ttl_ms: Option<u64>) -> Result<u64> {
        self.resolve(key).put(key, value, ttl_ms).await
    }

    async fn get(&self, key: &str) -> Result<Option<(Vec<u8>, u64)>> {
        self.resolve(key).get(key).await
    }

    async fn delete(&self, key: &str) -> Result<u64> {
        self.resolve(key).delete(key).await
    }

    async fn list_prefix(&self, prefix: &str) -> Result<Vec<(String, Vec<u8>, u64)>> {
        self.resolve(prefix).list_prefix(prefix).await
    }

    async fn list_prefix_snapshot(
        &self,
        prefix: &str,
    ) -> Result<(Vec<(String, Vec<u8>, u64)>, u64)> {
        self.resolve(prefix).list_prefix_snapshot(prefix).await
    }

    async fn compare_and_swap(
        &self,
        key: &str,
        expected_revision: u64,
        value: Vec<u8>,
    ) -> Result<(bool, u64)> {
        self.resolve(key)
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
        let target = self.resolve(key);
        for (gk, _) in guards {
            let guard_backend = self.resolve(gk);
            if !Arc::ptr_eq(target, guard_backend) {
                anyhow::bail!(
                    "cross-backend guarded CAS is not supported: target={key}, guard={gk}"
                );
            }
        }
        target
            .compare_and_swap_guarded(key, expected_revision, value, guards)
            .await
    }

    async fn watch_prefix(
        &self,
        prefix: &str,
        start_revision_exclusive: Option<u64>,
    ) -> Result<WatchStream> {
        self.resolve(prefix)
            .watch_prefix(prefix, start_revision_exclusive)
            .await
    }

    async fn grant_lease(&self, ttl_secs: i64) -> Result<i64> {
        self.default_backend.grant_lease(ttl_secs).await
    }

    async fn put_with_lease(&self, key: &str, value: Vec<u8>, lease_id: i64) -> Result<u64> {
        let target = self.resolve(key);
        if Arc::ptr_eq(target, &self.default_backend) {
            target.put_with_lease(key, value, lease_id).await
        } else {
            // Secondary routed shard does not share lease IDs with default backend;
            // fall back to a plain put on that shard unless leases are co-located.
            target.put(key, value, None).await
        }
    }

    async fn keep_alive_lease(&self, lease_id: i64) -> Result<()> {
        self.default_backend.keep_alive_lease(lease_id).await
    }

    async fn revoke_lease(&self, lease_id: i64) -> Result<u64> {
        self.default_backend.revoke_lease(lease_id).await
    }
}
