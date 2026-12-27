use std::convert::Infallible;
use std::sync::atomic::Ordering;

use axum::{
    body::Body,
    extract::State,
    http::{HeaderMap, HeaderName, HeaderValue, Request, StatusCode},
    response::{IntoResponse, Response},
};
use bytes::Bytes;
use futures_util::StreamExt;
use reqwest::header::HeaderMap as ReqwestHeaderMap;
use tokio_stream::wrappers::ReceiverStream;

use common::{ExecutionContext, UpstreamRequest};

use crate::state::AppState;

pub async fn healthz() -> impl IntoResponse {
    (StatusCode::OK, "ok")
}

pub fn build_execution_context(headers: &HeaderMap) -> ExecutionContext {
    common::build_execution_context(headers, None, None)
}

fn to_reqwest_headers(headers: &HeaderMap) -> ReqwestHeaderMap {
    let mut out = ReqwestHeaderMap::new();
    for (k, v) in headers.iter() {
        if k.as_str().eq_ignore_ascii_case("host")
            || k.as_str().eq_ignore_ascii_case("content-length")
        {
            continue;
        }
        out.insert(k, v.clone());
    }
    out
}

fn copy_response_headers(src: &ReqwestHeaderMap, dst: &mut Response) {
    for (k, v) in src.iter() {
        if k.as_str().eq_ignore_ascii_case("transfer-encoding")
            || k.as_str().eq_ignore_ascii_case("connection")
            || k.as_str().eq_ignore_ascii_case("keep-alive")
            || k.as_str().eq_ignore_ascii_case("content-length")
        {
            continue;
        }
        dst.headers_mut().insert(k.clone(), v.clone());
    }
}

pub async fn proxy_chat_completions(State(st): State<AppState>, req: Request<Body>) -> Response {
    let started = std::time::Instant::now();
    let method = req.method().clone();
    let uri_path = req.uri().path().to_string();
    let uri_query = req
        .uri()
        .query()
        .map(|q| format!("?{q}"))
        .unwrap_or_default();
    let headers = req.headers().clone();

    let body_bytes = match axum::body::to_bytes(req.into_body(), st.max_request_body_bytes).await {
        Ok(b) => b,
        Err(_) => {
            return (StatusCode::PAYLOAD_TOO_LARGE, "request body too large").into_response();
        }
    };

    let mut ctx = build_execution_context(&headers);
    if ctx.session_id.is_none() {
        if let Some((sid, _)) =
            common::extract_session_id_with_config(&headers, Some(&body_bytes), &st.session_extract)
        {
            ctx.session_id = Some(sid);
        }
    }

    let raw_model = headers
        .get(common::HEADER_NEBULA_MODEL)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
        .or_else(|| common::peek_json_model_field(&body_bytes))
        .unwrap_or_else(|| st.model_uid.clone());

    let model_uid = st.router.resolve_model(&raw_model);
    let engine_model = st
        .router
        .get_engine_model_name(&model_uid)
        .unwrap_or_else(|| raw_model.clone());
    let forward_body = common::rewrite_json_model_field(&body_bytes, &engine_model)
        .map(Bytes::from)
        .unwrap_or(body_bytes.clone());

    let plan_version = st.router.plan_version_for(&model_uid).filter(|&v| v > 0);
    let prefix_seed = st
        .router
        .extract_prefix_seed(&body_bytes, ctx.tenant_id.as_deref());

    let max_attempts = st.retry_max.saturating_add(1).max(1);
    let mut attempt = 0u32;
    let mut excluded: Option<(String, u32)> = None;
    let first_byte_budget = common::first_byte_timeout();
    let commit_deadline = std::time::Instant::now() + common::first_byte_total_budget();
    let mut retried_first_byte = 0u32;

    loop {
        let routed = match (plan_version, excluded.as_ref()) {
            (Some(pv), Some((m, r))) => st.router.route_with_plan_version_excluding(
                &ctx,
                &model_uid,
                pv,
                (m.as_str(), *r),
                prefix_seed,
            ),
            (Some(pv), None) => {
                st.router
                    .route_with_plan_version(&ctx, &model_uid, pv, prefix_seed)
            }
            (None, Some((m, r))) => {
                st.router
                    .route_excluding(&ctx, &model_uid, (m.as_str(), *r), prefix_seed)
            }
            (None, None) => st.router.route(&ctx, &model_uid, prefix_seed),
        };

        let ep = match routed {
            Ok(ep) => ep,
            Err(crate::RouteError::Overloaded) => {
                return (
                    StatusCode::TOO_MANY_REQUESTS,
                    format!("all endpoints overloaded for model '{model_uid}'"),
                )
                    .into_response();
            }
            Err(crate::RouteError::NoEndpoint) => {
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    format!("no ready endpoint for model '{model_uid}'"),
                )
                    .into_response();
            }
        };

        let Some(base) = ep.base_url.as_deref().map(|b| b.trim_end_matches('/')) else {
            return (StatusCode::SERVICE_UNAVAILABLE, "endpoint missing base_url").into_response();
        };

        let url = format!("{base}{uri_path}{uri_query}");
        let mut req_headers = to_reqwest_headers(&headers);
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

        let upstream_req = UpstreamRequest {
            method: method.clone(),
            url,
            headers: req_headers,
            body: Some(forward_body.clone()),
        };

        let inflight_guard = st.router.track_inflight(&ep.model_uid, ep.replica_id);
        match st.upstream.execute(upstream_req).await {
            Ok(mut resp) => {
                if resp.status().is_server_error() {
                    st.router
                        .record_endpoint_failure(&ep.model_uid, ep.replica_id);
                    st.metrics
                        .upstream_errors_total
                        .fetch_add(1, Ordering::Relaxed);
                    if attempt + 1 < max_attempts {
                        attempt += 1;
                        excluded = Some((ep.model_uid.clone(), ep.replica_id));
                        st.metrics.retry_total.fetch_add(1, Ordering::Relaxed);
                        tokio::time::sleep(std::time::Duration::from_millis(st.retry_backoff_ms))
                            .await;
                        continue;
                    }
                }

                let status = resp.status();
                let resp_headers = resp.headers().clone();
                let is_sse = resp_headers
                    .get(reqwest::header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|v| v.contains("text/event-stream"));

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
                        crate::first_byte::first_chunk_of(&mut resp, budget).await
                    };
                    let Some(head) = head else {
                        st.router
                            .record_endpoint_failure(&ep.model_uid, ep.replica_id);
                        st.metrics
                            .upstream_errors_total
                            .fetch_add(1, Ordering::Relaxed);
                        if attempt + 1 < max_attempts && std::time::Instant::now() < commit_deadline
                        {
                            attempt += 1;
                            retried_first_byte += 1;
                            excluded = Some((ep.model_uid.clone(), ep.replica_id));
                            st.metrics.retry_total.fetch_add(1, Ordering::Relaxed);
                            tokio::time::sleep(std::time::Duration::from_millis(
                                st.retry_backoff_ms,
                            ))
                            .await;
                            continue;
                        }
                        return (
                            StatusCode::SERVICE_UNAVAILABLE,
                            "upstream produced no first byte",
                        )
                            .into_response();
                    };

                    if retried_first_byte > 0 {
                        st.metrics
                            .first_byte_retry_total
                            .fetch_add(1, Ordering::Relaxed);
                        st.metrics
                            .retry_success_total
                            .fetch_add(1, Ordering::Relaxed);
                    }
                    st.router
                        .record_endpoint_success(&ep.model_uid, ep.replica_id);
                    st.metrics
                        .record_ttft(&model_uid, started.elapsed().as_secs_f64());

                    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, Infallible>>(32);
                    let metrics = st.metrics.clone();
                    let m_uid = model_uid.clone();
                    tokio::spawn(async move {
                        let _inflight_guard = inflight_guard;
                        let mut tracker = crate::SseDecodeTracker::default();
                        tracker.feed(&head);
                        if tx.send(Ok(head)).await.is_err() {
                            return;
                        }
                        let mut stream = resp.bytes_stream();
                        let idle = common::stream_idle_timeout();
                        loop {
                            let next_item = match tokio::time::timeout(idle, stream.next()).await {
                                Ok(v) => v,
                                Err(_) => {
                                    let _ = tx
                                        .send(Ok(crate::sse_error_frame(
                                            "stream_idle_timeout",
                                            "upstream stream timed out",
                                        )))
                                        .await;
                                    break;
                                }
                            };
                            match next_item {
                                Some(Ok(chunk)) => {
                                    tracker.feed(&chunk);
                                    if tx.send(Ok(chunk)).await.is_err() {
                                        break;
                                    }
                                }
                                Some(Err(e)) => {
                                    let _ = tx
                                        .send(Ok(crate::sse_error_frame(
                                            "upstream_stream_error",
                                            &e.to_string(),
                                        )))
                                        .await;
                                    break;
                                }
                                None => break,
                            }
                        }
                        if let Some(tpot) = tracker.finish_tpot() {
                            metrics.record_tpot(&m_uid, tpot);
                        }
                    });

                    let mut out = Response::new(Body::from_stream(ReceiverStream::new(rx)));
                    *out.status_mut() = status;
                    copy_response_headers(&resp_headers, &mut out);
                    if let Ok(v) = HeaderValue::from_str(&ep.replica_id.to_string()) {
                        out.headers_mut()
                            .insert(HeaderName::from_static(common::HEADER_REPLICA_ID), v);
                    }
                    return out;
                }

                st.router
                    .record_endpoint_success(&ep.model_uid, ep.replica_id);
                if attempt > 0 {
                    st.metrics
                        .retry_success_total
                        .fetch_add(1, Ordering::Relaxed);
                }
                let bytes = match resp.bytes().await {
                    Ok(b) => b,
                    Err(e) => {
                        return (StatusCode::BAD_GATEWAY, format!("upstream read error: {e}"))
                            .into_response();
                    }
                };
                let mut out = Response::new(Body::from(bytes));
                *out.status_mut() = status;
                copy_response_headers(&resp_headers, &mut out);
                if let Ok(v) = HeaderValue::from_str(&ep.replica_id.to_string()) {
                    out.headers_mut()
                        .insert(HeaderName::from_static(common::HEADER_REPLICA_ID), v);
                }
                return out;
            }
            Err(e) => {
                if e.is_caller_fault() {
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "upstream request could not be built",
                    )
                        .into_response();
                }
                st.router
                    .record_endpoint_failure(&ep.model_uid, ep.replica_id);
                st.metrics
                    .upstream_errors_total
                    .fetch_add(1, Ordering::Relaxed);
                if attempt + 1 < max_attempts {
                    attempt += 1;
                    excluded = Some((ep.model_uid.clone(), ep.replica_id));
                    st.metrics.retry_total.fetch_add(1, Ordering::Relaxed);
                    tokio::time::sleep(std::time::Duration::from_millis(st.retry_backoff_ms)).await;
                    continue;
                }
                return (
                    StatusCode::BAD_GATEWAY,
                    format!("upstream request failed: {}", e.label()),
                )
                    .into_response();
            }
        }
    }
}
