use std::sync::Arc;

use axum::{
    middleware,
    routing::{get, post},
    Router,
};
use clap::Parser;

use crate::args::Args;
use crate::handlers::{healthz, internal_pd_select_decode, proxy_chat_completions};
use crate::metrics::{metrics_handler, track_requests};
use crate::state::AppState;
use crate::sync::{
    endpoints_sync_loop, models_sync_loop, pd_roles_sync_loop, placement_sync_loop,
    roofline_step_stats_loop, stats_sync_loop,
};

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

    let store = meta::MetaStoreHandle::connect(&args.common.etcd_endpoints()).await?;

    let strategy = crate::strategy::parse_strategy(&args.routing_strategy).unwrap_or_else(|e| {
        tracing::error!(error=%e, "invalid routing strategy");
        std::process::exit(1);
    });
    let router = crate::Router::with_strategy(strategy);

    let router_for_sync = router.clone();
    let store_for_endpoints = store.clone();
    let store_for_placement = store.clone();
    let router_for_placement = router.clone();

    tokio::spawn(async move {
        if let Err(e) = endpoints_sync_loop(store_for_endpoints, router_for_sync).await {
            tracing::error!(error=%e, "endpoints sync loop exited");
        }
    });

    tokio::spawn(async move {
        if let Err(e) = placement_sync_loop(store_for_placement, router_for_placement).await {
            tracing::error!(error=%e, "placement sync loop exited");
        }
    });

    let store_for_models = store.clone();
    let router_for_models = router.clone();
    tokio::spawn(async move {
        if let Err(e) = models_sync_loop(store_for_models, router_for_models).await {
            tracing::error!(error=%e, "model specs sync loop exited");
        }
    });

    let router_for_stats = router.clone();
    let store_for_stats = store.clone();
    tokio::spawn(async move {
        if let Err(e) = stats_sync_loop(store_for_stats, router_for_stats).await {
            tracing::error!(error=%e, "stats sync loop exited");
        }
    });

    let router_for_pd_roles = router.clone();
    let store_for_pd_roles = store.clone();
    tokio::spawn(async move {
        if let Err(e) = pd_roles_sync_loop(store_for_pd_roles, router_for_pd_roles).await {
            tracing::error!(error=%e, "pd_roles sync loop exited");
        }
    });

    let router_for_roofline = router.clone();
    tokio::spawn(async move {
        roofline_step_stats_loop(router_for_roofline).await;
    });

    let upstream = common::upstream_transport_from_env().unwrap_or_else(|e| {
        tracing::error!(error=%e, "failed to build the upstream transport");
        std::process::exit(1);
    });
    tracing::info!(transport = upstream.name(), "upstream transport");

    let metrics = Arc::new(crate::metrics::Metrics::default());
    let dual_write = common::DualWriteEmitter::from_env(
        "nebula-router",
        args.common.xtrace_url.as_deref(),
        args.common.xtrace_token.as_deref(),
    );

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

    // P1c: KV-event runtime (ingest / sink / TTL) — shared with the gateway's
    // embedded mode so both modes feed the prefix index identically.
    crate::kv_events::start_kv_runtime(router.prefix_index().clone());

    let st = AppState {
        model_uid: args.model_uid,
        router,
        upstream,
        metrics,
        dual_write,
        max_request_body_bytes,
        retry_max,
        retry_backoff_ms,
        auth,
        session_extract: common::SessionExtractConfig::from_env(),
    };

    // Routes that require auth (inference endpoints)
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
        .route(
            "/internal/pd/select-decode",
            post(internal_pd_select_decode),
        )
        .layer(middleware::from_fn_with_state(
            st.clone(),
            common::auth::auth_middleware::<AppState>,
        ));

    // Routes that do NOT require auth (health/metrics)
    let public_routes = Router::new()
        .route("/healthz", get(healthz))
        .route("/health", get(healthz))
        .route("/metrics", get(metrics_handler));

    let app = public_routes
        .merge(authed_routes)
        .layer(middleware::from_fn_with_state(st.clone(), track_requests))
        .layer(middleware::from_fn(
            common::telemetry::trace_context_middleware,
        ))
        .with_state(st);

    let listener = tokio::net::TcpListener::bind(&args.listen_addr).await?;
    axum::serve(listener, app).await?;
    Ok(())
}
