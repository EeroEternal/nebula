//! Remote HTTP/SSE client implementing `MetaStore` against `nebula-metad`.
//!
//! Supports multiple comma-separated endpoints with automatic round-robin failover
//! on transport errors.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use tokio_stream::wrappers::ReceiverStream;
use tokio_stream::StreamExt;

use crate::protocol::{
    decode_bytes, encode_bytes, CasRequest, CasResponse, DeleteRequest, GetRequest, GetResponse,
    GrantLeaseRequest, GrantLeaseResponse, LeaseIdRequest, ListPrefixRequest, ListPrefixResponse,
    PutRequest, RevisionResponse, WireWatchEvent,
};
use crate::types::{MetaStore, WatchEvent, WatchStream};

#[derive(Clone)]
pub struct RemoteMetaStore {
    endpoints: Arc<Vec<String>>,
    active_idx: Arc<AtomicUsize>,
    client: reqwest::Client,
    watch_client: reqwest::Client,
}

impl RemoteMetaStore {
    pub fn connect(endpoints: &[String]) -> Result<Self> {
        let normalized: Vec<String> = endpoints
            .iter()
            .map(|e| e.trim().trim_end_matches('/').to_string())
            .filter(|e| !e.is_empty())
            .collect();
        if normalized.is_empty() {
            anyhow::bail!("RemoteMetaStore requires at least one endpoint");
        }
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()?;
        let watch_client = reqwest::Client::builder().build()?;
        Ok(Self {
            endpoints: Arc::new(normalized),
            active_idx: Arc::new(AtomicUsize::new(0)),
            client,
            watch_client,
        })
    }

    async fn post_json<Req, Resp>(&self, path: &str, body: &Req) -> Result<Resp>
    where
        Req: serde::Serialize,
        Resp: serde::de::DeserializeOwned,
    {
        let count = self.endpoints.len();
        let start = self.active_idx.load(Ordering::Relaxed) % count;
        let mut last_err: Option<anyhow::Error> = None;

        for offset in 0..count {
            let idx = (start + offset) % count;
            let url = format!("{}{}", self.endpoints[idx], path);
            match self.client.post(&url).json(body).send().await {
                Ok(resp) => {
                    if resp.status().is_success() {
                        self.active_idx.store(idx, Ordering::Relaxed);
                        return resp.json::<Resp>().await.context("invalid JSON response");
                    }
                    let status = resp.status();
                    let text = resp.text().await.unwrap_or_default();
                    let err = anyhow::anyhow!("remote meta {} failed ({}): {}", path, status, text);
                    if status.is_server_error() && offset + 1 < count {
                        last_err = Some(err);
                        continue;
                    }
                    return Err(err);
                }
                Err(e) => {
                    last_err = Some(e.into());
                }
            }
        }
        Err(anyhow::anyhow!(
            "all remote meta endpoints failed for {}: {:?}",
            path,
            last_err
        ))
    }

    async fn post_empty<Req: serde::Serialize>(&self, path: &str, body: &Req) -> Result<()> {
        let count = self.endpoints.len();
        let start = self.active_idx.load(Ordering::Relaxed) % count;
        let mut last_err: Option<anyhow::Error> = None;

        for offset in 0..count {
            let idx = (start + offset) % count;
            let url = format!("{}{}", self.endpoints[idx], path);
            match self.client.post(&url).json(body).send().await {
                Ok(resp) => {
                    if resp.status().is_success() {
                        self.active_idx.store(idx, Ordering::Relaxed);
                        return Ok(());
                    }
                    let status = resp.status();
                    let text = resp.text().await.unwrap_or_default();
                    let err = anyhow::anyhow!("remote meta {} failed ({}): {}", path, status, text);
                    if status.is_server_error() && offset + 1 < count {
                        last_err = Some(err);
                        continue;
                    }
                    return Err(err);
                }
                Err(e) => {
                    last_err = Some(e.into());
                }
            }
        }
        Err(anyhow::anyhow!(
            "all remote meta endpoints failed for {}: {:?}",
            path,
            last_err
        ))
    }
}

#[async_trait::async_trait]
impl MetaStore for RemoteMetaStore {
    async fn put(&self, key: &str, value: Vec<u8>, ttl_ms: Option<u64>) -> Result<u64> {
        let resp: RevisionResponse = self
            .post_json(
                "/v1/meta/put",
                &PutRequest {
                    key: key.to_string(),
                    value_b64: encode_bytes(&value),
                    ttl_ms,
                    lease_id: None,
                },
            )
            .await?;
        Ok(resp.revision)
    }

    async fn get(&self, key: &str) -> Result<Option<(Vec<u8>, u64)>> {
        let resp: GetResponse = self
            .post_json(
                "/v1/meta/get",
                &GetRequest {
                    key: key.to_string(),
                },
            )
            .await?;
        if !resp.found {
            return Ok(None);
        }
        let val = match resp.value_b64 {
            Some(b64) => decode_bytes(&b64)?,
            None => Vec::new(),
        };
        Ok(Some((val, resp.revision)))
    }

    async fn delete(&self, key: &str) -> Result<u64> {
        let resp: RevisionResponse = self
            .post_json(
                "/v1/meta/delete",
                &DeleteRequest {
                    key: key.to_string(),
                },
            )
            .await?;
        Ok(resp.revision)
    }

    async fn list_prefix(&self, prefix: &str) -> Result<Vec<(String, Vec<u8>, u64)>> {
        let (items, _) = self.list_prefix_snapshot(prefix).await?;
        Ok(items)
    }

    async fn list_prefix_snapshot(
        &self,
        prefix: &str,
    ) -> Result<(Vec<(String, Vec<u8>, u64)>, u64)> {
        let resp: ListPrefixResponse = self
            .post_json(
                "/v1/meta/list_prefix",
                &ListPrefixRequest {
                    prefix: prefix.to_string(),
                },
            )
            .await?;
        let mut items = Vec::with_capacity(resp.items.len());
        for item in resp.items {
            items.push((item.key, decode_bytes(&item.value_b64)?, item.revision));
        }
        Ok((items, resp.snapshot_revision))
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
        let resp: CasResponse = self
            .post_json(
                "/v1/meta/cas",
                &CasRequest {
                    key: key.to_string(),
                    expected_revision,
                    value_b64: encode_bytes(&value),
                    guards: guards.to_vec(),
                },
            )
            .await?;
        Ok((resp.succeeded, resp.revision))
    }

    async fn watch_prefix(
        &self,
        prefix: &str,
        start_revision_exclusive: Option<u64>,
    ) -> Result<WatchStream> {
        let count = self.endpoints.len();
        let start = self.active_idx.load(Ordering::Relaxed) % count;
        let mut last_err = None;
        let mut chosen_resp = None;

        for offset in 0..count {
            let idx = (start + offset) % count;
            let url = format!("{}/v1/meta/watch", self.endpoints[idx]);
            let mut query: Vec<(&str, String)> = vec![("prefix", prefix.to_string())];
            if let Some(rev) = start_revision_exclusive {
                query.push(("start_revision_exclusive", rev.to_string()));
            }
            match self.watch_client.get(&url).query(&query).send().await {
                Ok(resp) if resp.status().is_success() => {
                    self.active_idx.store(idx, Ordering::Relaxed);
                    chosen_resp = Some(resp);
                    break;
                }
                Ok(resp) => {
                    last_err = Some(anyhow::anyhow!("watch HTTP {}", resp.status()));
                }
                Err(e) => {
                    last_err = Some(e.into());
                }
            }
        }

        let resp = chosen_resp
            .ok_or_else(|| anyhow::anyhow!("failed to open remote watch stream: {:?}", last_err))?;
        let mut bytes_stream = resp.bytes_stream();
        let (tx, rx) = tokio::sync::mpsc::channel::<WatchEvent>(1024);

        tokio::spawn(async move {
            let mut buf = String::new();
            while let Some(chunk) = bytes_stream.next().await {
                let Ok(bytes) = chunk else {
                    return;
                };
                buf.push_str(&String::from_utf8_lossy(&bytes));
                while let Some(pos) = buf.find('\n') {
                    let line = buf[..pos].trim_end_matches('\r').to_string();
                    buf.drain(..=pos);
                    if let Some(data) = line.strip_prefix("data:") {
                        let json = data.trim();
                        if json.is_empty() {
                            continue;
                        }
                        if let Ok(wire) = serde_json::from_str::<WireWatchEvent>(json) {
                            let value = match wire.value_b64 {
                                Some(b64) => match decode_bytes(&b64) {
                                    Ok(v) => Some(v),
                                    Err(_) => continue,
                                },
                                None => None,
                            };
                            let ev = WatchEvent {
                                key: wire.key,
                                value,
                                revision: wire.revision,
                            };
                            if tx.send(ev).await.is_err() {
                                return;
                            }
                        }
                    }
                }
            }
        });

        Ok(Box::pin(ReceiverStream::new(rx)))
    }

    async fn grant_lease(&self, ttl_secs: i64) -> Result<i64> {
        let resp: GrantLeaseResponse = self
            .post_json("/v1/meta/lease/grant", &GrantLeaseRequest { ttl_secs })
            .await?;
        Ok(resp.lease_id)
    }

    async fn put_with_lease(&self, key: &str, value: Vec<u8>, lease_id: i64) -> Result<u64> {
        let resp: RevisionResponse = self
            .post_json(
                "/v1/meta/put",
                &PutRequest {
                    key: key.to_string(),
                    value_b64: encode_bytes(&value),
                    ttl_ms: None,
                    lease_id: Some(lease_id),
                },
            )
            .await?;
        Ok(resp.revision)
    }

    async fn keep_alive_lease(&self, lease_id: i64) -> Result<()> {
        self.post_empty("/v1/meta/lease/keepalive", &LeaseIdRequest { lease_id })
            .await
    }

    async fn revoke_lease(&self, lease_id: i64) -> Result<u64> {
        let resp: RevisionResponse = self
            .post_json("/v1/meta/lease/revoke", &LeaseIdRequest { lease_id })
            .await?;
        Ok(resp.revision)
    }
}
