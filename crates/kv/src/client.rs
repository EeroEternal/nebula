//! HTTP client for the Nebula KV Cache Manager (`crates/kv`).

use std::time::Duration;

use bytes::Bytes;

use crate::manager::{LifecycleResponse, LookupResponse};
use crate::store::{KvStoreStats, KvTier};

const DEFAULT_TIMEOUT_MS: u64 = 5_000;

/// Async client talking to a running `nebula serve kv` server.
#[derive(Clone)]
pub struct NebulaKvClient {
    base: String,
    http: reqwest::Client,
}

impl NebulaKvClient {
    pub fn new(base: impl Into<String>) -> anyhow::Result<Self> {
        let raw = base.into();
        let trimmed = raw.trim().trim_end_matches('/');
        let normalized = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
            trimmed.to_string()
        } else {
            format!("http://{trimmed}")
        };
        let http = common::control_plane_http_client()?;
        Ok(Self {
            base: normalized,
            http,
        })
    }

    /// Build from `NEBULA_KV_MANAGER_URL`; returns `None` if unset/empty.
    pub fn from_env() -> Option<Self> {
        let raw = std::env::var("NEBULA_KV_MANAGER_URL").ok()?;
        if raw.trim().is_empty() {
            return None;
        }
        Self::new(raw).ok()
    }

    pub fn base(&self) -> &str {
        &self.base
    }

    pub async fn health(&self) -> Result<(), String> {
        let resp = self
            .http
            .get(format!("{}/healthz", self.base))
            .timeout(Duration::from_millis(DEFAULT_TIMEOUT_MS))
            .send()
            .await
            .map_err(|e| format!("nebula-kv unreachable: {e}"))?;
        if resp.status().is_success() {
            Ok(())
        } else {
            Err(format!("nebula-kv /healthz -> {}", resp.status()))
        }
    }

    pub async fn stats(&self) -> Result<KvStoreStats, String> {
        let resp = self
            .http
            .get(format!("{}/v1/kv/stats", self.base))
            .timeout(Duration::from_millis(DEFAULT_TIMEOUT_MS))
            .send()
            .await
            .map_err(|e| format!("nebula-kv unreachable: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("nebula-kv /v1/kv/stats -> {}", resp.status()));
        }
        resp.json::<KvStoreStats>()
            .await
            .map_err(|e| format!("nebula-kv /v1/kv/stats decode failed: {e}"))
    }

    pub async fn lookup(&self, model_uid: &str, tokens: &[u32]) -> Result<LookupResponse, String> {
        let resp = self
            .http
            .post(format!("{}/v1/kv/lookup", self.base))
            .json(&serde_json::json!({
                "model_uid": model_uid,
                "tokens": tokens,
            }))
            .timeout(Duration::from_millis(DEFAULT_TIMEOUT_MS))
            .send()
            .await
            .map_err(|e| format!("nebula-kv unreachable: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("nebula-kv /v1/kv/lookup -> {}", resp.status()));
        }
        resp.json::<LookupResponse>()
            .await
            .map_err(|e| format!("nebula-kv /v1/kv/lookup decode failed: {e}"))
    }

    pub async fn pin(
        &self,
        instance_id: &str,
        tier: Option<KvTier>,
        tokens: &[u32],
        ttl_sec: Option<u64>,
    ) -> Result<LifecycleResponse, String> {
        let resp = self
            .http
            .post(format!("{}/v1/kv/pin", self.base))
            .json(&serde_json::json!({
                "instance_id": instance_id,
                "location": tier.map(|t| t.as_str()),
                "tokens": tokens,
                "ttl_sec": ttl_sec,
            }))
            .timeout(Duration::from_millis(DEFAULT_TIMEOUT_MS))
            .send()
            .await
            .map_err(|e| format!("nebula-kv unreachable: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("nebula-kv /v1/kv/pin -> {}", resp.status()));
        }
        resp.json::<LifecycleResponse>()
            .await
            .map_err(|e| format!("nebula-kv /v1/kv/pin decode failed: {e}"))
    }

    pub async fn unpin(
        &self,
        instance_id: &str,
        tokens: &[u32],
    ) -> Result<LifecycleResponse, String> {
        let resp = self
            .http
            .post(format!("{}/v1/kv/unpin", self.base))
            .json(&serde_json::json!({
                "instance_id": instance_id,
                "tokens": tokens,
            }))
            .timeout(Duration::from_millis(DEFAULT_TIMEOUT_MS))
            .send()
            .await
            .map_err(|e| format!("nebula-kv unreachable: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("nebula-kv /v1/kv/unpin -> {}", resp.status()));
        }
        resp.json::<LifecycleResponse>()
            .await
            .map_err(|e| format!("nebula-kv /v1/kv/unpin decode failed: {e}"))
    }

    pub async fn clear(
        &self,
        instance_id: &str,
        tier: Option<KvTier>,
    ) -> Result<LifecycleResponse, String> {
        let resp = self
            .http
            .post(format!("{}/v1/kv/clear", self.base))
            .json(&serde_json::json!({
                "instance_id": instance_id,
                "location": tier.map(|t| t.as_str()),
            }))
            .timeout(Duration::from_millis(DEFAULT_TIMEOUT_MS))
            .send()
            .await
            .map_err(|e| format!("nebula-kv unreachable: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("nebula-kv /v1/kv/clear -> {}", resp.status()));
        }
        resp.json::<LifecycleResponse>()
            .await
            .map_err(|e| format!("nebula-kv /v1/kv/clear decode failed: {e}"))
    }

    pub async fn put_chunk(
        &self,
        model_uid: &str,
        instance_id: &str,
        chunk_hash: &str,
        data: Bytes,
        token_count: Option<u64>,
        tenant_id: Option<&str>,
    ) -> Result<(), String> {
        let mut req = self
            .http
            .put(format!(
                "{}/v1/kv/chunks/{model_uid}/{instance_id}/{chunk_hash}",
                self.base
            ))
            .body(data)
            .timeout(Duration::from_millis(DEFAULT_TIMEOUT_MS));
        if let Some(n) = token_count {
            req = req.header("x-nebula-token-count", n.to_string());
        }
        if let Some(t) = tenant_id {
            req = req.header("x-nebula-tenant-id", t);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| format!("nebula-kv unreachable: {e}"))?;
        if resp.status().is_success() {
            Ok(())
        } else {
            Err(format!("nebula-kv put_chunk -> {}", resp.status()))
        }
    }

    pub async fn get_chunk(
        &self,
        model_uid: &str,
        instance_id: &str,
        chunk_hash: &str,
    ) -> Result<Option<Bytes>, String> {
        let resp = self
            .http
            .get(format!(
                "{}/v1/kv/chunks/{model_uid}/{instance_id}/{chunk_hash}",
                self.base
            ))
            .timeout(Duration::from_millis(DEFAULT_TIMEOUT_MS))
            .send()
            .await
            .map_err(|e| format!("nebula-kv unreachable: {e}"))?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !resp.status().is_success() {
            return Err(format!("nebula-kv get_chunk -> {}", resp.status()));
        }
        resp.bytes()
            .await
            .map(Some)
            .map_err(|e| format!("nebula-kv get_chunk body failed: {e}"))
    }

    /// Fetch a shared prefix chunk for `(model_uid, chunk_hash)` written by any sibling replica.
    pub async fn get_shared_chunk(
        &self,
        model_uid: &str,
        chunk_hash: &str,
    ) -> Result<Option<Bytes>, String> {
        let resp = self
            .http
            .get(format!(
                "{}/v1/kv/shared/{model_uid}/{chunk_hash}",
                self.base
            ))
            .timeout(Duration::from_millis(DEFAULT_TIMEOUT_MS))
            .send()
            .await
            .map_err(|e| format!("nebula-kv unreachable: {e}"))?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !resp.status().is_success() {
            return Err(format!("nebula-kv get_shared_chunk -> {}", resp.status()));
        }
        resp.bytes()
            .await
            .map(Some)
            .map_err(|e| format!("nebula-kv get_shared_chunk body failed: {e}"))
    }
}
