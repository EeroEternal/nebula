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
        .route(
            "/v1/kv/shared/:model_uid/:chunk_hash",
            get(get_shared_chunk),
        )
        .layer(DefaultBodyLimit::max(MAX_CHUNK_BODY_BYTES))
        .with_state(manager)
}

/// Run the Nebula KV Cache Manager HTTP server + background pin-expiry sweeper
/// (and optional ZMQ KV-event subscriber for vLLM / SGLang / zstep).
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
