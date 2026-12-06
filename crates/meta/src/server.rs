//! Lightweight HTTP/SSE server exposing any `Arc<dyn MetaStore>` + Prometheus `/metrics`.
//!
//! Because `build_router` accepts `Arc<dyn MetaStore>`, the exact same server can front:
//! - a single-node `LocalMetaStore` (embedded WAL),
//! - a `PrefixRouterMetaStore` (hot/cold sharded control plane), or
//! - a `RemoteMetaStore` (acting as a watch fan-out proxy in large clusters).

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use tokio_stream::StreamExt;

use crate::protocol::{
    decode_bytes, encode_bytes, CasRequest, CasResponse, DeleteRequest, GetRequest, GetResponse,
    GrantLeaseRequest, GrantLeaseResponse, KvItem, LeaseIdRequest, ListPrefixRequest,
    ListPrefixResponse, PutRequest, RevisionResponse, WatchQuery, WireWatchEvent,
};
use crate::types::MetaStore;

#[derive(Default)]
struct MetaMetrics {
    put_total: AtomicU64,
    get_total: AtomicU64,
    delete_total: AtomicU64,
    list_total: AtomicU64,
    cas_total: AtomicU64,
    lease_total: AtomicU64,
    ephemeral_writes_total: AtomicU64,
    errors_total: AtomicU64,
    watch_streams_active: AtomicI64,
}

fn is_default_ephemeral_key(key: &str) -> bool {
    key.starts_with("/stats/") || key.starts_with("/download_progress/")
}

impl MetaMetrics {
    fn render_prometheus(&self) -> String {
        format!(
            concat!(
                "# HELP nebula_meta_requests_total Total MetaStore HTTP RPC requests\n",
                "# TYPE nebula_meta_requests_total counter\n",
                "nebula_meta_requests_total{{op=\"put\"}} {}\n",
                "nebula_meta_requests_total{{op=\"get\"}} {}\n",
                "nebula_meta_requests_total{{op=\"delete\"}} {}\n",
                "nebula_meta_requests_total{{op=\"list_prefix\"}} {}\n",
                "nebula_meta_requests_total{{op=\"cas\"}} {}\n",
                "nebula_meta_requests_total{{op=\"lease\"}} {}\n",
                "# HELP nebula_meta_ephemeral_writes_total Total telemetry-plane ephemeral writes bypassing durable WAL/Raft\n",
                "# TYPE nebula_meta_ephemeral_writes_total counter\n",
                "nebula_meta_ephemeral_writes_total {}\n",
                "# HELP nebula_meta_request_errors_total Total MetaStore HTTP RPC errors\n",
                "# TYPE nebula_meta_request_errors_total counter\n",
                "nebula_meta_request_errors_total {}\n",
                "# HELP nebula_meta_watch_streams_active Currently active SSE watch streams\n",
                "# TYPE nebula_meta_watch_streams_active gauge\n",
                "nebula_meta_watch_streams_active {}\n",
            ),
            self.put_total.load(Ordering::Relaxed),
            self.get_total.load(Ordering::Relaxed),
            self.delete_total.load(Ordering::Relaxed),
            self.list_total.load(Ordering::Relaxed),
            self.cas_total.load(Ordering::Relaxed),
            self.lease_total.load(Ordering::Relaxed),
            self.ephemeral_writes_total.load(Ordering::Relaxed),
            self.errors_total.load(Ordering::Relaxed),
            self.watch_streams_active.load(Ordering::Relaxed),
        )
    }
}

struct WatchStreamGuard {
    metrics: Arc<MetaMetrics>,
}

impl Drop for WatchStreamGuard {
    fn drop(&mut self) {
        self.metrics
            .watch_streams_active
            .fetch_sub(1, Ordering::Relaxed);
    }
}

#[derive(Clone)]
struct ServerState {
    store: Arc<dyn MetaStore>,
    metrics: Arc<MetaMetrics>,
}

pub fn build_router(store: Arc<dyn MetaStore>) -> Router {
    let state = ServerState {
        store,
        metrics: Arc::new(MetaMetrics::default()),
    };
    Router::new()
        .route("/healthz", get(healthz))
        .route("/metrics", get(handle_metrics))
        .route("/v1/meta/put", post(handle_put))
        .route("/v1/meta/get", post(handle_get))
        .route("/v1/meta/delete", post(handle_delete))
        .route("/v1/meta/list_prefix", post(handle_list_prefix))
        .route("/v1/meta/cas", post(handle_cas))
        .route("/v1/meta/lease/grant", post(handle_lease_grant))
        .route("/v1/meta/lease/keepalive", post(handle_lease_keepalive))
        .route("/v1/meta/lease/revoke", post(handle_lease_revoke))
        .route("/v1/meta/watch", get(handle_watch))
        .with_state(state)
}

pub async fn serve(addr: SocketAddr, store: Arc<dyn MetaStore>) -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!(%addr, "nebula-metad listening");
    axum::serve(listener, build_router(store)).await?;
    Ok(())
}

fn internal_err(metrics: &MetaMetrics, e: anyhow::Error) -> (StatusCode, String) {
    metrics.errors_total.fetch_add(1, Ordering::Relaxed);
    (StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
}

async fn healthz() -> impl IntoResponse {
    (StatusCode::OK, "ok")
}

async fn handle_metrics(State(state): State<ServerState>) -> impl IntoResponse {
    (
        StatusCode::OK,
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; version=0.0.4",
        )],
        state.metrics.render_prometheus(),
    )
}

async fn handle_put(
    State(state): State<ServerState>,
    Json(req): Json<PutRequest>,
) -> Result<Json<RevisionResponse>, (StatusCode, String)> {
    state.metrics.put_total.fetch_add(1, Ordering::Relaxed);
    if is_default_ephemeral_key(&req.key) {
        state
            .metrics
            .ephemeral_writes_total
            .fetch_add(1, Ordering::Relaxed);
    }
    let value =
        decode_bytes(&req.value_b64).map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    let rev = match req.lease_id {
        Some(lid) => state
            .store
            .put_with_lease(&req.key, value, lid)
            .await
            .map_err(|e| internal_err(&state.metrics, e))?,
        None => state
            .store
            .put(&req.key, value, req.ttl_ms)
            .await
            .map_err(|e| internal_err(&state.metrics, e))?,
    };
    Ok(Json(RevisionResponse { revision: rev }))
}

async fn handle_get(
    State(state): State<ServerState>,
    Json(req): Json<GetRequest>,
) -> Result<Json<GetResponse>, (StatusCode, String)> {
    state.metrics.get_total.fetch_add(1, Ordering::Relaxed);
    match state
        .store
        .get(&req.key)
        .await
        .map_err(|e| internal_err(&state.metrics, e))?
    {
        Some((v, rev)) => Ok(Json(GetResponse {
            found: true,
            value_b64: Some(encode_bytes(&v)),
            revision: rev,
        })),
        None => Ok(Json(GetResponse {
            found: false,
            value_b64: None,
            revision: 0,
        })),
    }
}

async fn handle_delete(
    State(state): State<ServerState>,
    Json(req): Json<DeleteRequest>,
) -> Result<Json<RevisionResponse>, (StatusCode, String)> {
    state.metrics.delete_total.fetch_add(1, Ordering::Relaxed);
    let rev = state
        .store
        .delete(&req.key)
        .await
        .map_err(|e| internal_err(&state.metrics, e))?;
    Ok(Json(RevisionResponse { revision: rev }))
}

async fn handle_list_prefix(
    State(state): State<ServerState>,
    Json(req): Json<ListPrefixRequest>,
) -> Result<Json<ListPrefixResponse>, (StatusCode, String)> {
    state.metrics.list_total.fetch_add(1, Ordering::Relaxed);
    let (items, snap_rev) = state
        .store
        .list_prefix_snapshot(&req.prefix)
        .await
        .map_err(|e| internal_err(&state.metrics, e))?;
    let items = items
        .into_iter()
        .map(|(key, value, revision)| KvItem {
            key,
            value_b64: encode_bytes(&value),
            revision,
        })
        .collect();
    Ok(Json(ListPrefixResponse {
        items,
        snapshot_revision: snap_rev,
    }))
}

async fn handle_cas(
    State(state): State<ServerState>,
    Json(req): Json<CasRequest>,
) -> Result<Json<CasResponse>, (StatusCode, String)> {
    state.metrics.cas_total.fetch_add(1, Ordering::Relaxed);
    let value =
        decode_bytes(&req.value_b64).map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    let (succeeded, revision) = state
        .store
        .compare_and_swap_guarded(&req.key, req.expected_revision, value, &req.guards)
        .await
        .map_err(|e| internal_err(&state.metrics, e))?;
    Ok(Json(CasResponse {
        succeeded,
        revision,
    }))
}

async fn handle_lease_grant(
    State(state): State<ServerState>,
    Json(req): Json<GrantLeaseRequest>,
) -> Result<Json<GrantLeaseResponse>, (StatusCode, String)> {
    state.metrics.lease_total.fetch_add(1, Ordering::Relaxed);
    let lease_id = state
        .store
        .grant_lease(req.ttl_secs)
        .await
        .map_err(|e| internal_err(&state.metrics, e))?;
    Ok(Json(GrantLeaseResponse { lease_id }))
}

async fn handle_lease_keepalive(
    State(state): State<ServerState>,
    Json(req): Json<LeaseIdRequest>,
) -> Result<StatusCode, (StatusCode, String)> {
    state.metrics.lease_total.fetch_add(1, Ordering::Relaxed);
    state
        .store
        .keep_alive_lease(req.lease_id)
        .await
        .map_err(|e| internal_err(&state.metrics, e))?;
    Ok(StatusCode::OK)
}

async fn handle_lease_revoke(
    State(state): State<ServerState>,
    Json(req): Json<LeaseIdRequest>,
) -> Result<Json<RevisionResponse>, (StatusCode, String)> {
    state.metrics.lease_total.fetch_add(1, Ordering::Relaxed);
    let rev = state
        .store
        .revoke_lease(req.lease_id)
        .await
        .map_err(|e| internal_err(&state.metrics, e))?;
    Ok(Json(RevisionResponse { revision: rev }))
}

async fn handle_watch(
    State(state): State<ServerState>,
    Query(query): Query<WatchQuery>,
) -> Result<Sse<impl futures_core::Stream<Item = Result<Event, Infallible>>>, (StatusCode, String)>
{
    let stream = state
        .store
        .watch_prefix(&query.prefix, query.start_revision_exclusive)
        .await
        .map_err(|e| internal_err(&state.metrics, e))?;

    state
        .metrics
        .watch_streams_active
        .fetch_add(1, Ordering::Relaxed);
    let guard = WatchStreamGuard {
        metrics: state.metrics.clone(),
    };

    let sse_stream = stream.filter_map(move |ev| {
        let _keep_guard = &guard;
        let wire = WireWatchEvent {
            key: ev.key,
            value_b64: ev.value.as_deref().map(encode_bytes),
            revision: ev.revision,
        };
        serde_json::to_string(&wire)
            .ok()
            .map(|json| Ok(Event::default().data(json)))
    });

    Ok(Sse::new(sse_stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("ping"),
    ))
}
