//! Axum HTTP/binary server for the Nebula KV Cache Manager (`nebula serve kv`).

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post, put};
use axum::{Json, Router};
use serde::Deserialize;

use crate::kv_events::kv_events_loop;
use crate::manager::NebulaKvManager;
use crate::store::{KvStoreConfig, KvStoreError, KvTier};

/// Default max chunk payload size (128 MiB per HTTP PUT).
const MAX_CHUNK_BODY_BYTES: usize = 128 * 1024 * 1024;

#[derive(Debug, Deserialize)]
struct LookupRequest {
    #[serde(alias = "instance_id")]
    model_uid: String,
    tokens: Vec<u32>,
}

#[derive(Debug, Deserialize)]
struct PinRequest {
    instance_id: String,
    #[serde(default)]
    location: Option<String>,
    tokens: Vec<u32>,
    #[serde(default)]
    ttl_sec: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct UnpinRequest {
    instance_id: String,
    tokens: Vec<u32>,
}

#[derive(Debug, Deserialize)]
struct ClearRequest {
    instance_id: String,
    #[serde(default)]
    location: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ChunkPath {
    model_uid: String,
    instance_id: String,
    chunk_hash: String,
}

async fn healthz() -> impl IntoResponse {
    (StatusCode::OK, "ok\n")
}

async fn metrics(State(mgr): State<Arc<NebulaKvManager>>) -> impl IntoResponse {
    (
        StatusCode::OK,
        [("content-type", "text/plain; version=0.0.4; charset=utf-8")],
        mgr.prometheus_metrics(),
    )
}

async fn stats(State(mgr): State<Arc<NebulaKvManager>>) -> impl IntoResponse {
    Json(mgr.stats())
}

async fn lookup(
    State(mgr): State<Arc<NebulaKvManager>>,
    Json(req): Json<LookupRequest>,
) -> impl IntoResponse {
    Json(mgr.lookup(&req.model_uid, &req.tokens))
}

async fn pin(
    State(mgr): State<Arc<NebulaKvManager>>,
    Json(req): Json<PinRequest>,
) -> impl IntoResponse {
    let tier = req.location.as_deref().and_then(KvTier::parse_loose);
    Json(mgr.pin(&req.instance_id, tier, &req.tokens, req.ttl_sec))
}

async fn unpin(
    State(mgr): State<Arc<NebulaKvManager>>,
    Json(req): Json<UnpinRequest>,
) -> impl IntoResponse {
    Json(mgr.unpin(&req.instance_id, &req.tokens))
}

async fn clear(
    State(mgr): State<Arc<NebulaKvManager>>,
    Json(req): Json<ClearRequest>,
) -> impl IntoResponse {
    let tier = req.location.as_deref().and_then(KvTier::parse_loose);
    Json(mgr.clear(&req.instance_id, tier))
}

async fn put_chunk(
    State(mgr): State<Arc<NebulaKvManager>>,
    Path(p): Path<ChunkPath>,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    let token_count = headers
        .get("x-nebula-token-count")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok());
    let tenant_id = headers
        .get("x-nebula-tenant-id")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);

    match mgr.put_chunk(
        &p.model_uid,
        &p.instance_id,
        &p.chunk_hash,
        body,
        token_count,
        tenant_id,
    ) {
        Ok(meta) => (StatusCode::OK, Json(serde_json::json!(meta))).into_response(),
        Err(KvStoreError::TenantQuotaExceeded { .. }) => (
            StatusCode::TOO_MANY_REQUESTS,
            Json(serde_json::json!({"error": "tenant KV quota exceeded"})),
        )
            .into_response(),
        Err(KvStoreError::ChunkTooLarge { .. }) => (
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(serde_json::json!({"error": "chunk exceeds KV store capacity"})),
        )
            .into_response(),
        Err(KvStoreError::NoEvictableCapacity) => (
            StatusCode::INSUFFICIENT_STORAGE,
            Json(serde_json::json!({"error": "insufficient evictable KV capacity"})),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": e.to_string()})),
        )
            .into_response(),
    }
}

async fn get_chunk(
    State(mgr): State<Arc<NebulaKvManager>>,
    Path(p): Path<ChunkPath>,
) -> impl IntoResponse {
    match mgr.get_chunk(&p.model_uid, &p.instance_id, &p.chunk_hash) {
        Some((bytes, meta)) => (
            StatusCode::OK,
            [
                ("content-type", "application/octet-stream"),
                ("x-nebula-kv-tier", meta.tier.as_str()),
            ],
            bytes,
        )
            .into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn head_chunk(
    State(mgr): State<Arc<NebulaKvManager>>,
    Path(p): Path<ChunkPath>,
) -> impl IntoResponse {
    match mgr.has_chunk(&p.model_uid, &p.instance_id, &p.chunk_hash) {
        Some(tier) => (StatusCode::OK, [("x-nebula-kv-tier", tier.as_str())]).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn delete_chunk(
    State(mgr): State<Arc<NebulaKvManager>>,
    Path(p): Path<ChunkPath>,
) -> impl IntoResponse {
    match mgr.delete_chunk(&p.model_uid, &p.instance_id, &p.chunk_hash) {
        Some(tokens) => (
            StatusCode::OK,
            Json(serde_json::json!({"deleted_tokens": tokens})),
        )
            .into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

#[derive(Debug, Deserialize)]
struct SharedChunkPath {
    model_uid: String,
    chunk_hash: String,
}

async fn get_shared_chunk(
    State(mgr): State<Arc<NebulaKvManager>>,
    Path(p): Path<SharedChunkPath>,
) -> impl IntoResponse {
    match mgr.get_shared_chunk(&p.model_uid, &p.chunk_hash) {
        Some((bytes, meta)) => (
            StatusCode::OK,
            [
                ("content-type", "application/octet-stream"),
                ("x-nebula-kv-tier", meta.tier.as_str()),
            ],
            bytes,
        )
            .into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

#[derive(Debug, Deserialize)]
struct BatchKeysRequest {
    keys: Vec<String>,
}

/// Batch existence probe for cross-node Shared L2 (`POST /v1/kv/shared/:model_uid/exists`).
async fn batch_exists_shared(
    State(mgr): State<Arc<NebulaKvManager>>,
    Path(model_uid): Path<String>,
    Json(req): Json<BatchKeysRequest>,
) -> impl IntoResponse {
    let exists: Vec<bool> = req
        .keys
        .iter()
        .map(|k| mgr.has_shared_chunk(&model_uid, k))
        .collect();
    Json(serde_json::json!({ "exists": exists }))
}

/// Batch binary PUT for cross-node Shared L2 (`POST /v1/kv/shared/:model_uid/batch_put`).
///
/// Wire format (little-endian):
/// `[u32 count]` followed by `count` records of
/// `[u16 key_len][key utf8 bytes][u32 data_len][raw data bytes]`.
async fn batch_put_shared(
    State(mgr): State<Arc<NebulaKvManager>>,
    Path(model_uid): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    let instance_id = headers
        .get("x-nebula-instance-id")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("shared")
        .to_string();
    let buf = body.as_ref();
    if buf.len() < 4 {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "truncated batch_put header"})),
        )
            .into_response();
    }
    let count = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    let mut cursor = 4usize;
    let mut stored = Vec::with_capacity(count.min(4096));
    for _ in 0..count {
        if cursor + 2 > buf.len() {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": "truncated key_len in batch_put"})),
            )
                .into_response();
        }
        let key_len = u16::from_le_bytes([buf[cursor], buf[cursor + 1]]) as usize;
        cursor += 2;
        if cursor + key_len + 4 > buf.len() {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": "truncated key/data_len in batch_put"})),
            )
                .into_response();
        }
        let Ok(key) = std::str::from_utf8(&buf[cursor..cursor + key_len]) else {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": "non-UTF8 key in batch_put"})),
            )
                .into_response();
        };
        cursor += key_len;
        let data_len = u32::from_le_bytes([
            buf[cursor],
            buf[cursor + 1],
            buf[cursor + 2],
            buf[cursor + 3],
        ]) as usize;
        cursor += 4;
        if cursor + data_len > buf.len() {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": "truncated payload in batch_put"})),
            )
                .into_response();
        }
        let slice = body.slice(cursor..cursor + data_len);
        cursor += data_len;
        let ok = mgr
            .put_chunk(&model_uid, &instance_id, key, slice, None, None)
            .is_ok();
        stored.push(ok);
    }
    (
        StatusCode::OK,
        Json(serde_json::json!({ "stored": stored })),
    )
        .into_response()
}

/// Batch binary GET for cross-node Shared L2 (`POST /v1/kv/shared/:model_uid/batch_get`).
///
/// Response wire format (little-endian `application/octet-stream`):
/// `[u32 count]` followed by `count` records of
/// `[u8 found (0|1)][u32 data_len][raw data bytes]`.
async fn batch_get_shared(
    State(mgr): State<Arc<NebulaKvManager>>,
    Path(model_uid): Path<String>,
    Json(req): Json<BatchKeysRequest>,
) -> impl IntoResponse {
    let mut out = Vec::with_capacity(4 + req.keys.len() * 5);
    out.extend_from_slice(&(req.keys.len() as u32).to_le_bytes());
    for key in &req.keys {
        if let Some((bytes, _meta)) = mgr.get_shared_chunk(&model_uid, key) {
            out.push(1u8);
            out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
            out.extend_from_slice(&bytes);
        } else {
            out.push(0u8);
            out.extend_from_slice(&0u32.to_le_bytes());
        }
    }
    (
        StatusCode::OK,
        [("content-type", "application/octet-stream")],
        Bytes::from(out),
    )
        .into_response()
}

/// Build the Axum router for [`NebulaKvManager`].
pub fn build_router(manager: Arc<NebulaKvManager>) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/metrics", get(metrics))
        .route("/v1/kv/stats", get(stats))
        .route("/v1/kv/lookup", post(lookup))
        .route("/lookup", post(lookup))
        .route("/v1/kv/pin", post(pin))
        .route("/pin", post(pin))
        .route("/v1/kv/unpin", post(unpin))
        .route("/unpin", post(unpin))
        .route("/v1/kv/clear", post(clear))
        .route("/clear", post(clear))
        .route(
            "/v1/kv/chunks/:model_uid/:instance_id/:chunk_hash",
            put(put_chunk)
                .get(get_chunk)
                .head(head_chunk)
                .delete(delete_chunk),
        )
        .route("/v1/kv/shared/:model_uid/exists", post(batch_exists_shared))
        .route(
            "/v1/kv/shared/:model_uid/batch_put",
            post(batch_put_shared).layer(DefaultBodyLimit::max(512 * 1024 * 1024)),
        )
        .route("/v1/kv/shared/:model_uid/batch_get", post(batch_get_shared))
        .route(
            "/v1/kv/shared/:model_uid/:chunk_hash",
            get(get_shared_chunk),
        )
        .layer(DefaultBodyLimit::max(MAX_CHUNK_BODY_BYTES))
        .with_state(manager)
}

/// Run the Nebula KV Cache Manager HTTP server + background pin-expiry sweeper
/// (and optional ZMQ KV-event subscriber for vLLM / SGLang / xengine).
pub async fn serve(
    listen: SocketAddr,
    config: KvStoreConfig,
    zmq_bind: Option<String>,
) -> anyhow::Result<()> {
    let manager = Arc::new(NebulaKvManager::new(config)?);

    // Periodic sweeper for expired pin leases.
    let sweep_mgr = Arc::clone(&manager);
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(15));
        loop {
            tick.tick().await;
            let swept = sweep_mgr.store().sweep_expired_pins();
            if swept > 0 {
                tracing::debug!(swept, "swept expired KV pin leases");
            }
        }
    });

    // Optional ZMQ KV-event ingestion for live L0 GPU prefix awareness across engines.
    if let Some(bind) = zmq_bind.filter(|s| !s.trim().is_empty()) {
        let index = manager.prefix_index();
        tracing::info!(zmq_bind = %bind, "starting Nebula KV ZMQ event subscriber");
        tokio::spawn(async move {
            if let Err(e) = kv_events_loop(Some(bind), Vec::new(), index).await {
                tracing::warn!(error = %e, "Nebula KV ZMQ event subscriber stopped");
            }
        });
    }

    let app = build_router(manager);
    let listener = tokio::net::TcpListener::bind(listen).await?;
    tracing::info!(%listen, "nebula kv cache manager listening");
    axum::serve(listener, app).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn shared_l2_batch_put_exists_and_get_roundtrip() {
        let mgr = Arc::new(NebulaKvManager::new(KvStoreConfig::default()).expect("mgr"));
        let app = build_router(mgr);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let client = reqwest::Client::new();
        let base = format!("http://{addr}/v1/kv/shared/dsv41");

        // Build binary batch_put payload with 2 chunks.
        let mut put_body = Vec::new();
        put_body.extend_from_slice(&2u32.to_le_bytes());
        for (k, v) in [
            ("blk_a", b"hello-kv-1".as_slice()),
            ("blk_b", b"world-kv-2".as_slice()),
        ] {
            put_body.extend_from_slice(&(k.len() as u16).to_le_bytes());
            put_body.extend_from_slice(k.as_bytes());
            put_body.extend_from_slice(&(v.len() as u32).to_le_bytes());
            put_body.extend_from_slice(v);
        }
        let put_resp = client
            .post(format!("{base}/batch_put"))
            .header("content-type", "application/octet-stream")
            .header("x-nebula-instance-id", "replica-0")
            .body(put_body)
            .send()
            .await
            .unwrap();
        assert_eq!(put_resp.status(), reqwest::StatusCode::OK);
        let put_json: serde_json::Value = put_resp.json().await.unwrap();
        assert_eq!(put_json["stored"], serde_json::json!([true, true]));

        // Probe batch exists for [blk_a, missing, blk_b].
        let exists_resp = client
            .post(format!("{base}/exists"))
            .json(&serde_json::json!({"keys": ["blk_a", "missing", "blk_b"]}))
            .send()
            .await
            .unwrap();
        assert_eq!(exists_resp.status(), reqwest::StatusCode::OK);
        let exists_json: serde_json::Value = exists_resp.json().await.unwrap();
        assert_eq!(
            exists_json["exists"],
            serde_json::json!([true, false, true])
        );

        // Batch GET [blk_a, missing, blk_b].
        let get_resp = client
            .post(format!("{base}/batch_get"))
            .json(&serde_json::json!({"keys": ["blk_a", "missing", "blk_b"]}))
            .send()
            .await
            .unwrap();
        assert_eq!(get_resp.status(), reqwest::StatusCode::OK);
        let raw = get_resp.bytes().await.unwrap();
        let count = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]);
        assert_eq!(count, 3);
        let mut cur = 4usize;
        let mut results: Vec<Option<Vec<u8>>> = Vec::new();
        for _ in 0..count {
            let found = raw[cur] != 0;
            let len = u32::from_le_bytes([raw[cur + 1], raw[cur + 2], raw[cur + 3], raw[cur + 4]])
                as usize;
            cur += 5;
            if found {
                results.push(Some(raw[cur..cur + len].to_vec()));
                cur += len;
            } else {
                results.push(None);
            }
        }
        assert_eq!(cur, raw.len());
        assert_eq!(results[0].as_deref(), Some(b"hello-kv-1".as_slice()));
        assert_eq!(results[1], None);
        assert_eq!(results[2].as_deref(), Some(b"world-kv-2".as_slice()));
        srv.abort();
    }
}
