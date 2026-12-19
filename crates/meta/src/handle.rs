//! Pluggable, clonable `MetaStoreHandle` and URI-based backend factory.
//!
//! Supported endpoint URI schemes:
//! - `memory://` — in-process `LocalMetaStore` (single-node dev / all-in-one / tests)
//! - `local:///path/to/dir` or `file:///path/to/dir` — embedded WAL+Snapshot `LocalMetaStore`
//! - `nebula://host:port` (or comma-separated list) — `RemoteMetaStore` to `nebula-metad` (HTTP)
//! - `nebula+https://host:port` — `RemoteMetaStore` over HTTPS

use std::path::Path;
use std::sync::Arc;

use anyhow::Result;

use crate::engine::{LocalMetaConfig, LocalMetaStore};
use crate::remote::RemoteMetaStore;
use crate::types::{spawn_lease_keepalive_task, MetaStore, WatchStream};

#[derive(Clone)]
pub struct MetaStoreHandle {
    inner: Arc<dyn MetaStore>,
}

impl MetaStoreHandle {
    pub fn from_arc(inner: Arc<dyn MetaStore>) -> Self {
        Self { inner }
    }

    pub fn from_store<S: MetaStore + 'static>(store: S) -> Self {
        Self {
            inner: Arc::new(store),
        }
    }

    pub fn as_arc(&self) -> Arc<dyn MetaStore> {
        self.inner.clone()
    }

    pub fn in_memory() -> Self {
        Self::from_store(LocalMetaStore::in_memory())
    }

    pub fn open_wal(dir: impl AsRef<Path>, config: LocalMetaConfig) -> Result<Self> {
        Ok(Self::from_store(LocalMetaStore::open_wal(dir, config)?))
    }

    /// Connect to any supported MetaStore backend based on the endpoint URI scheme.
    pub async fn connect(endpoints: &[String]) -> Result<Self> {
        let cleaned: Vec<String> = endpoints
            .iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        let first = cleaned
            .first()
            .ok_or_else(|| anyhow::anyhow!("meta store endpoint list is empty"))?;

        if first == "memory://" || first == "memory" {
            return Ok(Self::in_memory());
        }

        if let Some(path) = first
            .strip_prefix("local://")
            .or_else(|| first.strip_prefix("file://"))
        {
            if path.is_empty() {
                anyhow::bail!("local:// meta store URI requires a directory path");
            }
            return Self::open_wal(path, LocalMetaConfig::default());
        }

        if first.starts_with("nebula://") || first.starts_with("nebula+https://") {
            let http_urls: Vec<String> = cleaned
                .iter()
                .map(|ep| {
                    if let Some(rest) = ep.strip_prefix("nebula+https://") {
                        format!("https://{rest}")
                    } else if let Some(rest) = ep.strip_prefix("nebula://") {
                        format!("http://{rest}")
                    } else {
                        ep.clone()
                    }
                })
                .collect();
            return Ok(Self::from_store(RemoteMetaStore::connect(&http_urls)?));
        }

        anyhow::bail!("unsupported MetaStore endpoint scheme: {first}")
    }

    /// Spawn a background lease keepalive loop for `lease_id`.
    pub fn spawn_lease_keepalive(&self, lease_id: i64, ttl_secs: i64) {
        spawn_lease_keepalive_task(self.inner.clone(), lease_id, ttl_secs);
    }
}

#[async_trait::async_trait]
impl MetaStore for MetaStoreHandle {
    async fn put(&self, key: &str, value: Vec<u8>, ttl_ms: Option<u64>) -> Result<u64> {
        self.inner.put(key, value, ttl_ms).await
    }

    async fn get(&self, key: &str) -> Result<Option<(Vec<u8>, u64)>> {
        self.inner.get(key).await
    }

    async fn delete(&self, key: &str) -> Result<u64> {
        self.inner.delete(key).await
    }

    async fn list_prefix(&self, prefix: &str) -> Result<Vec<(String, Vec<u8>, u64)>> {
        self.inner.list_prefix(prefix).await
    }

    async fn list_prefix_snapshot(
        &self,
        prefix: &str,
    ) -> Result<(Vec<(String, Vec<u8>, u64)>, u64)> {
        self.inner.list_prefix_snapshot(prefix).await
    }

    async fn compare_and_swap(
        &self,
        key: &str,
        expected_revision: u64,
        value: Vec<u8>,
    ) -> Result<(bool, u64)> {
        self.inner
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
        self.inner
            .compare_and_swap_guarded(key, expected_revision, value, guards)
            .await
    }

    async fn watch_prefix(
        &self,
        prefix: &str,
        start_revision_exclusive: Option<u64>,
    ) -> Result<WatchStream> {
        self.inner
            .watch_prefix(prefix, start_revision_exclusive)
            .await
    }

    async fn grant_lease(&self, ttl_secs: i64) -> Result<i64> {
        self.inner.grant_lease(ttl_secs).await
    }

    async fn put_with_lease(&self, key: &str, value: Vec<u8>, lease_id: i64) -> Result<u64> {
        self.inner.put_with_lease(key, value, lease_id).await
    }

    async fn keep_alive_lease(&self, lease_id: i64) -> Result<()> {
        self.inner.keep_alive_lease(lease_id).await
    }

    async fn revoke_lease(&self, lease_id: i64) -> Result<u64> {
        self.inner.revoke_lease(lease_id).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn rejects_unsupported_endpoint_scheme() {
        let error = MetaStoreHandle::connect(&["http://127.0.0.1:9999".to_string()])
            .await
            .err()
            .expect("unsupported scheme must fail closed");
        assert!(error
            .to_string()
            .contains("unsupported MetaStore endpoint scheme"));
    }

    #[tokio::test]
    async fn accepts_memory_endpoint() {
        let store = MetaStoreHandle::connect(&["memory://".to_string()])
            .await
            .unwrap();
        store.put("/k", b"v".to_vec(), None).await.unwrap();
        assert!(store.get("/k").await.unwrap().is_some());
    }
}
