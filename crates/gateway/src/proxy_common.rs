//! Shared Gateway→Router admission, header injection, and POST helpers.

use axum::{
    body::Body,
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
};
use bytes::Bytes;
use common::{
    build_execution_context, inject_execution_context, parse_and_sanitize_inference_hint,
    peek_json_model_field, reqwest_error_kind, Tenant, TenantDenyCode, UpstreamError,
    UpstreamRequest, UpstreamResponse, HEADER_HINT_TRUSTED, HEADER_INFERENCE_HINT,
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
    agent_branch: Option<(String, bool)>,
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
    let mut ctx = build_execution_context(headers, auth.tenant_id.as_deref(), None);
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
    common::telemetry::inject_trace_context(&mut outbound);
    let req_headers = to_reqwest_headers(&outbound);

    let root_session_id = ctx.session_id.clone();
    let agent_branch = scope_agent_branch(st.router.as_ref(), model.as_deref(), headers, &mut ctx)
        .map_err(IntoResponse::into_response)?;
    Ok(PreparedUpstream {
        root_session_id,
        agent_branch,
        model,
        request_id: ctx.request_id.clone(),
        headers: req_headers,
        ctx,
        _conc_guard,
        routed_endpoint: std::sync::Arc::new(std::sync::Mutex::new(None)),
    })
}

fn scope_agent_branch(
    router: Option<&std::sync::Arc<router::Router>>,
    model: Option<&str>,
    headers: &HeaderMap,
    ctx: &mut common::ExecutionContext,
) -> Result<Option<(String, bool)>, (StatusCode, &'static str)> {
    let mut agent_branch = None;
    if let (Some(router), Some(model), Some(sid)) = (router, model, ctx.session_id.as_deref()) {
        if headers.contains_key(common::HEADER_AGENT_SESSION_ID)
            || headers.contains_key(common::HEADER_AGENT_BRANCH_ID)
            || headers.contains_key(common::HEADER_AGENT_BRANCH_FINISH)
        {
            let branch = headers
                .get(common::HEADER_AGENT_BRANCH_ID)
                .map(|v| v.to_str().unwrap_or_default().trim())
                .unwrap_or("main");
            if branch.is_empty() || branch.len() > 256 || branch.chars().any(char::is_control) {
                return Err((StatusCode::BAD_REQUEST, "invalid agent branch"));
            }
            // A control byte cannot occur in an inbound session header. Scope only
            // the embedded router key, after constructing the wire headers.
            let scoped = format!("\0{}:{model}{}:{sid}{branch}", model.len(), sid.len());
            let finished = headers
                .get(common::HEADER_AGENT_BRANCH_FINISH)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|s| {
                    matches!(s.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes")
                });
            use sha2::{Digest, Sha256};
            let tenant = ctx.tenant_id.as_deref().unwrap_or_default();
            let id = format!(
                "{:x}",
                Sha256::digest(format!("{}:{tenant}{scoped}", tenant.len()))
            );
            agent_branch = Some((id, finished));
            if finished {
                router.finish_agent_session(ctx.tenant_id.as_deref(), &scoped);
                ctx.session_id = None;
            } else {
                ctx.session_id = Some(scoped);
            }
        }
    }
    Ok(agent_branch)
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
        if let (Some(_head), Some(req_t0), Some((ref m, _))) = (
            prefetched_first.as_ref(),
            req_start,
            routed_endpoint.as_ref(),
        ) {
            // The byte that let us commit 200 arrived here; TTFT is measured once.
            st.metrics.observe_ttft(m, req_t0.elapsed().as_secs_f64());
        }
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
        let router_for_stream = st.router.clone();
        let tool_pause_for_stream = st.tool_pause.clone();
        let tenant_for_stream = tenant_id.map(|s| s.to_string());
        let session_for_stream = session_id.map(|s| s.to_string());
        let routed_for_stream = routed_endpoint.clone();
        let stage_timing = st.stage_timing;
        let t_upstream = std::time::Instant::now();
        let request_id_owned = request_id.map(|s| s.to_string());
        let shadow_shapes = st.shadow_shapes.clone();
        let stream_concurrency = st
            .metrics
            .requests_inflight
            .load(std::sync::atomic::Ordering::Relaxed)
            .max(1);
        tokio::spawn(async move {
            // Engine queue permit is held for the whole streamed response.
            let _permit = permit;
            let _conc_guard = conc_guard;
            let mut first = !first_already_seen;
            let mut aborted = false;
            let mut tool_pause_marked = false;
            let mut tool_scanner = router::ToolCallScanner::default();
            let mut decode_tracker = router::SseDecodeTracker::default();
            let mut last_usage: Option<(u64, u64, u64)> = None;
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
                                        metrics.observe_ttft(m, req_t0.elapsed().as_secs_f64());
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
                                decode_tracker.feed(&b);
                                if shadow_shapes.is_enabled() {
                                    if let Ok(text) = std::str::from_utf8(&b) {
                                        if text.contains("\"usage\"") {
                                            for line in text.lines() {
                                                let trimmed = line.trim();
                                                if let Some(data) = trimmed.strip_prefix("data:") {
                                                    let data = data.trim();
                                                    if data != "[DONE]" {
                                                        if let Ok(val) = serde_json::from_str::<serde_json::Value>(data) {
                                                            if let Some(u) = common::extract_usage_tokens_from_json(&val) {
                                                                last_usage = Some(u);
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                                if !tool_pause_marked
                                    && session_for_stream.is_some()
                                    && tool_scanner.feed(&b)
                                {
                                    crate::tool_pause::record_tool_pause(
                                        router_for_stream.as_ref(),
                                        &tool_pause_for_stream,
                                        tenant_for_stream.as_deref(),
                                        session_for_stream.as_deref(),
                                        routed_for_stream.as_ref(),
                                    );
                                    tool_pause_marked = true;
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
                                break;
                            }
                        }
                    }
                }
            }
            if !aborted {
                if let Some((p, c, o)) = last_usage {
                    if let Some(sample) =
                        common::ShadowShapeSample::from_usage(p, c, o, stream_concurrency)
                    {
                        shadow_shapes.record(sample);
                    }
                }
                if let Some((ref m, _)) = routed_for_stream {
                    if let Some(req_t0) = req_start {
                        metrics.observe_e2e_latency(m, req_t0.elapsed().as_secs_f64());
                    }
                    if let Some(tpot) = decode_tracker.finish_tpot() {
                        metrics.observe_tpot(m, tpot);
                    }
                }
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
    let bytes = match tokio::time::timeout(common::stream_idle_timeout(), resp.bytes()).await {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(e)) => {
            tracing::warn!(error=%e, "failed to read upstream response body");
            Bytes::new()
        }
        Err(_) => {
            tracing::warn!("upstream body idle timeout; returning empty body");
            Bytes::new()
        }
    };
    if let Some((ref m, _)) = routed_endpoint {
        if let Some(req_t0) = req_start {
            st.metrics
                .observe_e2e_latency(m, req_t0.elapsed().as_secs_f64());
        }
    }
    if session_id.is_some() && router::response_has_tool_calls(&bytes) {
        crate::tool_pause::record_tool_pause(
            st.router.as_ref(),
            &st.tool_pause,
            tenant_id,
            session_id,
            routed_endpoint.as_ref(),
        );
    }
    if status.is_success() && st.shadow_shapes.is_enabled() {
        if let Ok(val) = serde_json::from_slice::<serde_json::Value>(&bytes) {
            if let Some((p, c, o)) = common::extract_usage_tokens_from_json(&val) {
                let conc = st
                    .metrics
                    .requests_inflight
                    .load(std::sync::atomic::Ordering::Relaxed)
                    .max(1);
                if let Some(sample) = common::ShadowShapeSample::from_usage(p, c, o, conc) {
                    st.shadow_shapes.record(sample);
                }
            }
        }
    }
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

    // P1c: prompt prefix hashes for the prefix_affinity strategy (embedded
    // router mode shares the same implementation as the standalone router).
    let (prefix_hashes, pd_warm) = router
        .body_route_hints(
            &model_uid,
            body_bytes,
            prepared.ctx.tenant_id.as_deref(),
            prepared.ctx.session_id.as_deref(),
        )
        .await;
    let prefix_hashes = prefix_hashes.as_deref();

    let max_attempts = st.retry_max.saturating_add(1).max(1);
    let mut attempt: u32 = 0;
    let mut excluded: Option<(String, u32)> = None;
    // Pre-first-byte commitment (issue #42): never let the client see a status before
    // the first chunk, so a replica that accepts and then stalls is retryable.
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
                prefix_hashes,
                pd_warm,
            ),
            (Some(pv), None) => router.route_with_plan_version(
                &prepared.ctx,
                &model_uid,
                pv,
                prefix_hashes,
                pd_warm,
            ),
            (None, Some((m, r))) => router.route_excluding(
                &prepared.ctx,
                &model_uid,
                (m.as_str(), *r),
                prefix_hashes,
                pd_warm,
            ),
            (None, None) => router.route(&prepared.ctx, &model_uid, prefix_hashes, pd_warm),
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
                if resp.status().is_success()
                    && ep.node_id == common::endpoint::ATTACHED_XENGINE_NODE
                    && router.agent_retention_sync_enabled()
                {
                    if let Some((id, finished)) = &prepared.agent_branch {
                        if *finished {
                            router.observe_agent_branch_turn(None, id, None, true, base, &[], None);
                        } else if router
                            .prefix_index()
                            .observed_block_size(&model_uid)
                            .is_some()
                        {
                            // KV events can establish the engine block size during the first prefill.
                            let (hashes, _) = router
                                .body_route_hints_with_agent(
                                    &model_uid,
                                    body_bytes,
                                    prepared.ctx.tenant_id.as_deref(),
                                    prepared.ctx.session_id.as_deref(),
                                    true,
                                )
                                .await;
                            if let Some(hashes) = hashes {
                                let matched = router.prefix_index().lookup_matches_in(
                                    &model_uid,
                                    &hashes,
                                    Some(&[ep.replica_id]),
                                );
                                if let Some(&depth) = matched.get(&ep.replica_id) {
                                    router.observe_agent_branch_turn(
                                        None,
                                        id,
                                        None,
                                        false,
                                        base,
                                        &hashes[..depth],
                                        None,
                                    );
                                }
                            }
                        }
                    }
                }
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
/// - Always strip client-supplied `x-nebula-internal-auth`
/// - Override `ctx.hint_trusted` with the authenticated `hint_trusted` role decision
/// - Strip untrusted `x-nebula-inference-hint` and `x-nebula-priority` when `!hint_trusted`
fn sanitize_outbound_trust_boundary(
    outbound: &mut HeaderMap,
    ctx: &mut common::ExecutionContext,
    hint_trusted: bool,
) {
    outbound.remove(HeaderName::from_static(common::HEADER_INTERNAL_AUTH));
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

        let mut ctx = build_execution_context(&inbound, Some("tenant-a"), None);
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

        let mut ctx = build_execution_context(&inbound, Some("tenant-a"), None);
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
}

#[cfg(test)]
mod agent_session_tests {
    use super::*;
    #[test]
    fn previous_response_uses_raw_root_for_branch_switch_and_finish() {
        let store = crate::responses::ResponseStateStore::default();
        let router = router::Router::new();
        let mut headers = HeaderMap::new();
        headers.insert(
            common::HEADER_AGENT_BRANCH_ID,
            HeaderValue::from_static("a"),
        );
        let mut ctx = build_execution_context(&headers, Some("tenant"), None);
        ctx.session_id = Some("root".into());
        let root = ctx.session_id.clone();
        assert!(scope_agent_branch(Some(&router), Some("model"), &headers, &mut ctx).is_ok());
        let first = ctx.session_id.clone().expect("scoped id");
        store.save_response(
            Some("tenant"),
            "prev",
            root.as_deref(),
            vec![serde_json::json!({"role":"user","content":"test"})],
        );
        router.mark_tool_pause_for_tenant(Some("tenant"), &first, "model", 0);
        for (branch, finish) in [("b", false), ("a", true)] {
            let (_, sid) = store
                .rehydrate_chat_messages(Some("tenant"), "prev", &[])
                .expect("previous response");
            ctx.session_id = Some(sid);
            headers.insert(
                common::HEADER_AGENT_BRANCH_ID,
                HeaderValue::from_static(branch),
            );
            if finish {
                headers.insert(
                    common::HEADER_AGENT_BRANCH_FINISH,
                    HeaderValue::from_static("true"),
                );
            }
            assert!(scope_agent_branch(Some(&router), Some("model"), &headers, &mut ctx).is_ok());
            assert_ne!(ctx.session_id.as_ref(), Some(&first));
            assert_eq!(ctx.session_id.is_none(), finish);
            if finish {
                assert!(!router.is_tool_continuation_for_tenant(Some("tenant"), Some(&first)));
            } else {
                assert!(!router
                    .is_tool_continuation_for_tenant(Some("tenant"), ctx.session_id.as_deref()));
            }
        }
    }
}
