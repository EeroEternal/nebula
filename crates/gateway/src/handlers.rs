use std::convert::Infallible;
use std::time::Duration;

use axum::{
    body::Body,
    extract::State,
    http::{HeaderMap, Request, StatusCode},
    response::{sse::Event, IntoResponse, Response, Sse},
    Extension, Json,
};
use bytes::Bytes;
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tokio_stream::{wrappers::ReceiverStream, StreamExt};
use uuid::Uuid;

use common::PlacementPlan;
use meta::MetaStore;

use crate::auth::AuthContext;
use crate::interface::{
    anthropic_json_to_openai_chat, check_score_gate, check_tooling_gate,
    maybe_normalize_router_error, openai_chat_json_to_anthropic, parse_openai_sse_chunk,
    payload_too_large_response, responses_json_to_openai_chat, upstream_transport_error,
    AnthropicSseMapper, OpenAiStreamChunk,
};
use crate::proxy_common::{
    forward_embedded, forward_upstream_response, post_router_chat, prepare_upstream,
    prepare_upstream_from_json, queue_deny_response,
};
use crate::responses::{build_non_stream_json, build_response, ResponseStreamBuilder};
use crate::state::AppState;

pub async fn create_responses(
    State(st): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(resp) = crate::vllm_compat::paused_rejection_if_active(&st) {
        return resp;
    }
    let payload: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": {"message": format!("invalid json: {e}"), "type": "invalid_request_error"}})),
            )
                .into_response();
        }
    };

    let model = payload
        .get("model")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    if let Some(deny) =
        check_tooling_gate(&st.meta_snapshot, &*st.store, &payload, model.as_deref()).await
    {
        return deny;
    }

    let (resp_req, mut chat_body) = match responses_json_to_openai_chat(&payload) {
        Ok(v) => v,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": {"message": e.to_string(), "type": "invalid_request_error"}})),
            )
                .into_response();
        }
    };

    let mut rehydrated_session_id: Option<String> = None;
    if let Some(prev_id) = payload
        .get("previous_response_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let new_msgs = chat_body
            .get("messages")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let Some((merged, root_sid)) = st.response_state.rehydrate_chat_messages(
            auth.tenant_id.as_deref(),
            prev_id,
            &new_msgs,
        ) else {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({
                    "error": {
                        "message": format!("previous_response_id '{prev_id}' not found or expired"),
                        "type": "invalid_request_error",
                        "code": "previous_response_not_found"
                    }
                })),
            )
                .into_response();
        };
        chat_body["messages"] = Value::Array(merged);
        rehydrated_session_id = Some(root_sid);
    }

    let prepared = match prepare_upstream_from_json(
        &st,
        &auth,
        &headers,
        &chat_body,
        Some(&payload),
        rehydrated_session_id,
    )
    .await
    {
        Ok(p) => p,
        Err(r) => return r,
    };
    let builder_seed = crate::responses::CreateResponseRequest {
        model: Some(resp_req.model.clone()),
        input: resp_req.input.clone(),
        instructions: resp_req.instructions.clone().map(Value::String),
        stream: Some(resp_req.stream),
    };

    proxy_chat_as_responses(st, prepared, chat_body, builder_seed, resp_req.stream).await
}

/// Anthropic Messages API → OpenAI chat via UniGateway protocol → Router → Anthropic-shaped reply.
pub async fn create_anthropic_messages(
    State(st): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(resp) = crate::vllm_compat::paused_rejection_if_active(&st) {
        return resp;
    }
    let payload: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"type": "error", "error": {"type": "invalid_request_error", "message": format!("invalid json: {e}")}})),
            )
                .into_response();
        }
    };

    let requested_model = payload
        .get("model")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown")
        .to_string();

    if let Some(deny) = check_tooling_gate(
        &st.meta_snapshot,
        &*st.store,
        &payload,
        Some(requested_model.as_str()),
    )
    .await
    {
        return deny;
    }

    let chat_body = match anthropic_json_to_openai_chat(&payload) {
        Ok(v) => v,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"type": "error", "error": {"type": "invalid_request_error", "message": e.to_string()}})),
            )
                .into_response();
        }
    };

    let stream = chat_body
        .get("stream")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let prepared =
        match prepare_upstream_from_json(&st, &auth, &headers, &chat_body, Some(&payload), None)
            .await
        {
            Ok(p) => p,
            Err(r) => return r,
        };

    proxy_chat_as_anthropic(st, prepared, chat_body, requested_model, stream).await
}

fn backend_saturation_thresholds() -> (u64, f64) {
    let max_pending = std::env::var("NEBULA_QUEUE_BACKEND_SATURATION_PENDING")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0);
    let max_kv = std::env::var("NEBULA_QUEUE_BACKEND_SATURATION_KV")
        .ok()
        .and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or(0.0);
    (max_pending, max_kv)
}

async fn acquire_queue_permit(
    st: &AppState,
    prepared: &crate::proxy_common::PreparedUpstream,
) -> Result<(Option<common::queue::EnginePermit>, u64), Response> {
    let t_before_queue = std::time::Instant::now();
    let permit = match st.queues.as_ref() {
        Some(queues) => {
            let model = prepared
                .model
                .clone()
                .unwrap_or_else(|| "default".to_string());
            let (sat_pending, sat_kv) = backend_saturation_thresholds();
            if (sat_pending > 0 || sat_kv > 0.0) && st.router.is_some() {
                let router = st.router.as_ref().expect("checked");
                let cfg = queues.config();
                while router.is_model_pool_saturated(&model, sat_pending, sat_kv) {
                    if cfg.mode == common::queue::QueueMode::FastFail || cfg.max_wait.is_zero() {
                        st.metrics
                            .record_queue_deny(common::queue::QueueDeny::QueueFull.code());
                        return Err(queue_deny_response(common::queue::QueueDeny::QueueFull));
                    }
                    if t_before_queue.elapsed() >= cfg.max_wait {
                        st.metrics
                            .record_queue_deny(common::queue::QueueDeny::Timeout.code());
                        return Err(queue_deny_response(common::queue::QueueDeny::Timeout));
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                }
            }
            let turn_number = queues.record_session_turn(
                prepared.ctx.tenant_id.as_deref(),
                prepared.ctx.session_id.as_deref(),
            );
            match queues
                .for_model(&model)
                .acquire_with_turn(prepared.ctx.tenant_id.as_deref(), false, turn_number)
                .await
            {
                Ok(p) => Some(p),
                Err(deny) => {
                    st.metrics.record_queue_deny(deny.code());
                    return Err(queue_deny_response(deny));
                }
            }
        }
        None => None,
    };
    let queue_wait_ms = t_before_queue.elapsed().as_millis() as u64;
    Ok((permit, queue_wait_ms))
}

async fn proxy_chat_as_responses(
    st: AppState,
    prepared: crate::proxy_common::PreparedUpstream,
    chat_body: Value,
    builder_seed: crate::responses::CreateResponseRequest,
    stream: bool,
) -> Response {
    let (queue_permit, _queue_wait_ms) = match acquire_queue_permit(&st, &prepared).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let (resp, prefetched_first) = match post_router_chat(&st, &prepared, &chat_body).await {
        Ok(r) => r,
        Err(r) => return r,
    };
    // Cluster tenant-quota guard: held until the streamed response ends so a
    // concurrency slot is released at completion, not at first byte (issue #68).
    let conc_guard = prepared._conc_guard;
    let routed_endpoint = prepared
        .routed_endpoint
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let tenant_id = prepared.ctx.tenant_id.clone();
    let session_id = prepared.ctx.session_id.clone();

    if !resp.status().is_success() {
        let status =
            StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
        let bytes = resp.bytes().await.unwrap_or_default();
        if let Some(normalized) = maybe_normalize_router_error(status, &bytes) {
            return normalized;
        }
        return Response::builder()
            .status(status)
            .header("content-type", "application/json")
            .body(Body::from(bytes))
            .unwrap_or_else(|_| Response::new(Body::empty()));
    }

    if stream {
        // Embedded mode may have already consumed the byte that let it commit 200;
        // replay it so the adapter sees the whole upstream body.
        let mut upstream: std::pin::Pin<
            Box<dyn futures_util::Stream<Item = Result<Bytes, common::UpstreamError>> + Send>,
        > = match prefetched_first {
            Some(head) => Box::pin(resp.bytes_stream().prepend(head)),
            None => Box::pin(resp.bytes_stream()),
        };
        let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(256);
        let metrics = st.metrics.clone();
        let model_for_metrics = routed_endpoint
            .as_ref()
            .map(|(m, _)| m.clone())
            .or_else(|| builder_seed.model.clone())
            .unwrap_or_else(|| "unknown".to_string());
        let response_state_for_stream = st.response_state.clone();
        let chat_messages_for_stream = chat_body
            .get("messages")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let tenant_for_stream = tenant_id.clone();
        let session_for_stream = prepared.root_session_id.clone();
        let mut builder = ResponseStreamBuilder::new(&builder_seed);
        let started_at = std::time::Instant::now();

        tokio::spawn(async move {
            let _permit = queue_permit;
            let _conc_guard = conc_guard;
            let mut first_chunk = true;
            let mut observed_ttft: Option<f64> = None;
            let mut aborted = false;
            let mut decode_tracker = router::SseDecodeTracker::default();
            if tx
                .send(Ok(
                    Event::default().data(builder.created_event().to_string())
                ))
                .await
                .is_err()
            {
                metrics
                    .requests_aborted_total
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                metrics.record_goodput_observation(
                    &model_for_metrics,
                    crate::metrics::GoodputObservation::from_sse_tracker(
                        &decode_tracker,
                        false,
                        observed_ttft,
                        None,
                        Some(started_at.elapsed().as_secs_f64()),
                    ),
                );
                return;
            }

            let mut buf = String::new();
            'stream_loop: loop {
                tokio::select! {
                    biased;
                    _ = tx.closed() => {
                        aborted = true;
                        metrics
                            .requests_aborted_total
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        tracing::info!("responses SSE aborted: client disconnected");
                        break 'stream_loop;
                    }
                    item = upstream.next() => {
                        match item {
                            Some(Ok(chunk)) => {
                                if first_chunk {
                                    first_chunk = false;
                                    let ttft = started_at.elapsed().as_secs_f64();
                                    observed_ttft = Some(ttft);
                                    metrics.observe_ttft(&model_for_metrics, ttft);
                                }
                                if let Some(gap) = decode_tracker.feed(&chunk) {
                                    metrics.observe_sse_chunk_gap(&model_for_metrics, gap);
                                }
                                buf.push_str(&String::from_utf8_lossy(&chunk));
                                while let Some(pos) = buf.find('\n') {
                                    let mut line = buf[..pos].to_string();
                                    buf.drain(..=pos);
                                    line = line.trim().to_string();
                                    if line.is_empty() || !line.starts_with("data:") {
                                        continue;
                                    }
                                    let data = line.trim_start_matches("data:").trim();
                                    for chunk in parse_openai_sse_chunk(data) {
                                        match chunk {
                                            OpenAiStreamChunk::Done => {
                                                let completed = builder.completed_event();
                                                if let Some(resp_id) = completed
                                                    .pointer("/response/id")
                                                    .and_then(|v| v.as_str())
                                                {
                                                    let mut full_msgs = chat_messages_for_stream.clone();
                                                    if let Some(output) = completed
                                                        .pointer("/response/output")
                                                        .and_then(|v| v.as_array())
                                                    {
                                                        if let Some(asst_msg) = crate::responses::assistant_message_from_response_output(output) {
                                                            full_msgs.push(asst_msg);
                                                        }
                                                    }
                                                    response_state_for_stream.save_response(
                                                        tenant_for_stream.as_deref(),
                                                        resp_id,
                                                        session_for_stream.as_deref(),
                                                        full_msgs,
                                                    );
                                                }
                                                let _ = tx
                                                    .send(Ok(Event::default().data(completed.to_string())))
                                                    .await;
                                                break 'stream_loop;
                                            }
                                            OpenAiStreamChunk::Text(delta) => {
                                                let ev = builder.push_delta(delta);
                                                if tx.send(Ok(Event::default().data(ev.to_string()))).await.is_err() {
                                                    aborted = true;
                                                    metrics
                                                        .requests_aborted_total
                                                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                                    break 'stream_loop;
                                                }
                                            }
                                            OpenAiStreamChunk::ToolCallDelta {
                                                index,
                                                id,
                                                name,
                                                arguments,
                                            } => {
                                                for ev in builder.push_tool_call_delta(
                                                    index, id, name, arguments,
                                                ) {
                                                    if tx.send(Ok(Event::default().data(ev.to_string()))).await.is_err() {
                                                        aborted = true;
                                                        metrics
                                                            .requests_aborted_total
                                                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                                        break 'stream_loop;
                                                    }
                                                }
                                            }
                                            OpenAiStreamChunk::FinishReason(_) | OpenAiStreamChunk::Ignored => {}
                                        }
                                    }
                                }
                            }
                            Some(Err(_)) => {
                                aborted = true;
                                let completed = builder.completed_event();
                                let _ = tx
                                    .send(Ok(Event::default().data(completed.to_string())))
                                    .await;
                                break 'stream_loop;
                            }
                            None => {
                                let completed = builder.completed_event();
                                let _ = tx
                                    .send(Ok(Event::default().data(completed.to_string())))
                                    .await;
                                break 'stream_loop;
                            }
                        }
                    }
                }
            }
            let e2el = started_at.elapsed().as_secs_f64();
            let transport_ok = !aborted;
            let completed_ok = transport_ok
                && decode_tracker.stream_completed()
                && !decode_tracker.stream_aborted();
            let tpot = if completed_ok {
                metrics.observe_e2e_latency(&model_for_metrics, e2el);
                let t = decode_tracker.finish_tpot();
                if let Some(tpot_val) = t {
                    metrics.observe_tpot(&model_for_metrics, tpot_val);
                }
                t
            } else {
                None
            };
            metrics.record_goodput_observation(
                &model_for_metrics,
                crate::metrics::GoodputObservation::from_sse_tracker(
                    &decode_tracker,
                    transport_ok,
                    observed_ttft,
                    tpot,
                    Some(e2el),
                ),
            );
        });

        return Sse::new(ReceiverStream::new(rx))
            .keep_alive(axum::response::sse::KeepAlive::new().interval(Duration::from_secs(15)))
            .into_response();
    }

    let started_at = std::time::Instant::now();
    let (bytes, body_ok) = match resp.bytes().await {
        Ok(b) => (b, true),
        Err(_) => (Bytes::new(), false),
    };
    let elapsed = started_at.elapsed().as_secs_f64();
    let model_for_metrics = routed_endpoint
        .as_ref()
        .map(|(m, _)| m.as_str())
        .or(builder_seed.model.as_deref())
        .unwrap_or("unknown");
    st.metrics.observe_e2e_latency(model_for_metrics, elapsed);
    let _ = session_id;
    let openai: Value = serde_json::from_slice(&bytes).unwrap_or(json!({}));
    let output_tokens = openai
        .get("usage")
        .and_then(|u| {
            u.get("completion_tokens")
                .or_else(|| u.get("output_tokens"))
        })
        .and_then(|v| v.as_u64());
    st.metrics.record_goodput_observation(
        model_for_metrics,
        crate::metrics::GoodputObservation {
            completed_ok: body_ok,
            mode: crate::metrics::RequestTimingMode::NonStreaming,
            ttft_secs: None,
            tpot_secs: None,
            e2el_secs: Some(elapsed),
            p99_sse_gap_secs: None,
            max_sse_gap_secs: None,
            sse_chunk_count: 0,
            output_tokens,
        },
    );
    let text = openai
        .pointer("/choices/0/message/content")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let built = build_response(&builder_seed, text);
    let mut out = build_non_stream_json(&built);
    if let Some(resp_id) = out.get("id").and_then(|v| v.as_str()) {
        let mut full_msgs = chat_body
            .get("messages")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        if let Some(output) = out.get("output").and_then(|v| v.as_array()) {
            if let Some(asst_msg) = crate::responses::assistant_message_from_response_output(output)
            {
                full_msgs.push(asst_msg);
            }
        }
        st.response_state.save_response(
            tenant_id.as_deref(),
            resp_id,
            prepared.root_session_id.as_deref(),
            full_msgs,
        );
    }
    // Preserve non-stream tool_calls as Responses function_call output items.
    if let Some(tcs) = openai
        .pointer("/choices/0/message/tool_calls")
        .and_then(|v| v.as_array())
    {
        if let Some(output) = out.get_mut("output").and_then(|v| v.as_array_mut()) {
            for tc in tcs {
                let call_id = tc.get("id").and_then(|v| v.as_str()).unwrap_or("");
                let name = tc
                    .pointer("/function/name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let arguments = tc
                    .pointer("/function/arguments")
                    .and_then(|v| v.as_str())
                    .unwrap_or("{}");
                output.push(json!({
                    "id": format!("fc_{}", Uuid::new_v4()),
                    "type": "function_call",
                    "status": "completed",
                    "call_id": call_id,
                    "name": name,
                    "arguments": arguments,
                }));
            }
        }
    }
    (StatusCode::OK, Json(out)).into_response()
}

async fn proxy_chat_as_anthropic(
    st: AppState,
    prepared: crate::proxy_common::PreparedUpstream,
    chat_body: Value,
    requested_model: String,
    stream: bool,
) -> Response {
    let (queue_permit, _queue_wait_ms) = match acquire_queue_permit(&st, &prepared).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let (resp, prefetched_first) = match post_router_chat(&st, &prepared, &chat_body).await {
        Ok(r) => r,
        Err(r) => return r,
    };
    let conc_guard = prepared._conc_guard;
    let routed_endpoint = prepared
        .routed_endpoint
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let tenant_id = prepared.ctx.tenant_id.clone();
    let session_id = prepared.ctx.session_id.clone();

    if !resp.status().is_success() {
        let status =
            StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
        let bytes = resp.bytes().await.unwrap_or_default();
        if let Some(normalized) = maybe_normalize_router_error(status, &bytes) {
            return normalized;
        }
        return Response::builder()
            .status(status)
            .header("content-type", "application/json")
            .body(Body::from(bytes))
            .unwrap_or_else(|_| Response::new(Body::empty()));
    }

    if stream {
        // Embedded mode may have already consumed the byte that let it commit 200;
        // replay it so the adapter sees the whole upstream body.
        let mut upstream: std::pin::Pin<
            Box<dyn futures_util::Stream<Item = Result<Bytes, common::UpstreamError>> + Send>,
        > = match prefetched_first {
            Some(head) => Box::pin(resp.bytes_stream().prepend(head)),
            None => Box::pin(resp.bytes_stream()),
        };
        let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(256);
        let metrics = st.metrics.clone();
        let model = requested_model.clone();
        let model_for_metrics = routed_endpoint
            .as_ref()
            .map(|(m, _)| m.clone())
            .unwrap_or_else(|| requested_model.clone());
        let started_at = std::time::Instant::now();

        tokio::spawn(async move {
            let _permit = queue_permit;
            let _conc_guard = conc_guard;
            let mut first_chunk = true;
            let mut observed_ttft: Option<f64> = None;
            let mut aborted = false;
            let mut decode_tracker = router::SseDecodeTracker::default();
            let msg_id = format!("msg_{}", Uuid::new_v4());
            let start = json!({
                "type": "message_start",
                "message": {
                    "id": msg_id,
                    "type": "message",
                    "role": "assistant",
                    "model": model,
                    "content": [],
                    "stop_reason": null,
                    "stop_sequence": null,
                    "usage": {"input_tokens": 0, "output_tokens": 0}
                }
            });
            if tx
                .send(Ok(Event::default()
                    .event("message_start")
                    .data(start.to_string())))
                .await
                .is_err()
            {
                metrics
                    .requests_aborted_total
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                metrics.record_goodput_observation(
                    &model_for_metrics,
                    crate::metrics::GoodputObservation::from_sse_tracker(
                        &decode_tracker,
                        false,
                        observed_ttft,
                        None,
                        Some(started_at.elapsed().as_secs_f64()),
                    ),
                );
                return;
            }
            let block_start = json!({
                "type": "content_block_start",
                "index": 0,
                "content_block": {"type": "text", "text": ""}
            });
            if tx
                .send(Ok(Event::default()
                    .event("content_block_start")
                    .data(block_start.to_string())))
                .await
                .is_err()
            {
                metrics
                    .requests_aborted_total
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                metrics.record_goodput_observation(
                    &model_for_metrics,
                    crate::metrics::GoodputObservation::from_sse_tracker(
                        &decode_tracker,
                        false,
                        observed_ttft,
                        None,
                        Some(started_at.elapsed().as_secs_f64()),
                    ),
                );
                return;
            }

            let mut buf = String::new();
            let mut mapper = AnthropicSseMapper::new();
            'stream_loop: loop {
                tokio::select! {
                    biased;
                    _ = tx.closed() => {
                        aborted = true;
                        metrics
                            .requests_aborted_total
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        tracing::info!("anthropic SSE aborted: client disconnected");
                        break 'stream_loop;
                    }
                    item = upstream.next() => {
                        match item {
                            Some(Ok(chunk)) => {
                                if first_chunk {
                                    first_chunk = false;
                                    let ttft = started_at.elapsed().as_secs_f64();
                                    observed_ttft = Some(ttft);
                                    metrics.observe_ttft(&model_for_metrics, ttft);
                                }
                                if let Some(gap) = decode_tracker.feed(&chunk) {
                                    metrics.observe_sse_chunk_gap(&model_for_metrics, gap);
                                }
                                buf.push_str(&String::from_utf8_lossy(&chunk));
                                while let Some(pos) = buf.find('\n') {
                                    let mut line = buf[..pos].to_string();
                                    buf.drain(..=pos);
                                    line = line.trim().to_string();
                                    if line.is_empty() || !line.starts_with("data:") {
                                        continue;
                                    }
                                    let data = line.trim_start_matches("data:").trim();
                                    for parsed in parse_openai_sse_chunk(data) {
                                        let is_done =
                                            matches!(parsed, OpenAiStreamChunk::Done);
                                        let events = mapper.push(parsed);
                                        for (event_name, payload) in events {
                                            if tx
                                                .send(Ok(Event::default()
                                                    .event(event_name)
                                                    .data(payload.to_string())))
                                                .await
                                                .is_err()
                                            {
                                                aborted = true;
                                                metrics
                                                    .requests_aborted_total
                                                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                                break 'stream_loop;
                                            }
                                        }
                                        if is_done {
                                            break 'stream_loop;
                                        }
                                    }
                                }
                            }
                            Some(Err(_)) => {
                                aborted = true;
                                for (event_name, payload) in mapper.push(OpenAiStreamChunk::Done) {
                                    let _ = tx
                                        .send(Ok(Event::default()
                                            .event(event_name)
                                            .data(payload.to_string())))
                                        .await;
                                }
                                break 'stream_loop;
                            }
                            None => {
                                for (event_name, payload) in mapper.push(OpenAiStreamChunk::Done) {
                                    let _ = tx
                                        .send(Ok(Event::default()
                                            .event(event_name)
                                            .data(payload.to_string())))
                                        .await;
                                }
                                break 'stream_loop;
                            }
                        }
                    }
                }
            }
            let e2el = started_at.elapsed().as_secs_f64();
            let transport_ok = !aborted;
            let completed_ok = transport_ok
                && decode_tracker.stream_completed()
                && !decode_tracker.stream_aborted();
            let tpot = if completed_ok {
                metrics.observe_e2e_latency(&model_for_metrics, e2el);
                let t = decode_tracker.finish_tpot();
                if let Some(tpot_val) = t {
                    metrics.observe_tpot(&model_for_metrics, tpot_val);
                }
                t
            } else {
                None
            };
            metrics.record_goodput_observation(
                &model_for_metrics,
                crate::metrics::GoodputObservation::from_sse_tracker(
                    &decode_tracker,
                    transport_ok,
                    observed_ttft,
                    tpot,
                    Some(e2el),
                ),
            );
        });

        return Sse::new(ReceiverStream::new(rx))
            .keep_alive(axum::response::sse::KeepAlive::new().interval(Duration::from_secs(15)))
            .into_response();
    }

    let started_at = std::time::Instant::now();
    let (bytes, body_ok) = match resp.bytes().await {
        Ok(b) => (b, true),
        Err(_) => (Bytes::new(), false),
    };
    let elapsed = started_at.elapsed().as_secs_f64();
    let model_for_metrics = routed_endpoint
        .as_ref()
        .map(|(m, _)| m.as_str())
        .unwrap_or(&requested_model);
    st.metrics.observe_e2e_latency(model_for_metrics, elapsed);
    let _ = (tenant_id, session_id);
    let openai: Value = serde_json::from_slice(&bytes).unwrap_or(json!({}));
    let output_tokens = openai
        .get("usage")
        .and_then(|u| {
            u.get("completion_tokens")
                .or_else(|| u.get("output_tokens"))
        })
        .and_then(|v| v.as_u64());
    st.metrics.record_goodput_observation(
        model_for_metrics,
        crate::metrics::GoodputObservation {
            completed_ok: body_ok,
            mode: crate::metrics::RequestTimingMode::NonStreaming,
            ttft_secs: None,
            tpot_secs: None,
            e2el_secs: Some(elapsed),
            p99_sse_gap_secs: None,
            max_sse_gap_secs: None,
            sse_chunk_count: 0,
            output_tokens,
        },
    );
    let anth = openai_chat_json_to_anthropic(&openai, &requested_model);
    (StatusCode::OK, Json(anth)).into_response()
}

pub async fn healthz() -> impl IntoResponse {
    (StatusCode::OK, "ok")
}

pub async fn proxy_post(
    State(st): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    headers: HeaderMap,
    req: Request<Body>,
) -> Response {
    if let Some(resp) = crate::vllm_compat::paused_rejection_if_active(&st) {
        return resp;
    }
    let t_recv = std::time::Instant::now();
    let base = st.router_base_url.trim_end_matches('/');
    let uri_path = req.uri().path().to_string();
    let uri_query = req
        .uri()
        .query()
        .map(|q| format!("?{q}"))
        .unwrap_or_default();

    let raw_body_bytes =
        match axum::body::to_bytes(req.into_body(), st.max_request_body_bytes).await {
            Ok(b) => b,
            Err(_) => {
                st.metrics
                    .request_too_large_total
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                return payload_too_large_response();
            }
        };
    let body_bytes = match crate::vllm_compat::rewrite_model_alias_in_body(&st, raw_body_bytes) {
        Ok(b) => b,
        Err(resp) => return *resp,
    };
    let t_body = std::time::Instant::now();

    // C5 tooling gate for chat completions (embeddings/rerank payloads rarely have tools).
    if uri_path.contains("chat/completions") {
        if let Ok(payload) = serde_json::from_slice::<Value>(&body_bytes) {
            let model = payload
                .get("model")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            if let Some(deny) =
                check_tooling_gate(&st.meta_snapshot, &*st.store, &payload, model.as_deref()).await
            {
                return deny;
            }
        }
    } else if uri_path.ends_with("/v1/score") {
        let model = common::peek_json_model_field(&body_bytes);
        if let Some(deny) = check_score_gate(&st.meta_snapshot, &*st.store, model.as_deref()).await
        {
            return deny;
        }
    }

    let prepared = match prepare_upstream(&st, &auth, &headers, &body_bytes, None, None).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let t_prep = std::time::Instant::now();

    // Engine-level bounded fair queue admission (opt-in via NEBULA_GATEWAY_QUEUE_*).
    let (_queue_permit, queue_wait_ms) = match acquire_queue_permit(&st, &prepared).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let t_acquired = std::time::Instant::now();

    // Embedded router: route in-process and hit the engine directly (no router hop).
    let (resp, prefetched_first) = if st.router.is_some() {
        match forward_embedded(
            &st,
            &prepared,
            reqwest::Method::POST,
            &uri_path,
            &uri_query,
            &body_bytes,
        )
        .await
        {
            Ok(r) => r,
            Err(r) => return r,
        }
    } else {
        let url = format!("{base}{uri_path}{uri_query}");
        match st
            .http
            .post(&url)
            .headers(prepared.headers.clone())
            .body(body_bytes)
            .send()
            .await
        {
            Ok(r) => (common::UpstreamResponse::from_reqwest(r), None),
            Err(e) => {
                let kind = common::reqwest_error_kind(&e);
                st.metrics.record_upstream_error(kind);
                tracing::error!(error=%e, "upstream request failed");
                return upstream_transport_error(kind, format!("upstream request failed: {kind}"));
            }
        }
    };
    let t_sent = std::time::Instant::now();
    let upstream_ttft_ms = (t_sent - t_acquired).as_millis() as u64;
    if st.stage_timing {
        tracing::info!(
            target: "gateway_stage",
            request_id = %prepared.request_id,
            recv_to_body_us = (t_body - t_recv).as_micros() as u64,
            body_to_prep_us = (t_prep - t_body).as_micros() as u64,
            prep_to_upstream_hdr_us = (t_sent - t_prep).as_micros() as u64,
            "stage timing (request path)"
        );
    }
    let routed_endpoint = prepared
        .routed_endpoint
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();

    forward_upstream_response(
        &st,
        resp,
        Some(&prepared.request_id),
        Some(t_recv),
        _queue_permit,
        queue_wait_ms,
        upstream_ttft_ms,
        prepared.ctx.tenant_id.as_deref(),
        prepared.ctx.session_id.as_deref(),
        routed_endpoint,
        prefetched_first,
        prepared._conc_guard,
    )
    .await
}

pub async fn list_models(State(st): State<AppState>) -> impl IntoResponse {
    let placements_raw = match st.store.list_prefix("/placements/").await {
        Ok(p) => p,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("MetaStore error: {}", e),
            )
                .into_response();
        }
    };

    let mut models = Vec::new();
    for (key, val, _) in placements_raw {
        if let Ok(plan) = serde_json::from_slice::<PlacementPlan>(&val) {
            models.push(plan.model_uid);
            continue;
        }
        if let Some(uid) = key.strip_prefix("/placements/") {
            models.push(uid.to_string());
        }
    }
    if let Some(router) = &st.router {
        models.extend(
            router
                .ready_endpoints_snapshot()
                .into_iter()
                .filter(|ep| ep.node_id == common::endpoint::ATTACHED_XENGINE_NODE)
                .map(|ep| {
                    router
                        .get_engine_model_name(&ep.model_uid)
                        .unwrap_or(ep.model_uid)
                }),
        );
    }
    if !models.is_empty() {
        models.extend(st.vllm_compat.model_aliases.iter().cloned());
    }
    models.sort();
    models.dedup();

    let owned_by = if st.vllm_compat.compat_enabled {
        "vllm"
    } else {
        "nebula"
    };
    let created = st.vllm_compat.created_unix_secs;
    let data: Vec<serde_json::Value> = models
        .into_iter()
        .map(|id| {
            json!({
                "id": id,
                "object": "model",
                "created": created,
                "owned_by": owned_by,
                "root": id,
                "parent": null,
                "permission": [],
            })
        })
        .collect();

    (
        StatusCode::OK,
        Json(json!({"object": "list", "data": data})),
    )
        .into_response()
}
