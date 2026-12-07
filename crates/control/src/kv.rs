//! Control-plane client for the native Rust Nebula KV Cache Manager (`crates/kv`).
//!
//! Replaces the external LMCache controller client with [`KvManagerClient`],
//! wrapping [`kv::NebulaKvClient`] and mapping errors into [`ServiceError`].

use kv::{KvTier, NebulaKvClient};

use crate::error::ServiceError;

pub use common::{max_matched_tokens_for_model, DEFAULT_KV_TIER};

/// Thin control-plane wrapper around [`NebulaKvClient`] for `/v1/kv/{lookup,pin,unpin,clear}`.
#[derive(Clone)]
pub struct KvManagerClient {
    inner: NebulaKvClient,
}

impl KvManagerClient {
    /// Build from `NEBULA_KV_MANAGER_URL`; returns `None` when unset.
    pub fn from_env() -> Option<Self> {
        NebulaKvClient::from_env().map(|inner| Self { inner })
    }

    pub fn new(base: impl Into<String>) -> Result<Self, ServiceError> {
        NebulaKvClient::new(base)
            .map(|inner| Self { inner })
            .map_err(|e| ServiceError::Upstream(e.to_string()))
    }

    pub fn base(&self) -> &str {
        self.inner.base()
    }

    /// Tokens of this prefix the shared KV store already holds for `model_uid` (0 = cold).
    pub async fn lookup(&self, model_uid: &str, tokens: &[u32]) -> Result<u64, ServiceError> {
        let resp = self
            .inner
            .lookup(model_uid, tokens)
            .await
            .map_err(ServiceError::Upstream)?;
        Ok(resp.matched_tokens)
    }

    /// Pin `tokens` in `location` on every instance in `instances`.
    pub async fn pin(
        &self,
        instances: &[String],
        location: &str,
        tokens: &[u32],
        ttl_sec: Option<u64>,
    ) -> Result<(u64, Vec<(String, String)>), ServiceError> {
        if instances.is_empty() {
            return Err(ServiceError::BadRequest(
                "no KV instance registered for this model".into(),
            ));
        }
        let tier = KvTier::parse_loose(location);
        let mut pinned = 0u64;
        let mut failures = Vec::new();
        for instance in instances {
            match self.inner.pin(instance, tier, tokens, ttl_sec).await {
                Ok(v) => pinned += v.num_tokens,
                Err(e) => failures.push((instance.clone(), e)),
            }
        }
        Ok((pinned, failures))
    }

    /// Unpin `tokens` on every instance in `instances`.
    pub async fn unpin(
        &self,
        instances: &[String],
        tokens: &[u32],
    ) -> Result<(u64, Vec<(String, String)>), ServiceError> {
        if instances.is_empty() {
            return Err(ServiceError::BadRequest(
                "no KV instance registered for this model".into(),
            ));
        }
        let mut unpinned = 0u64;
        let mut failures = Vec::new();
        for instance in instances {
            match self.inner.unpin(instance, tokens).await {
                Ok(v) => unpinned += v.num_tokens,
                Err(e) => failures.push((instance.clone(), e)),
            }
        }
        Ok((unpinned, failures))
    }

    /// Clear the cache in `location` on every instance in `instances`.
    pub async fn clear(
        &self,
        instances: &[String],
        location: &str,
    ) -> Result<(u64, Vec<(String, String)>), ServiceError> {
        if instances.is_empty() {
            return Err(ServiceError::BadRequest(
                "no KV instance registered for this model".into(),
            ));
        }
        let tier = KvTier::parse_loose(location);
        let mut cleared = 0u64;
        let mut failures = Vec::new();
        for instance in instances {
            match self.inner.clear(instance, tier).await {
                Ok(v) => cleared += v.num_tokens,
                Err(e) => failures.push((instance.clone(), e)),
            }
        }
        Ok((cleared, failures))
    }
}
