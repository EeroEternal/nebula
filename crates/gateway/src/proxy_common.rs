//! Shared Gateway→Router admission, header injection, and POST helpers.

use axum::{
    body::Body,
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
};
use bytes::Bytes;
use common::{
    build_gateway_execution_context, inject_execution_context, parse_and_sanitize_inference_hint,
    peek_json_model_field, reqwest_error_kind, sign_trusted_tenant_header, Tenant, TenantDenyCode,
    UpstreamError, UpstreamRequest, UpstreamResponse, ENV_TRUSTED_PROXY_SECRET,
    HEADER_HINT_TRUSTED, HEADER_INFERENCE_HINT, HEADER_TENANT_ID, HEADER_TENANT_SIG,
};
use meta::MetaStore;
use serde_json::Value;

use crate::auth::AuthContext;
use crate::interface::{maybe_normalize_router_error, upstream_transport_error};
use crate::state::AppState;

pub struct PreparedUpstream {
    #[allow(dead_code)] // retained for downstream adapters that inspect the upstream model
    pub model: Option<String>,
    pub request_id: String,
    pub headers: reqwest::header::HeaderMap,
    /// Execution context built from auth + headers; used by embedded routing.
    pub ctx: common::ExecutionContext,
    pub root_session_id: Option<String>,
    /// Held for the request lifetime when multi-tenant admission is active.
    pub _conc_guard: Option<common::admission::ConcurrencyGuard>,
    /// Populated by embedded router with `(model_uid, replica_id)` so response
    /// handlers can anchor Coding Agent `Tool-Pause` leases on `tool_calls`.
    pub routed_endpoint: std::sync::Arc<std::sync::Mutex<Option<(String, u32)>>>,
}

pub async fn prepare_upstream(
    st: &AppState,
    auth: &AuthContext,
    headers: &HeaderMap,
    body_bytes: &[u8],
    original_payload: Option<&Value>,
    previous_session: Option<String>,
) -> Result<PreparedUpstream, Response> {
    let model = peek_json_model_field(body_bytes);
    if headers.contains_key(HEADER_INFERENCE_HINT) {
        st.metrics
            .hint_received_total
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    let mut ctx = build_gateway_execution_context(headers, auth.tenant_id.as_deref(), None);
    if st.auth.env.multi_tenant {
        match ctx.tenant_id.as_deref() {
            None => {
                st.metrics.record_tenant_deny("tenant_identity_missing");
                return Err(common::auth::tenant_denied(
                    "tenant_identity_missing",
                    "multi-tenant mode requires an authenticated tenant identity",
                ));
            }
            Some(tid) if !common::is_valid_trusted_tenant_id(tid) => {
                st.metrics.record_tenant_deny("tenant_identity_invalid");
                return Err(common::auth::tenant_denied(
                    "tenant_identity_invalid",
                    "authenticated tenant identity is invalid",
                ));
            }
            Some(_) => {}
        }
    }
    if ctx.session_id.is_some() {
        st.metrics
            .record_session_extracted(common::SessionIdSource::PrimaryHeader);
    } else if st.session_extract.is_fallback_enabled() {
        if let Some((sid, src)) =
            common::extract_session_id_with_config(headers, Some(body_bytes), &st.session_extract)
        {
            ctx.session_id = Some(sid);
            st.metrics.record_session_extracted(src);
        }
    }

    if ctx.session_id.is_none() && st.session_extract.is_fallback_enabled() {
        if let Some(sid) = original_payload
            .and_then(|orig| common::extract_session_id_from_json(orig, &st.session_extract))
        {
            ctx.session_id = Some(sid);
            st.metrics
                .record_session_extracted(common::SessionIdSource::BodyField);
        }
    }
    ctx.session_id = ctx.session_id.or(previous_session);

    let _conc_guard = if st.auth.env.multi_tenant {
        if let Some(ref tenant_id) = ctx.tenant_id {
            // Read tenant from in-memory reactive snapshot (Rule #8: hot path reads /endpoints/ only).
            // Once synced, `None` is authoritative (zero MetaStore I/O on nonexistent tenants).
            // Only fall back to MetaStore during cold boot before the initial snapshot completes,
            // and never write back into `meta_snapshot` (single-writer: `gateway_tenants_sync_loop`).
            // Acquire `synced` BEFORE reading the snapshot so that `synced == true`
            // strictly happens-after `replace_all_tenants` populated the map (no TOCTOU miss).
            let tenants_synced = st.meta_snapshot.is_tenants_synced();
            let tenant = match st.meta_snapshot.get_tenant(tenant_id).await {
                Some(t) => Some(t),
                None if tenants_synced => None,
                None => {
                    let mut attempts = 0;
                    let tenant_result = loop {
                        attempts += 1;
                        match load_tenant(&*st.store, tenant_id).await {
                            Ok(v) => break Ok(v),
                            Err(e) if attempts < 2 => {
                                tracing::warn!(error=%e, tenant_id=%tenant_id, attempts, "tenant lookup fallback failed; retrying");
                                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                            }
                            Err(e) => break Err(e),
                        }
                    };
                    match tenant_result {
                        Ok(t) => t,
                        Err(e) => {
                            st.metrics
                                .tenant_lookup_failed_total
                                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            match st.tenant_admission.degrade_policy() {
                                common::admission::DegradePolicy::FailClosed => {
                                    tracing::warn!(
                                        error=%e,
                                        tenant_id=%tenant_id,
                                        attempts,
                                        "tenant lookup failed before initial sync; denying per fail_closed policy"
                                    );
                                    let code = TenantDenyCode::QuotaUnavailable;
                                    st.metrics.record_tenant_deny(code.as_str());
                                    return Err(deny_response(code));
                                }
                                common::admission::DegradePolicy::FailOpen => {
                                    tracing::warn!(
                                        error=%e,
                                        tenant_id=%tenant_id,
                                        attempts,
                                        "tenant lookup failed before initial sync; serving without quota per fail_open policy (counted)"
                                    );
                                    None
                                }
                            }
                        }
                    }
                }
            };

            if let Some(tenant) = tenant {
                if ctx.pinned_replica_id.is_some() {
                    if let Err(code) = st.tenant_admission.try_admit_pin(&tenant).await {
                        st.metrics.record_tenant_deny(code.as_str());
                        return Err(deny_response(code));
                    }
                }
                let est = ctx.budget_tokens.unwrap_or(0);
                match st
                    .tenant_admission
                    .try_admit(&tenant, model.as_deref(), est)
                    .await
                {
                    Ok(g) => Some(g),
                    Err(code) => {
                        st.metrics.record_tenant_deny(code.as_str());
                        return Err(deny_response(code));
                    }
                }
            } else {
                None
            }
        } else {
            None
        }
    } else {
        None
    };

    let hint_trusted = matches!(
        auth.role,
        common::auth::Role::Operator | common::auth::Role::Admin
    );
    let mut outbound = headers.clone();
    if let Some(raw_hint) = headers
        .get(HEADER_INFERENCE_HINT)
        .and_then(|v| v.to_str().ok())
    {
        if parse_and_sanitize_inference_hint(raw_hint).is_some() {
            if hint_trusted {
                st.metrics
                    .hint_forwarded_total
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            } else {
                st.metrics
                    .hint_untrusted_total
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        } else {
            st.metrics
                .hint_rejected_total
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
    sanitize_outbound_trust_boundary(&mut outbound, &mut ctx, hint_trusted);

    if let Some(ref model) = model {
        if let Ok(v) = HeaderValue::from_str(model) {
            outbound.insert(HeaderName::from_static(common::HEADER_NEBULA_MODEL), v);
        }
    }
    inject_execution_context(&mut outbound, &ctx);
    let proxy_secret = std::env::var(ENV_TRUSTED_PROXY_SECRET).ok();
    if let Err(resp) = inject_trusted_tenant_signature(
        &mut outbound,
        ctx.tenant_id.as_deref(),
        proxy_secret.as_deref(),
    ) {
        st.metrics.record_tenant_deny("tenant_identity_invalid");
        return Err(*resp);
    }
    common::telemetry::inject_trace_context(&mut outbound);
    let req_headers = to_reqwest_headers(&outbound);

    let root_session_id = ctx.session_id.clone();
    Ok(PreparedUpstream {
        root_session_id,
        model,
        request_id: ctx.request_id.clone(),
        headers: req_headers,
        ctx,
        _conc_guard,
        routed_endpoint: std::sync::Arc::new(std::sync::Mutex::new(None)),
    })
}

pub async fn prepare_upstream_from_json(
    st: &AppState,
    auth: &AuthContext,
    headers: &HeaderMap,
    chat_body: &Value,
    original_payload: Option<&Value>,
    previous_session: Option<String>,
) -> Result<PreparedUpstream, Response> {
    let bytes = serde_json::to_vec(chat_body).unwrap_or_default();
    prepare_upstream(
        st,
        auth,
        headers,
        &bytes,
        original_payload,
        previous_session,
    )
    .await
}

pub async fn post_router_path(
    st: &AppState,
    url: &str,
    headers: reqwest::header::HeaderMap,
    body: Bytes,
) -> Result<reqwest::Response, Response> {
    match st.http.post(url).headers(headers).body(body).send().await {
        Ok(r) => Ok(r),
        Err(e) => {
            let kind = reqwest_error_kind(&e);
            st.metrics.record_upstream_error(kind);
            tracing::error!(error=%e, "upstream request failed");
            Err(upstream_transport_error(
                kind,
                format!("upstream request failed: {kind}"),
            ))
        }
    }
}

pub async fn post_router_chat(
    st: &AppState,
    prepared: &PreparedUpstream,
    chat_body: &Value,
) -> Result<(UpstreamResponse, Option<Bytes>), Response> {
    let body = Bytes::from(serde_json::to_vec(chat_body).unwrap_or_default());
    if st.router.is_some() {
        return forward_embedded(
            st,
            prepared,
            reqwest::Method::POST,
            "/v1/chat/completions",
            "",
            &body,
        )
        .await;
    }
    let url = format!(
        "{}/v1/chat/completions",
        st.router_base_url.trim_end_matches('/')
    );
    let mut req_headers = prepared.headers.clone();
    req_headers.insert(
        reqwest::header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    let resp = post_router_path(st, &url, req_headers, body).await?;
    // The Gateway → Router hop is Nebula-internal and stays on `reqwest`; adapt it to
    // the one response type the handlers see.
    Ok((UpstreamResponse::from_reqwest(resp), None))
}

pub async fn load_tenant(store: &dyn MetaStore, tenant_id: &str) -> anyhow::Result<Option<Tenant>> {
    match store.get(&format!("/tenants/{tenant_id}")).await? {
        Some((data, _)) => Ok(serde_json::from_slice(&data).ok()),
        None => Ok(None),
    }
}

pub fn deny_response(code: TenantDenyCode) -> Response {
    let mut resp = common::auth::tenant_denied(code.as_str(), code.message());
    if let Ok(v) = HeaderValue::from_str(code.as_str()) {
        resp.headers_mut()
            .insert(HeaderName::from_static("x-nebula-deny-code"), v);
    }
    resp
}

/// 429 for engine-queue admission denials (`queue_full` / `tenant_queue_full` /
/// `queue_timeout`), with `Retry-After` and a stable deny code.
pub fn queue_deny_response(deny: common::queue::QueueDeny) -> Response {
    let mut resp = (
        axum::http::StatusCode::TOO_MANY_REQUESTS,
        axum::Json(serde_json::json!({
            "error": { "code": deny.code(), "message": "engine queue full; retry later" }
        })),
    )
        .into_response();
    resp.headers_mut().insert(
        HeaderName::from_static("retry-after"),
        HeaderValue::from_static("1"),
    );
    if let Ok(v) = HeaderValue::from_str(deny.code()) {
        resp.headers_mut()
            .insert(HeaderName::from_static("x-nebula-deny-code"), v);
    }
    resp
}

pub fn to_reqwest_headers(headers: &HeaderMap) -> reqwest::header::HeaderMap {
    let mut out = reqwest::header::HeaderMap::new();
    for (k, v) in headers.iter() {
        if k.as_str().eq_ignore_ascii_case("host")
            || k.as_str().eq_ignore_ascii_case("content-length")
        {
            continue;
        }
        out.insert(k.clone(), v.clone());
    }
    out
}

pub fn append_headers(src: &reqwest::header::HeaderMap, dst: &mut Response) {
    for (k, v) in src.iter() {
        if let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(k.as_str().as_bytes()),
            HeaderValue::from_bytes(v.as_bytes()),
        ) {
            dst.headers_mut().insert(name, value);
        }
    }
}

/// Forward a non-SSE or SSE upstream response to the client (shared by proxy_post).
#[allow(clippy::too_many_arguments)]
pub async fn forward_upstream_response(
    st: &AppState,
    resp: UpstreamResponse,
    request_id: Option<&str>,
    req_start: Option<std::time::Instant>,
    permit: Option<common::queue::EnginePermit>,
    queue_wait_ms: u64,
    upstream_ttft_ms: u64,
    tenant_id: Option<&str>,
    session_id: Option<&str>,
    routed_endpoint: Option<(String, u32)>,
    // Embedded mode: the first chunk was already read (and TTFT accounted for) by
    // `forward_embedded`, so the status was committed only after a byte arrived.
    prefetched_first: Option<Bytes>,
    // Cluster tenant-quota guard (issue #68): held for the whole streamed body so
    // a concurrency slot is released when the request really ends.
    conc_guard: Option<common::admission::ConcurrencyGuard>,
) -> Response {
    use std::convert::Infallible;
    use tokio::sync::mpsc;
    use tokio_stream::{wrappers::ReceiverStream, StreamExt};

    let status = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let is_sse = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.contains("text/event-stream"))
        .unwrap_or(false);
    let resp_headers = resp.headers().clone();

    if is_sse {
        let first_already_seen = prefetched_first.is_some();
        let initial_ttft = if let (Some(_head), Some(req_t0), Some((ref m, _))) = (
            prefetched_first.as_ref(),
            req_start,
            routed_endpoint.as_ref(),
        ) {
            // The byte that let us commit 200 arrived here; TTFT is measured once.
            let ttft = req_t0.elapsed().as_secs_f64();
            st.metrics.observe_ttft(m, ttft);
            Some(ttft)
        } else {
            None
        };
        let mut upstream: std::pin::Pin<
            Box<dyn futures_util::Stream<Item = Result<Bytes, UpstreamError>> + Send>,
        > = match prefetched_first {
            Some(head) => Box::pin(resp.bytes_stream().prepend(head)),
            None => Box::pin(resp.bytes_stream()),
        };
        let stream_idle = common::stream_idle_timeout();
        let mut chunk_deadline =
            common::ChunkDeadline::new(common::first_byte_timeout(), stream_idle);
        let (tx, rx) = mpsc::channel::<Result<Bytes, Infallible>>(64);
        let metrics = st.metrics.clone();
        let routed_for_stream = routed_endpoint.clone();
        let stage_timing = st.stage_timing;
        let t_upstream = std::time::Instant::now();
        let request_id_owned = request_id.map(|s| s.to_string());
        tokio::spawn(async move {
            // Engine queue permit is held for the whole streamed response.
            let _permit = permit;
            let _conc_guard = conc_guard;
            let mut first = !first_already_seen;
            let mut observed_ttft = initial_ttft;
            let mut aborted = false;
            let mut decode_tracker = router::SseDecodeTracker::default();
            loop {
                tokio::select! {
                    biased;
                    _ = tx.closed() => {
                        aborted = true;
                        metrics
                            .requests_aborted_total
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        tracing::info!("gateway SSE aborted: client disconnected");
                        break;
                    }
                    item = tokio::time::timeout(chunk_deadline.next_deadline().0, upstream.next()) => {
                        match item {
                            Ok(Some(Ok(b))) => {
                                if first {
                                    first = false;
                                    if let (Some(req_t0), Some((ref m, _))) =
                                        (req_start, routed_for_stream.as_ref())
                                    {
                                        let ttft = req_t0.elapsed().as_secs_f64();
                                        observed_ttft = Some(ttft);
                                        metrics.observe_ttft(m, ttft);
                                    }
                                    if stage_timing {
                                        tracing::info!(
                                            target: "gateway_stage",
                                            request_id = %request_id_owned.as_deref().unwrap_or(""),
                                            upstream_hdr_to_first_chunk_us = t_upstream.elapsed().as_micros() as u64,
                                            recv_to_first_chunk_us = req_start.map(|t| t.elapsed().as_micros() as u64).unwrap_or(0),
                                            "stage timing (first chunk)"
                                        );
                                    }
                                }
                                if let Some(gap) = decode_tracker.feed(&b) {
                                    if let Some((ref m, _)) = routed_for_stream {
                                        metrics.observe_sse_chunk_gap(m, gap);
                                    }
                                }
                                if tx.send(Ok(b)).await.is_err() {
                                    aborted = true;
                                    metrics
                                        .requests_aborted_total
                                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                    tracing::info!("gateway SSE aborted: client dropped body");
                                    break;
                                }
                            }
                            Ok(Some(Err(e))) => {
                                metrics
                                    .upstream_stream_error_total
                                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                tracing::warn!(
                                    first,
                                    error = %e,
                                    "gateway upstream stream error; ending stream early"
                                );
                                let _ = tx
                                    .send(Ok(router::sse_error_frame(
                                        "upstream_stream_error",
                                        "upstream stream failed before completion",
                                    )))
                                    .await;
                                aborted = true;
                                break;
                            }
                            Ok(None) => break,
                            Err(_) => {
                                metrics
                                    .requests_aborted_total
                                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                tracing::warn!(
                                    first,
                                    idle_ms = stream_idle.as_millis() as u64,
                                    "gateway upstream SSE deadline exceeded; ending stream"
                                );
                                let _ = tx
                                    .send(Ok(router::sse_error_frame(
                                        "upstream_stream_timeout",
                                        "upstream stream stalled past the deadline",
                                    )))
                                    .await;
                                aborted = true;
                                break;
                            }
                        }
                    }
                }
            }
            if let Some((ref m, _)) = routed_for_stream {
                let transport_ok = !aborted && status.is_success();
                let completed_ok = transport_ok
                    && decode_tracker.stream_completed()
                    && !decode_tracker.stream_aborted();
                let e2el = req_start.map(|req_t0| req_t0.elapsed().as_secs_f64());
                let tpot = if completed_ok {
                    if let Some(secs) = e2el {
                        metrics.observe_e2e_latency(m, secs);
                    }
                    let t = decode_tracker.finish_tpot();
                    if let Some(tpot_val) = t {
                        metrics.observe_tpot(m, tpot_val);
                    }
                    t
                } else {
                    None
                };
                metrics.record_goodput_observation(
                    m,
                    crate::metrics::GoodputObservation::from_sse_tracker(
                        &decode_tracker,
                        transport_ok,
                        observed_ttft,
                        tpot,
                        e2el,
                    ),
                );
            }
        });

        let stream = ReceiverStream::new(rx);
        let mut out = Response::builder()
            .status(status)
            .header("content-type", "text/event-stream")
            .body(Body::from_stream(stream))
            .unwrap_or_else(|_| Response::new(Body::empty()));
        append_headers(&resp_headers, &mut out);
        inject_nebula_echo_headers(&mut out, request_id);
        inject_ttft_split(&mut out, queue_wait_ms, upstream_ttft_ms);
        return out;
    }

    let _conc_guard = conc_guard;
    let (bytes, body_ok) =
        match tokio::time::timeout(common::stream_idle_timeout(), resp.bytes()).await {
            Ok(Ok(bytes)) => (bytes, true),
            Ok(Err(e)) => {
                tracing::warn!(error=%e, "failed to read upstream response body");
                (Bytes::new(), false)
            }
            Err(_) => {
                tracing::warn!("upstream body idle timeout; returning empty body");
                (Bytes::new(), false)
            }
        };
    if let Some((ref m, _)) = routed_endpoint {
        let elapsed = req_start.map(|req_t0| req_t0.elapsed().as_secs_f64());
        if let Some(secs) = elapsed {
            st.metrics.observe_e2e_latency(m, secs);
        }
        let output_tokens = extract_non_streaming_output_tokens(&bytes);
        st.metrics.record_goodput_observation(
            m,
            crate::metrics::GoodputObservation {
                completed_ok: body_ok && status.is_success(),
                mode: crate::metrics::RequestTimingMode::NonStreaming,
                ttft_secs: None,
                tpot_secs: None,
                e2el_secs: elapsed,
                p99_sse_gap_secs: None,
                max_sse_gap_secs: None,
                sse_chunk_count: 0,
                output_tokens,
            },
        );
    }
    let _ = (tenant_id, session_id);
    if let Some(normalized) = maybe_normalize_router_error(status, &bytes) {
        return normalized;
    }
    let mut out = Response::builder()
        .status(status)
        .body(Body::from(bytes))
        .unwrap_or_else(|_| Response::new(Body::empty()));
    append_headers(&resp_headers, &mut out);
    inject_nebula_echo_headers(&mut out, request_id);
    inject_ttft_split(&mut out, queue_wait_ms, upstream_ttft_ms);
    out
}

fn extract_non_streaming_output_tokens(body: &[u8]) -> Option<u64> {
    let val = serde_json::from_slice::<Value>(body).ok()?;
    val.get("usage")
        .and_then(|u| {
            u.get("completion_tokens")
                .or_else(|| u.get("output_tokens"))
        })
        .and_then(|v| v.as_u64())
}

fn inject_nebula_echo_headers(out: &mut Response, request_id: Option<&str>) {
    use axum::http::{HeaderName, HeaderValue};
    use common::HEADER_REQUEST_ID;

    if let Some(rid) = request_id {
        if let Ok(v) = HeaderValue::from_str(rid) {
            out.headers_mut()
                .insert(HeaderName::from_static(HEADER_REQUEST_ID), v);
        }
    }
}

/// Split client TTFT into queue wait and upstream first-byte time, so load
/// tests do not read queue-induced delay as the gateway/model being slow.
fn inject_ttft_split(out: &mut Response, queue_wait_ms: u64, upstream_ttft_ms: u64) {
    use axum::http::{HeaderName, HeaderValue};
    if let Ok(v) = HeaderValue::from_str(&queue_wait_ms.to_string()) {
        out.headers_mut()
            .insert(HeaderName::from_static("x-nebula-queue-wait-ms"), v);
    }
    if let Ok(v) = HeaderValue::from_str(&upstream_ttft_ms.to_string()) {
        out.headers_mut()
            .insert(HeaderName::from_static("x-nebula-upstream-ttft-ms"), v);
    }
}

/// Embedded-router forwarding.
///
/// Selects an engine in-process and sends the request straight to it, retrying
/// on 5xx / transport error by excluding the failed endpoint — parity with the
/// standalone `nebula-router` proxy loop. Only called when `AppState.router` is
/// set (`NEBULA_ROUTER_MODE=embedded`).
pub async fn forward_embedded(
    st: &AppState,
    prepared: &PreparedUpstream,
    method: reqwest::Method,
    uri_path: &str,
    uri_query: &str,
    body_bytes: &[u8],
) -> Result<(UpstreamResponse, Option<Bytes>), Response> {
    let Some(router) = st.router.as_ref() else {
        return Err((
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "embedded router not configured",
        )
            .into_response());
    };

    let raw_model = prepared.model.clone().unwrap_or_default();
    let model_uid = router.resolve_model(&raw_model);
    let engine_model = router
        .get_engine_model_name(&model_uid)
        .unwrap_or_else(|| raw_model.clone());
    let body = common::rewrite_json_model_field(body_bytes, &engine_model)
        .map(Bytes::from)
        .unwrap_or_else(|| Bytes::copy_from_slice(body_bytes));
    let plan_version = router.plan_version_for(&model_uid).filter(|&v| v > 0);

    let prefix_seed = router.extract_prefix_seed(body_bytes, prepared.ctx.tenant_id.as_deref());

    let max_attempts = st.retry_max.saturating_add(1).max(1);
    let mut attempt: u32 = 0;
    let mut excluded: Option<(String, u32)> = None;
    let first_byte_budget = common::first_byte_timeout();
    let commit_deadline = std::time::Instant::now() + common::first_byte_total_budget();
    let mut retried_before_first_byte = 0u32;

    loop {
        let routed = match (plan_version, excluded.as_ref()) {
            (Some(pv), Some((m, r))) => router.route_with_plan_version_excluding(
                &prepared.ctx,
                &model_uid,
                pv,
                (m.as_str(), *r),
                prefix_seed,
            ),
            (Some(pv), None) => {
                router.route_with_plan_version(&prepared.ctx, &model_uid, pv, prefix_seed)
            }
            (None, Some((m, r))) => {
                router.route_excluding(&prepared.ctx, &model_uid, (m.as_str(), *r), prefix_seed)
            }
            (None, None) => router.route(&prepared.ctx, &model_uid, prefix_seed),
        };
        let ep = match routed {
            Ok(ep) => ep,
            Err(router::RouteError::Overloaded) => {
                return Err((
                    axum::http::StatusCode::TOO_MANY_REQUESTS,
                    format!("all endpoints overloaded for model '{model_uid}'"),
                )
                    .into_response());
            }
            Err(_) => {
                return Err((
                    axum::http::StatusCode::SERVICE_UNAVAILABLE,
                    format!("no ready endpoint for model '{model_uid}'"),
                )
                    .into_response());
            }
        };
        let Some(base) = ep.base_url.as_deref().map(|b| b.trim_end_matches('/')) else {
            return Err((
                axum::http::StatusCode::SERVICE_UNAVAILABLE,
                "endpoint missing base_url",
            )
                .into_response());
        };

        let url = format!("{base}{uri_path}{uri_query}");
        let mut req_headers = prepared.headers.clone();
        req_headers.insert(
            reqwest::header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        if ep.node_id == common::endpoint::ATTACHED_XENGINE_NODE {
            req_headers.remove(reqwest::header::AUTHORIZATION);
            req_headers.remove(reqwest::header::COOKIE);
            req_headers.remove("x-api-key");
        } else {
            req_headers.insert(common::HEADER_INTERNAL_AUTH, HeaderValue::from_static("1"));
        }
        common::telemetry::inject_trace_context(&mut req_headers);

        let upstream_request = UpstreamRequest {
            method: method.clone(),
            url,
            headers: req_headers,
            body: Some(body.clone()),
        };
        let _inflight_guard = router.track_inflight(&ep.model_uid, ep.replica_id);
        match st.upstream.execute(upstream_request).await {
            Ok(mut resp) => {
                if resp.status().is_server_error() {
                    router.record_endpoint_failure(&ep.model_uid, ep.replica_id);
                    st.metrics.record_upstream_error("upstream_5xx");
                    if attempt + 1 < max_attempts {
                        attempt += 1;
                        excluded = Some((ep.model_uid.clone(), ep.replica_id));
                        st.metrics
                            .retry_total
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        tokio::time::sleep(std::time::Duration::from_millis(st.retry_backoff_ms))
                            .await;
                        continue;
                    }
                    *prepared
                        .routed_endpoint
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) =
                        Some((ep.model_uid.clone(), ep.replica_id));
                    return Ok((resp, None));
                }

                let is_sse = resp
                    .headers()
                    .get(reqwest::header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .map(|v| v.contains("text/event-stream"))
                    .unwrap_or(false);
                let mut prefetched = None;
                if is_sse {
                    let remaining =
                        commit_deadline.saturating_duration_since(std::time::Instant::now());
                    let budget = match first_byte_budget {
                        Some(b) => b.min(remaining),
                        None => remaining,
                    };
                    let head = if budget.is_zero() {
                        None
                    } else {
                        router::first_byte::first_chunk_of(&mut resp, budget).await
                    };
                    match head {
                        Some(head) => {
                            if retried_before_first_byte > 0 {
                                st.metrics
                                    .first_byte_retry_total
                                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                st.metrics
                                    .retry_success_total
                                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            }
                            prefetched = Some(head);
                        }
                        None => {
                            router.record_endpoint_failure(&ep.model_uid, ep.replica_id);
                            st.metrics.record_upstream_error("first_byte_timeout");
                            let budget_left = std::time::Instant::now() < commit_deadline;
                            if attempt + 1 < max_attempts && budget_left {
                                attempt += 1;
                                retried_before_first_byte += 1;
                                excluded = Some((ep.model_uid.clone(), ep.replica_id));
                                st.metrics
                                    .retry_total
                                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                tracing::warn!(
                                    model_uid = %ep.model_uid,
                                    replica_id = ep.replica_id,
                                    attempt,
                                    "no first byte before the deadline; retrying another replica"
                                );
                                tokio::time::sleep(std::time::Duration::from_millis(
                                    st.retry_backoff_ms,
                                ))
                                .await;
                                continue;
                            }
                            tracing::error!(
                                model_uid = %model_uid,
                                attempt,
                                "no replica produced a first byte within the budget"
                            );
                            return Err((
                                StatusCode::SERVICE_UNAVAILABLE,
                                [(reqwest::header::RETRY_AFTER.as_str(), "1")],
                                "upstream produced no first byte",
                            )
                                .into_response());
                        }
                    }
                }

                router.record_endpoint_success(&ep.model_uid, ep.replica_id);
                if attempt > 0 && prefetched.is_none() {
                    st.metrics
                        .retry_success_total
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                *prepared
                    .routed_endpoint
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) =
                    Some((ep.model_uid.clone(), ep.replica_id));
                return Ok((resp, prefetched));
            }
            Err(e) => {
                if e.is_caller_fault() {
                    // Our own request was unbuildable: retrying another replica would
                    // fail identically, and the replica is healthy.
                    tracing::error!(error = %e, model_uid = %ep.model_uid, "upstream request rejected by our transport");
                    return Err(crate::interface::openai_error_response(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "internal_error",
                        "upstream_request_invalid",
                        "upstream request could not be built",
                    ));
                }
                router.record_endpoint_failure(&ep.model_uid, ep.replica_id);
                let kind = e.label();
                st.metrics.record_upstream_error(kind);
                if attempt + 1 < max_attempts {
                    attempt += 1;
                    excluded = Some((ep.model_uid.clone(), ep.replica_id));
                    st.metrics
                        .retry_total
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    tokio::time::sleep(std::time::Duration::from_millis(st.retry_backoff_ms)).await;
                    continue;
                }
                return Err(upstream_transport_error(
                    kind,
                    format!("upstream request failed: {kind}"),
                ));
            }
        }
    }
}

/// Enforce Gateway trust boundary on outbound headers and ExecutionContext:
/// - Always strip client-supplied `x-nebula-internal-auth`, `x-nebula-tenant-id`, and `x-nebula-tenant-sig`
/// - Override `ctx.hint_trusted` with the authenticated `hint_trusted` role decision
/// - Strip untrusted `x-nebula-inference-hint` and `x-nebula-priority` when `!hint_trusted`
fn sanitize_outbound_trust_boundary(
    outbound: &mut HeaderMap,
    ctx: &mut common::ExecutionContext,
    hint_trusted: bool,
) {
    outbound.remove(HeaderName::from_static(common::HEADER_INTERNAL_AUTH));
    outbound.remove(HeaderName::from_static(HEADER_TENANT_ID));
    outbound.remove(HeaderName::from_static(HEADER_TENANT_SIG));
    ctx.hint_trusted = hint_trusted;
    if !hint_trusted {
        ctx.inference_hint = None;
        ctx.priority = None;
        outbound.remove(HeaderName::from_static(HEADER_INFERENCE_HINT));
        outbound.remove(HeaderName::from_static(common::HEADER_PRIORITY));
    } else if ctx.inference_hint.is_none() {
        outbound.remove(HeaderName::from_static(HEADER_INFERENCE_HINT));
    }
    outbound.insert(
        HeaderName::from_static(HEADER_HINT_TRUSTED),
        HeaderValue::from_static(if hint_trusted { "1" } else { "0" }),
    );
}

fn inject_trusted_tenant_signature(
    outbound: &mut HeaderMap,
    tenant_id: Option<&str>,
    proxy_secret: Option<&str>,
) -> Result<(), Box<Response>> {
    outbound.remove(HeaderName::from_static(HEADER_TENANT_SIG));
    let Some(secret) = proxy_secret.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(());
    };
    let Some(tenant) = tenant_id else {
        return Ok(());
    };
    let sig = sign_trusted_tenant_header(secret.as_bytes(), tenant).ok_or_else(|| {
        Box::new(common::auth::tenant_denied(
            "tenant_identity_invalid",
            "authenticated tenant identity cannot be signed for trusted proxy forwarding",
        ))
    })?;
    let val = HeaderValue::from_str(&sig).map_err(|_| {
        Box::new(common::auth::tenant_denied(
            "tenant_identity_invalid",
            "failed to encode trusted tenant signature header",
        ))
    })?;
    outbound.insert(HeaderName::from_static(HEADER_TENANT_SIG), val);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trust_boundary_strips_spoofed_headers_for_untrusted_role() {
        let mut inbound = HeaderMap::new();
        inbound.insert(HEADER_HINT_TRUSTED, HeaderValue::from_static("1"));
        inbound.insert(
            HEADER_INFERENCE_HINT,
            HeaderValue::from_static(r#"{"prefer_prefix_key":"shared-v1"}"#),
        );
        inbound.insert(common::HEADER_PRIORITY, HeaderValue::from_static("99"));
        inbound.insert(
            common::HEADER_INTERNAL_AUTH,
            HeaderValue::from_static("forged-secret"),
        );

        let mut ctx = build_gateway_execution_context(&inbound, Some("tenant-a"), None);
        let mut outbound = inbound.clone();
        sanitize_outbound_trust_boundary(&mut outbound, &mut ctx, false);
        inject_execution_context(&mut outbound, &ctx);

        assert!(!ctx.hint_trusted);
        assert!(ctx.inference_hint.is_none());
        assert!(ctx.priority.is_none());
        assert_eq!(
            outbound
                .get(HEADER_HINT_TRUSTED)
                .and_then(|v| v.to_str().ok()),
            Some("0")
        );
        assert!(outbound.get(HEADER_INFERENCE_HINT).is_none());
        assert!(outbound.get(common::HEADER_PRIORITY).is_none());
        assert!(outbound.get(common::HEADER_INTERNAL_AUTH).is_none());
    }

    #[test]
    fn trust_boundary_preserves_hint_and_priority_for_trusted_role_but_strips_internal_auth() {
        let mut inbound = HeaderMap::new();
        inbound.insert(HEADER_HINT_TRUSTED, HeaderValue::from_static("0"));
        inbound.insert(
            HEADER_INFERENCE_HINT,
            HeaderValue::from_static(r#"{"prefer_prefix_key":"shared-v1"}"#),
        );
        inbound.insert(common::HEADER_PRIORITY, HeaderValue::from_static("5"));
        inbound.insert(
            common::HEADER_INTERNAL_AUTH,
            HeaderValue::from_static("forged-secret"),
        );

        let mut ctx = build_gateway_execution_context(&inbound, Some("tenant-a"), None);
        let mut outbound = inbound.clone();
        sanitize_outbound_trust_boundary(&mut outbound, &mut ctx, true);
        inject_execution_context(&mut outbound, &ctx);

        assert!(ctx.hint_trusted);
        assert!(ctx.inference_hint.is_some());
        assert_eq!(ctx.priority, Some(5));
        assert_eq!(
            outbound
                .get(HEADER_HINT_TRUSTED)
                .and_then(|v| v.to_str().ok()),
            Some("1")
        );
        assert!(outbound.get(HEADER_INFERENCE_HINT).is_some());
        assert_eq!(
            outbound
                .get(common::HEADER_PRIORITY)
                .and_then(|v| v.to_str().ok()),
            Some("5")
        );
        assert!(outbound.get(common::HEADER_INTERNAL_AUTH).is_none());
    }

    #[tokio::test]
    async fn gateway_embedded_shadow_routing_and_non_streaming_goodput_semantics() {
        use axum::{routing::post, Router as AxumRouter};
        use std::sync::{
            atomic::{AtomicU64, Ordering},
            Arc,
        };

        let hits_a = Arc::new(AtomicU64::new(0));
        let hits_b = Arc::new(AtomicU64::new(0));

        let hits_a_srv = hits_a.clone();
        let listener_a = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_a = listener_a.local_addr().unwrap();
        let srv_a = tokio::spawn(async move {
            let app = AxumRouter::new().route(
                "/v1/chat/completions",
                post(move || {
                    let c = hits_a_srv.clone();
                    async move {
                        c.fetch_add(1, Ordering::Relaxed);
                        axum::Json(serde_json::json!({
                            "id": "gw-a",
                            "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok-a"}}],
                            "usage": {"prompt_tokens": 10, "completion_tokens": 7}
                        }))
                    }
                }),
            );
            axum::serve(listener_a, app).await.unwrap();
        });

        let hits_b_srv = hits_b.clone();
        let listener_b = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_b = listener_b.local_addr().unwrap();
        let srv_b = tokio::spawn(async move {
            let app = AxumRouter::new().route(
                "/v1/chat/completions",
                post(move || {
                    let c = hits_b_srv.clone();
                    async move {
                        c.fetch_add(1, Ordering::Relaxed);
                        axum::Json(serde_json::json!({
                            "id": "gw-b",
                            "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok-b"}}]
                        }))
                    }
                }),
            );
            axum::serve(listener_b, app).await.unwrap();
        });

        let embedded = router::Router::new();
        embedded.set_shadow_workload_routing(true);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        for (rid, addr, pending, queued_prefill) in [
            (0u32, addr_a, 2u64, 240_000u64),
            (1u32, addr_b, 8u64, 4_000u64),
        ] {
            embedded.upsert_endpoint(common::EndpointInfo {
                model_uid: "qwen".into(),
                replica_id: rid,
                plan_version: 1,
                node_id: "node-1".into(),
                endpoint_kind: common::EndpointKind::NativeHttp,
                api_flavor: "openai".into(),
                status: common::EndpointStatus::Ready,
                last_heartbeat_ms: now,
                status_detail: None,
                grpc_target: None,
                base_url: Some(format!("http://{addr}")),
                engine_type: Some("xengine".into()),
                role: common::ReplicaRole::Mixed,
                lifecycle_state: Some(common::EndpointLifecycleState::Ready),
                render_fingerprint: None,
            });
            embedded.upsert_stats(common::EndpointStats {
                model_uid: "qwen".into(),
                replica_id: rid,
                last_updated_ms: now,
                pending_requests: Some(pending),
                load_observation: common::LoadObservation::Fresh,
                waiting_requests: Some(pending),
                running_requests: Some(0),
                kv_cache_usage: Some(0.25),
                workload: Some(common::WorkloadSnapshot {
                    queued_prefill_tokens: Some(queued_prefill),
                    scheduled_decode_kv_tokens: Some(4_096),
                    ..Default::default()
                }),
                ..Default::default()
            });
        }

        let build_state = |slo: crate::metrics::GoodputSloConfig| -> AppState {
            let store = Arc::new(meta::MetaStoreHandle::in_memory());
            let http = reqwest::Client::builder().no_proxy().build().unwrap();
            AppState {
                _noop: Arc::new(()),
                router_base_url: String::new(),
                router: Some(embedded.clone()),
                retry_max: 0,
                retry_backoff_ms: 10,
                stage_timing: false,
                queues: None,
                http: http.clone(),
                upstream: Arc::new(common::ReqwestTransport::new(http)),
                store: store.clone(),
                auth: crate::platform_auth::build_gateway_auth(store),
                metrics: Arc::new(crate::metrics::Metrics::with_goodput_slo(slo)),
                max_request_body_bytes: 1024 * 1024,
                log_path: String::new(),
                audit: None,
                bff_url: String::new(),
                tenant_admission: common::TenantAdmission::new(),
                meta_snapshot: crate::sync::GatewayMetaSnapshot::new(),
                response_state: Arc::new(crate::responses::ResponseStateStore::default()),
                member_registry: None,
                session_extract: common::SessionExtractConfig::default(),
                vllm_compat: crate::vllm_compat::VllmCompatState::default(),
            }
        };

        let body = br#"{"model":"qwen","messages":[{"role":"user","content":"hi"}]}"#;
        let auth = AuthContext {
            tenant_id: None,
            role: common::auth::Role::Viewer,
            principal: "test-user".into(),
        };

        // 1. Streaming-only (or mixed streaming+E2EL) SLOs: non-streaming request MUST report
        //    InsufficientEvidence (NOT Met) and MUST NOT record TTFT, while shadow routing
        //    diverges and primary still hits Replica A.
        let st_stream_only = build_state(crate::metrics::GoodputSloConfig {
            ttft_slo_secs: Some(1.0),
            tpot_slo_secs: Some(0.05),
            e2el_slo_secs: Some(5.0),
            max_sse_gap_p99_secs: Some(0.25),
            max_sse_gap_secs: None,
        });
        let prepared =
            prepare_upstream(&st_stream_only, &auth, &HeaderMap::new(), body, None, None)
                .await
                .unwrap();
        let req_start = std::time::Instant::now();
        let (resp, prefetched) = forward_embedded(
            &st_stream_only,
            &prepared,
            reqwest::Method::POST,
            "/v1/chat/completions",
            "",
            body,
        )
        .await
        .unwrap();
        let routed = prepared.routed_endpoint.lock().unwrap().clone();
        assert_eq!(routed, Some(("qwen".to_string(), 0)));
        let out = forward_upstream_response(
            &st_stream_only,
            resp,
            Some(&prepared.request_id),
            Some(req_start),
            None,
            0,
            0,
            None,
            None,
            routed,
            prefetched,
            None,
        )
        .await;
        assert_eq!(out.status(), StatusCode::OK);
        assert_eq!(hits_a.load(Ordering::Relaxed), 1);
        assert_eq!(hits_b.load(Ordering::Relaxed), 0);
        assert_eq!(embedded.local_inflight("qwen", 0), 0);
        assert_eq!(embedded.workload_shadow_diverged_total(), 1);

        let gw_metrics = crate::metrics::render_metrics(&st_stream_only.metrics);
        let router_metrics = crate::metrics::render_router_metrics(&embedded);
        assert!(router_metrics.contains("nebula_router_workload_shadow_diverged_total 1\n"));
        assert!(gw_metrics.contains(
            "nebula_gateway_goodput_requests_total{model_uid=\"qwen\",outcome=\"insufficient_evidence\"} 1"
        ));
        assert!(gw_metrics.contains(
            "nebula_gateway_goodput_requests_total{model_uid=\"qwen\",outcome=\"met\"} 0"
        ));
        assert!(!gw_metrics.contains("nebula_route_ttft_seconds_count"));

        // 2. With E2EL-only SLO configured: non-streaming request evaluates strictly against
        //    e2el_slo_secs -> Met!
        let st_e2el = build_state(crate::metrics::GoodputSloConfig {
            ttft_slo_secs: None,
            tpot_slo_secs: None,
            e2el_slo_secs: Some(5.0),
            max_sse_gap_p99_secs: None,
            max_sse_gap_secs: None,
        });
        let prepared2 = prepare_upstream(&st_e2el, &auth, &HeaderMap::new(), body, None, None)
            .await
            .unwrap();
        let req_start2 = std::time::Instant::now();
        let (resp2, prefetched2) = forward_embedded(
            &st_e2el,
            &prepared2,
            reqwest::Method::POST,
            "/v1/chat/completions",
            "",
            body,
        )
        .await
        .unwrap();
        let routed2 = prepared2.routed_endpoint.lock().unwrap().clone();
        let out2 = forward_upstream_response(
            &st_e2el,
            resp2,
            Some(&prepared2.request_id),
            Some(req_start2),
            None,
            0,
            0,
            None,
            None,
            routed2,
            prefetched2,
            None,
        )
        .await;
        assert_eq!(out2.status(), StatusCode::OK);
        let gw_metrics2 = crate::metrics::render_metrics(&st_e2el.metrics);
        assert!(gw_metrics2.contains(
            "nebula_gateway_goodput_requests_total{model_uid=\"qwen\",outcome=\"met\"} 1"
        ));
        assert!(gw_metrics2
            .contains("nebula_gateway_goodput_output_tokens_total{model_uid=\"qwen\"} 7"));

        srv_a.abort();
        srv_b.abort();
    }

    #[tokio::test]
    async fn r29_forward_upstream_response_aborted_sse_and_missing_done_classified_as_failed() {
        use axum::{routing::post, Router as AxumRouter};
        use std::sync::Arc;

        let sse_stop_done = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":1}}\n\ndata: [DONE]\n\n";
        let sse_abort_done = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"abort\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":1}}\n\ndata: [DONE]\n\n";
        let sse_error_done = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"error\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":1}}\n\ndata: [DONE]\n\n";
        let sse_cancelled_done = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"cancelled\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":1}}\n\ndata: [DONE]\n\n";
        let sse_stop_no_done = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":1}}\n\n";

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = AxumRouter::new()
            .route(
                "/stop_done",
                post(move || async move {
                    (
                        StatusCode::OK,
                        [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                        sse_stop_done,
                    )
                }),
            )
            .route(
                "/abort_done",
                post(move || async move {
                    (
                        StatusCode::OK,
                        [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                        sse_abort_done,
                    )
                }),
            )
            .route(
                "/error_done",
                post(move || async move {
                    (
                        StatusCode::OK,
                        [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                        sse_error_done,
                    )
                }),
            )
            .route(
                "/cancelled_done",
                post(move || async move {
                    (
                        StatusCode::OK,
                        [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                        sse_cancelled_done,
                    )
                }),
            )
            .route(
                "/stop_no_done",
                post(move || async move {
                    (
                        StatusCode::OK,
                        [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                        sse_stop_no_done,
                    )
                }),
            );
        let srv = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let slo = crate::metrics::GoodputSloConfig {
            ttft_slo_secs: Some(1.0),
            tpot_slo_secs: None,
            e2el_slo_secs: None,
            max_sse_gap_p99_secs: None,
            max_sse_gap_secs: None,
        };

        let run_case = |path: &'static str, expected_met: u64, expected_failed: u64| async move {
            let store = Arc::new(meta::MetaStoreHandle::in_memory());
            let http = reqwest::Client::builder().no_proxy().build().unwrap();
            let st = AppState {
                _noop: Arc::new(()),
                router_base_url: String::new(),
                router: None,
                retry_max: 0,
                retry_backoff_ms: 10,
                stage_timing: false,
                queues: None,
                http: http.clone(),
                upstream: Arc::new(common::ReqwestTransport::new(http.clone())),
                store: store.clone(),
                auth: crate::platform_auth::build_gateway_auth(store),
                metrics: Arc::new(crate::metrics::Metrics::with_goodput_slo(slo)),
                max_request_body_bytes: 1024 * 1024,
                log_path: String::new(),
                audit: None,
                bff_url: String::new(),
                tenant_admission: common::TenantAdmission::new(),
                meta_snapshot: crate::sync::GatewayMetaSnapshot::new(),
                response_state: Arc::new(crate::responses::ResponseStateStore::default()),
                member_registry: None,
                session_extract: common::SessionExtractConfig::default(),
                vllm_compat: crate::vllm_compat::VllmCompatState::default(),
            };

            let req_start = std::time::Instant::now();
            let raw_resp = http
                .post(format!("http://{addr}{path}"))
                .send()
                .await
                .unwrap();
            let upstream_resp = UpstreamResponse::from_reqwest(raw_resp);
            let out = forward_upstream_response(
                &st,
                upstream_resp,
                Some("req-r29"),
                Some(req_start),
                None,
                0,
                0,
                None,
                None,
                Some(("qwen".to_string(), 0)),
                None,
                None,
            )
            .await;
            assert_eq!(out.status(), StatusCode::OK, "path={path}");
            // Drain stream completely; the spawned task records goodput before dropping tx.
            let body = axum::body::to_bytes(out.into_body(), 1024 * 1024)
                .await
                .unwrap();
            assert!(!body.is_empty(), "path={path}");

            let rendered = crate::metrics::render_metrics(&st.metrics);
            assert!(
                rendered.contains(&format!(
                    "nebula_gateway_goodput_requests_total{{model_uid=\"qwen\",outcome=\"met\"}} {expected_met}"
                )),
                "path={path}\n{rendered}"
            );
            assert!(
                rendered.contains(&format!(
                    "nebula_gateway_goodput_requests_total{{model_uid=\"qwen\",outcome=\"failed\"}} {expected_failed}"
                )),
                "path={path}\n{rendered}"
            );
        };

        run_case("/stop_done", 1, 0).await;
        run_case("/abort_done", 0, 1).await;
        run_case("/error_done", 0, 1).await;
        run_case("/cancelled_done", 0, 1).await;
        run_case("/stop_no_done", 0, 1).await;

        srv.abort();
    }

    #[tokio::test]
    async fn multi_tenant_gateway_rejects_missing_identity_and_strips_spoofed_headers() {
        use std::sync::Arc;

        let store = Arc::new(meta::MetaStoreHandle::in_memory());
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let mut auth_cfg = crate::platform_auth::build_gateway_auth(store.clone());
        auth_cfg.env.multi_tenant = true;
        let st = AppState {
            _noop: Arc::new(()),
            router_base_url: String::new(),
            router: None,
            retry_max: 0,
            retry_backoff_ms: 10,
            stage_timing: false,
            queues: None,
            http: http.clone(),
            upstream: Arc::new(common::ReqwestTransport::new(http)),
            store,
            auth: auth_cfg,
            metrics: Arc::new(crate::metrics::Metrics::default()),
            max_request_body_bytes: 1024 * 1024,
            log_path: String::new(),
            audit: None,
            bff_url: String::new(),
            tenant_admission: common::TenantAdmission::new(),
            meta_snapshot: crate::sync::GatewayMetaSnapshot::new(),
            response_state: Arc::new(crate::responses::ResponseStateStore::default()),
            member_registry: None,
            session_extract: common::SessionExtractConfig::default(),
            vllm_compat: crate::vllm_compat::VllmCompatState::default(),
        };

        let mut spoofed = HeaderMap::new();
        spoofed.insert(HEADER_TENANT_ID, HeaderValue::from_static("victim"));
        spoofed.insert(HEADER_TENANT_SIG, HeaderValue::from_static("v1=forged"));
        let unauth_tenant = AuthContext {
            role: common::auth::Role::Viewer,
            tenant_id: None,
            principal: "unbound-token".into(),
        };
        let body = serde_json::json!({"model": "ds41", "messages": []});
        let err = prepare_upstream_from_json(&st, &unauth_tenant, &spoofed, &body, None, None)
            .await
            .err()
            .expect("multi-tenant mode must fail closed when auth.tenant_id is None");
        assert_eq!(err.status(), StatusCode::FORBIDDEN);

        // Oversized or invalid tenant identity must fail closed in multi-tenant mode.
        let oversized = AuthContext {
            role: common::auth::Role::Viewer,
            tenant_id: Some("t".repeat(129)),
            principal: "bad-tenant-token".into(),
        };
        let oversized_err =
            prepare_upstream_from_json(&st, &oversized, &spoofed, &body, None, None)
                .await
                .err()
                .expect("oversized tenant_id must fail closed");
        assert_eq!(oversized_err.status(), StatusCode::FORBIDDEN);

        // Trust boundary strips spoofed headers and signs authenticated tenant_id.
        let mut outbound = spoofed.clone();
        let mut ctx = build_gateway_execution_context(&spoofed, Some("acme"), None);
        sanitize_outbound_trust_boundary(&mut outbound, &mut ctx, false);
        assert!(outbound.get(HEADER_TENANT_ID).is_none());
        assert!(outbound.get(HEADER_TENANT_SIG).is_none());
        inject_execution_context(&mut outbound, &ctx);
        inject_trusted_tenant_signature(
            &mut outbound,
            ctx.tenant_id.as_deref(),
            Some("top-secret-proxy-key"),
        )
        .expect("valid tenant signs cleanly");
        assert_eq!(
            outbound.get(HEADER_TENANT_ID).and_then(|v| v.to_str().ok()),
            Some("acme")
        );
        assert_eq!(
            outbound
                .get(HEADER_TENANT_SIG)
                .and_then(|v| v.to_str().ok()),
            Some("v1=4e80f9c8e5ae9e765ae852fb8a63dc49071c6cc196d38fdc9b3b1857cf3e72a0")
        );

        // Configured secret with unsignable tenant_id fails closed instead of forwarding unsigned.
        let mut bad_out = HeaderMap::new();
        let sign_err = inject_trusted_tenant_signature(
            &mut bad_out,
            Some(&"x".repeat(129)),
            Some("top-secret-proxy-key"),
        )
        .expect_err("unsignable tenant must return 403");
        assert_eq!(sign_err.status(), StatusCode::FORBIDDEN);
        assert!(bad_out.get(HEADER_TENANT_SIG).is_none());

        // Unset secret preserves legacy unsigned behavior.
        let mut no_secret_out = HeaderMap::new();
        inject_trusted_tenant_signature(&mut no_secret_out, Some("acme"), None)
            .expect("unset secret allowed");
        assert!(no_secret_out.get(HEADER_TENANT_SIG).is_none());
    }
}
