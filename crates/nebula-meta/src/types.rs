use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use futures_core::Stream;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WatchEvent {
    pub key: String,
    pub value: Option<Vec<u8>>,
    pub revision: u64,
}

pub type WatchStream = Pin<Box<dyn Stream<Item = WatchEvent> + Send>>;

#[async_trait]
pub trait MetaStore: Send + Sync {
    async fn put(&self, key: &str, value: Vec<u8>, ttl_ms: Option<u64>) -> Result<u64>;
    async fn get(&self, key: &str) -> Result<Option<(Vec<u8>, u64)>>;
    async fn delete(&self, key: &str) -> Result<u64>;
    async fn list_prefix(&self, prefix: &str) -> Result<Vec<(String, Vec<u8>, u64)>>;

    /// List prefix and return the store's snapshot revision for starting a watch.
    /// Default: max of per-key mod_revisions (may miss header-only advances).
    async fn list_prefix_snapshot(
        &self,
        prefix: &str,
    ) -> Result<(Vec<(String, Vec<u8>, u64)>, u64)> {
        let items = self.list_prefix(prefix).await?;
        let snap_rev = items.iter().map(|(_, _, rev)| *rev).max().unwrap_or(0);
        Ok((items, snap_rev))
    }

    async fn compare_and_swap(
        &self,
        key: &str,
        expected_revision: u64,
        value: Vec<u8>,
    ) -> Result<(bool, u64)>;

    /// Atomically fence a write on both its own revision and related snapshots.
    async fn compare_and_swap_guarded(
        &self,
        key: &str,
        expected_revision: u64,
        value: Vec<u8>,
        guards: &[(String, u64)],
    ) -> Result<(bool, u64)>;

    async fn watch_prefix(
        &self,
        prefix: &str,
        start_revision_exclusive: Option<u64>,
    ) -> Result<WatchStream>;

    /// Grant a shared lease for ephemeral keys (node status, endpoints, quota members, ...).
    async fn grant_lease(&self, _ttl_secs: i64) -> Result<i64> {
        anyhow::bail!("leases are not supported by this MetaStore backend")
    }

    /// Put a key bound to an existing lease.
    async fn put_with_lease(&self, key: &str, value: Vec<u8>, _lease_id: i64) -> Result<u64> {
        self.put(key, value, None).await
    }

    /// Renew an existing lease once.
    async fn keep_alive_lease(&self, _lease_id: i64) -> Result<()> {
        Ok(())
    }

    /// Revoke a lease and remove all keys bound to it.
    async fn revoke_lease(&self, _lease_id: i64) -> Result<u64> {
        Ok(0)
    }
}

/// Spawn a background lease keepalive loop (interval ≈ ttl/3, min 2s).
pub fn spawn_lease_keepalive_task(store: Arc<dyn MetaStore>, lease_id: i64, ttl_secs: i64) {
    let interval = Duration::from_secs(((ttl_secs.max(3)) / 3) as u64).max(Duration::from_secs(2));
    tokio::spawn(async move {
        loop {
            if let Err(e) = store.keep_alive_lease(lease_id).await {
                tracing::warn!(error=%e, lease_id, "meta lease keepalive failed");
            }
            tokio::time::sleep(interval).await;
        }
    });
}
