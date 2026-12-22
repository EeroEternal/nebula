use std::sync::Arc;

use axum::{
    middleware,
    routing::{get, post},
    Router,
};
use clap::Parser;

use crate::args::Args;
use crate::handlers::{healthz, proxy_chat_completions};
use crate::metrics::{metrics_handler, track_requests};
use crate::state::AppState;
use crate::sync::{endpoints_sync_loop, models_sync_loop, placement_sync_loop, stats_sync_loop};

pub async fn run_from_args(raw_args: Vec<String>) -> anyhow::Result<()> {
    let mut argv = vec!["router".to_string()];
    argv.extend(raw_args);
    let args = Args::try_parse_from(argv)?;
    run(args).await
}

pub async fn run(args: Args) -> anyhow::Result<()> {
    let _otel_guard = common::telemetry::init_tracing(
        "nebula-router",
        args.common.xtrace_url.as_deref(),
        args.common.xtrace_token.as_deref(),
        &args.common.log_format,
    );

    let store = meta::MetaStoreHandle::connect(&args.common.meta_endpoints()).await?;

    let strategy = crate::strategy::parse_strategy(&args.routing_strategy)
        .map_err(|e| anyhow::anyhow!("invalid routing strategy: {e}"))?;
    let router = crate::Router::with_strategy(strategy);

    let (r1, s1) = (router.clone(), store.clone());
    tokio::spawn(async move {
        if let Err(e) = endpoints_sync_loop(s1, r1).await {
            tracing::error!(error=%e, "endpoints sync loop exited");
        }
    });
    let (r2, s2) = (router.clone(), store.clone());
    tokio::spawn(async move {
        if let Err(e) = placement_sync_loop(s2, r2).await {
            tracing::error!(error=%e, "placement sync loop exited");
        }
    });
    let (r3, s3) = (router.clone(), store.clone());
    tokio::spawn(async move {
        if let Err(e) = models_sync_loop(s3, r3).await {
            tracing::error!(error=%e, "model specs sync loop exited");
        }
    });
    let (r4, s4) = (router.clone(), store.clone());
    tokio::spawn(async move {
        if let Err(e) = stats_sync_loop(s4, r4).await {
            tracing::error!(error=%e, "stats sync loop exited");
        }
    });

    let upstream = common::upstream_transport_from_env()
        .map_err(|e| anyhow::anyhow!("failed to build upstream transport: {e}"))?;
    let metrics = Arc::new(crate::metrics::Metrics::default());

    let max_request_body_bytes = std::env::var("NEBULA_ROUTER_MAX_REQUEST_BODY_BYTES")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(4 * 1024 * 1024);
    let retry_max = std::env::var("NEBULA_ROUTER_RETRY_MAX")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(1);
    let retry_backoff_ms = std::env::var("NEBULA_ROUTER_RETRY_BACKOFF_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(75);

    let auth = common::auth::parse_auth_from_env();

    let st = AppState {
        model_uid: args.model_uid,
        router,
        upstream,
        metrics,
        max_request_body_bytes,
        retry_max,
        retry_backoff_ms,
        auth,
        session_extract: common::SessionExtractConfig::from_env(),
    };

    let authed_routes = Router::new()
        .route("/v1/chat/completions", post(proxy_chat_completions))
        .route("/v1/completions", post(proxy_chat_completions))
        .route("/v1/embeddings", post(proxy_chat_completions))
        .route("/v1/rerank", post(proxy_chat_completions))
        .route("/v1/score", post(proxy_chat_completions))
        .route(
            "/v1/models",
            post(proxy_chat_completions).get(proxy_chat_completions),
        )
        .layer(middleware::from_fn_with_state(
            st.clone(),
            common::auth::auth_middleware::<AppState>,
        ));

    let public_routes = Router::new()
        .route("/healthz", get(healthz))
        .route("/metrics", get(metrics_handler));

    let app = public_routes
        .merge(authed_routes)
        .layer(middleware::from_fn_with_state(st.clone(), track_requests))
        .with_state(st);

    let listener = tokio::net::TcpListener::bind(&args.listen_addr).await?;
    tracing::info!(addr = %args.listen_addr, "nebula-router listening");
    axum::serve(listener, app).await?;
    Ok(())
}
