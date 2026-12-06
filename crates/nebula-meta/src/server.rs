//! Lightweight HTTP/SSE server exposing any `Arc<dyn MetaStore>`.
//!
//! Because `build_router` accepts `Arc<dyn MetaStore>`, the exact same server can front:
//! - a single-node `LocalMetaStore` (embedded WAL),
//! - a `PrefixRouterMetaStore` (hot/cold sharded control plane), or
//! - a `RemoteMetaStore` (acting as a watch fan-out proxy in large clusters).

use std::convert::Infallible;
use std::net::SocketAddr;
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

#[derive(Clone)]
struct ServerState {
    store: Arc<dyn MetaStore>,
}

pub fn build_router(store: Arc<dyn MetaStore>) -> Router {
    let state = ServerState { store };
    Router::new()
        .route("/healthz", get(healthz))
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

fn internal_err(e: anyhow::Error) -> (StatusCode, String) {
    (StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
}

async fn healthz() -> impl IntoResponse {
    (StatusCode::OK, "ok")
}

async fn handle_put(
    State(state): State<ServerState>,
    Json(req): Json<PutRequest>,
) -> Result<Json<RevisionResponse>, (StatusCode, String)> {
    let value =
        decode_bytes(&req.value_b64).map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    let rev = match req.lease_id {
        Some(lid) => state
            .store
            .put_with_lease(&req.key, value, lid)
            .await
            .map_err(internal_err)?,
        None => state
            .store
            .put(&req.key, value, req.ttl_ms)
            .await
            .map_err(internal_err)?,
    };
    Ok(Json(RevisionResponse { revision: rev }))
}

async fn handle_get(
    State(state): State<ServerState>,
    Json(req): Json<GetRequest>,
) -> Result<Json<GetResponse>, (StatusCode, String)> {
    match state.store.get(&req.key).await.map_err(internal_err)? {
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
    let rev = state.store.delete(&req.key).await.map_err(internal_err)?;
    Ok(Json(RevisionResponse { revision: rev }))
}

async fn handle_list_prefix(
    State(state): State<ServerState>,
    Json(req): Json<ListPrefixRequest>,
) -> Result<Json<ListPrefixResponse>, (StatusCode, String)> {
    let (items, snap_rev) = state
        .store
        .list_prefix_snapshot(&req.prefix)
        .await
        .map_err(internal_err)?;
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
    let value =
        decode_bytes(&req.value_b64).map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    let (succeeded, revision) = state
        .store
        .compare_and_swap_guarded(&req.key, req.expected_revision, value, &req.guards)
        .await
        .map_err(internal_err)?;
    Ok(Json(CasResponse {
        succeeded,
        revision,
    }))
}

async fn handle_lease_grant(
    State(state): State<ServerState>,
    Json(req): Json<GrantLeaseRequest>,
) -> Result<Json<GrantLeaseResponse>, (StatusCode, String)> {
    let lease_id = state
        .store
        .grant_lease(req.ttl_secs)
        .await
        .map_err(internal_err)?;
    Ok(Json(GrantLeaseResponse { lease_id }))
}

async fn handle_lease_keepalive(
    State(state): State<ServerState>,
    Json(req): Json<LeaseIdRequest>,
) -> Result<StatusCode, (StatusCode, String)> {
    state
        .store
        .keep_alive_lease(req.lease_id)
        .await
        .map_err(internal_err)?;
    Ok(StatusCode::OK)
}

async fn handle_lease_revoke(
    State(state): State<ServerState>,
    Json(req): Json<LeaseIdRequest>,
) -> Result<Json<RevisionResponse>, (StatusCode, String)> {
    let rev = state
        .store
        .revoke_lease(req.lease_id)
        .await
        .map_err(internal_err)?;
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
        .map_err(internal_err)?;

    let sse_stream = stream.filter_map(|ev| {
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
