//! vLLM drop-in HTTP & Prometheus metrics facade on top of Nebula Gateway + XEngine.
//!
//! Keeps XEngine focused on inference-engine kernel primitives while allowing external
//! serving platforms (KServe, llm-d, AIBrix, vLLM Production Stack, Ray Serve, KEDA,
//! SageMaker, OpenAI SDKs) to interact with Nebula + XEngine identically to upstream vLLM.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::{
    body::Body,
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::state::AppState;

/// Gateway-level configuration and lightweight runtime state for vLLM compatibility.
#[derive(Clone, Debug)]
pub struct VllmCompatState {
    pub compat_enabled: bool,
    pub sleep_mode_enabled: bool,
    pub world_size: u32,
    pub model_aliases: Vec<String>,
    pub created_unix_secs: u64,
    /// Last observed loopback/cluster XEngine base URL so `/is_sleeping` and `/wake_up`
    /// can still reach XEngine after `/ready` transitions to 503 during sleep.
    last_engine_base_url: Arc<RwLock<Option<String>>>,
    paused: Arc<AtomicBool>,
}

impl Default for VllmCompatState {
    fn default() -> Self {
        Self {
            compat_enabled: false,
            sleep_mode_enabled: false,
            world_size: 1,
            model_aliases: Vec::new(),
            created_unix_secs: now_unix_secs(),
            last_engine_base_url: Arc::new(RwLock::new(None)),
            paused: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl VllmCompatState {
    pub fn from_env() -> Self {
        let compat_enabled = env_truthy("NEBULA_VLLM_COMPAT");
        let sleep_mode_enabled = env_truthy("NEBULA_VLLM_ENABLE_SLEEP_MODE");
        let world_size = std::env::var("NEBULA_VLLM_WORLD_SIZE")
            .ok()
            .and_then(|v| v.trim().parse::<u32>().ok())
            .filter(|&v| v > 0)
            .unwrap_or(1);
        let model_aliases = std::env::var("NEBULA_VLLM_MODEL_ALIASES")
            .ok()
            .map(|raw| {
                raw.split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let initial_url = std::env::var("NEBULA_VLLM_ENGINE_URL")
            .ok()
            .map(|s| s.trim().trim_end_matches('/').to_owned())
            .filter(|s| !s.is_empty());

        Self {
            compat_enabled,
            sleep_mode_enabled,
            world_size,
            model_aliases,
            created_unix_secs: now_unix_secs(),
            last_engine_base_url: Arc::new(RwLock::new(initial_url)),
            paused: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn remember_engine_url(&self, base_url: &str) {
        let normalized = base_url.trim_end_matches('/').to_owned();
        if let Ok(mut guard) = self.last_engine_base_url.write() {
            *guard = Some(normalized);
        }
    }

    pub fn remembered_engine_url(&self) -> Option<String> {
        self.last_engine_base_url
            .read()
            .ok()
            .and_then(|guard| guard.clone())
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Acquire)
    }

    pub fn set_paused(&self, value: bool) {
        self.paused.store(value, Ordering::Release);
    }
}

fn env_truthy(name: &str) -> bool {
    std::env::var(name)
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub(crate) fn escape_prom_label(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            other => out.push(other),
        }
    }
    out
}

/// Resolve an XEngine HTTP base URL for the optional `model` field (or the first ready
/// endpoint when `model` is omitted). When `allow_non_ready` is true, falls back to any
/// registered or previously observed engine URL (needed for `/is_sleeping` and `/wake_up`).
fn resolve_engine_base_url(
    st: &AppState,
    requested_model: Option<&str>,
    allow_non_ready: bool,
) -> Option<String> {
    if let Some(router) = st.router.as_ref() {
        let ready = router.ready_endpoints_snapshot();
        if let Some(ep) = pick_endpoint_for_model(&ready, router, requested_model) {
            if let Some(url) = ep.base_url.as_deref() {
                st.vllm_compat.remember_engine_url(url);
                return Some(url.trim_end_matches('/').to_owned());
            }
        }
        if allow_non_ready {
            let all = router.all_endpoints_snapshot();
            if let Some(ep) = pick_endpoint_for_model(&all, router, requested_model) {
                if let Some(url) = ep.base_url.as_deref() {
                    st.vllm_compat.remember_engine_url(url);
                    return Some(url.trim_end_matches('/').to_owned());
                }
            }
        }
    }
    if allow_non_ready {
        return st.vllm_compat.remembered_engine_url();
    }
    None
}

fn pick_endpoint_for_model<'a>(
    endpoints: &'a [common::EndpointInfo],
    router: &router::Router,
    requested_model: Option<&str>,
) -> Option<&'a common::EndpointInfo> {
    if let Some(raw_model) = requested_model.map(str::trim).filter(|s| !s.is_empty()) {
        let resolved_uid = router.resolve_model(raw_model);
        if let Some(ep) = endpoints.iter().find(|ep| {
            ep.base_url.is_some()
                && (ep.model_uid == resolved_uid
                    || ep.model_uid == raw_model
                    || router.get_engine_model_name(&ep.model_uid).as_deref() == Some(raw_model))
        }) {
            return Some(ep);
        }
    }
    endpoints.iter().find(|ep| ep.base_url.is_some())
}

fn has_ready_backend(st: &AppState) -> bool {
    if st.vllm_compat.is_paused() {
        return false;
    }
    match st.router.as_ref() {
        Some(router) => {
            let ready = router.ready_endpoints_snapshot();
            if let Some(first) = ready.first().and_then(|ep| ep.base_url.as_deref()) {
                st.vllm_compat.remember_engine_url(first);
            }
            !ready.is_empty()
        }
        None => true,
    }
}

/// `GET /health`: preserves Nebula `200 "ok"` by default; in vLLM compat mode
/// (`NEBULA_VLLM_COMPAT=1`) reflects live backend readiness (`200` / `503`).
pub async fn vllm_health(State(st): State<AppState>) -> Response {
    if !st.vllm_compat.compat_enabled {
        return (StatusCode::OK, "ok").into_response();
    }
    if has_ready_backend(&st) {
        StatusCode::OK.into_response()
    } else {
        StatusCode::SERVICE_UNAVAILABLE.into_response()
    }
}

/// `GET /ready`, `GET /readyz`, `GET|POST /ping`.
pub async fn vllm_ready(State(st): State<AppState>) -> Response {
    if has_ready_backend(&st) {
        StatusCode::OK.into_response()
    } else {
        StatusCode::SERVICE_UNAVAILABLE.into_response()
    }
}

/// `GET /health_generate`: proxies generation readiness probe to an active XEngine replica.
pub async fn vllm_health_generate(
    State(st): State<AppState>,
    raw_query: Option<axum::extract::RawQuery>,
) -> Response {
    let Some(base) = resolve_engine_base_url(&st, None, false) else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"status": "not_ready", "reason": "no_ready_engine"})),
        )
            .into_response();
    };
    let mut url = format!("{base}/health_generate");
    if let Some(axum::extract::RawQuery(Some(q))) = raw_query {
        if !q.is_empty() {
            url.push('?');
            url.push_str(&q);
        }
    }
    match st.http.get(&url).send().await {
        Ok(resp) => relay_reqwest_response(resp).await,
        Err(err) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "status": "not_ready",
                "reason": "upstream_unreachable",
                "message": err.to_string(),
            })),
        )
            .into_response(),
    }
}

/// `GET /version`: upstream vLLM `{"version": "..."}` response.
pub async fn vllm_version() -> impl IntoResponse {
    (
        StatusCode::OK,
        Json(json!({
            "version": env!("CARGO_PKG_VERSION"),
            "engine": "xengine",
        })),
    )
}

/// `GET /load`: upstream vLLM `{"server_load": N}` load-balancer signal.
pub async fn vllm_load(State(st): State<AppState>) -> impl IntoResponse {
    let router_pending: Option<u64> = st.router.as_ref().and_then(|router| {
        let stats = router.all_stats_snapshot();
        let mut saw_any = false;
        let mut sum = 0u64;
        for s in stats {
            if let Some(p) = s.pending_requests {
                saw_any = true;
                sum = sum.saturating_add(p);
            }
        }
        saw_any.then_some(sum)
    });
    let inflight = st.metrics.requests_inflight.load(Ordering::Relaxed);
    let server_load = router_pending.unwrap_or(inflight);
    (StatusCode::OK, Json(json!({ "server_load": server_load })))
}

/// `GET /get_world_size`: upstream vLLM `{"world_size": N}`.
pub async fn vllm_get_world_size(State(st): State<AppState>) -> impl IntoResponse {
    (
        StatusCode::OK,
        Json(json!({ "world_size": st.vllm_compat.world_size })),
    )
}

async fn relay_reqwest_response(resp: reqwest::Response) -> Response {
    let status = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(ToOwned::to_owned);
    let bytes = resp.bytes().await.unwrap_or_default();
    let mut out = (status, bytes).into_response();
    if let Some(ct) = content_type {
        if let Ok(val) = axum::http::HeaderValue::from_str(&ct) {
            out.headers_mut()
                .insert(axum::http::header::CONTENT_TYPE, val);
        }
    }
    out
}

/// Proxy `POST /tokenize` or `POST /detokenize` to the target XEngine replica.
async fn proxy_tokenizer_endpoint(
    st: &AppState,
    headers: &HeaderMap,
    path: &str,
    body: Body,
) -> Response {
    let raw_bytes = match axum::body::to_bytes(body, st.max_request_body_bytes).await {
        Ok(b) => b,
        Err(_) => {
            return (
                StatusCode::PAYLOAD_TOO_LARGE,
                Json(json!({
                    "error": {
                        "message": "request body exceeds maximum allowed size",
                        "type": "invalid_request_error",
                        "code": "payload_too_large"
                    }
                })),
            )
                .into_response();
        }
    };
    let requested_model = common::peek_json_model_field(&raw_bytes);
    let Some(base) = resolve_engine_base_url(st, requested_model.as_deref(), false) else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "error": {
                    "message": "no ready XEngine replica available",
                    "type": "server_error",
                    "code": "engine_unavailable"
                }
            })),
        )
            .into_response();
    };
    let url = format!("{base}{path}");
    let mut req = st
        .http
        .post(&url)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(raw_bytes);
    if let Some(rid) = headers.get("x-request-id").and_then(|v| v.to_str().ok()) {
        req = req.header("x-request-id", rid);
    }
    match req.send().await {
        Ok(resp) => relay_reqwest_response(resp).await,
        Err(err) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({
                "error": {
                    "message": format!("upstream {path} failed: {err}"),
                    "type": "server_error",
                    "code": "upstream_error"
                }
            })),
        )
            .into_response(),
    }
}

pub async fn vllm_tokenize(State(st): State<AppState>, headers: HeaderMap, body: Body) -> Response {
    proxy_tokenizer_endpoint(&st, &headers, "/tokenize", body).await
}

pub async fn vllm_detokenize(
    State(st): State<AppState>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    proxy_tokenizer_endpoint(&st, &headers, "/detokenize", body).await
}

#[derive(Debug, Default, Deserialize)]
pub struct SleepQuery {
    #[serde(default)]
    pub level: Option<u32>,
}

/// `POST /sleep?level=1` → XEngine `POST /admin/sleep`.
pub async fn vllm_sleep(State(st): State<AppState>, Query(query): Query<SleepQuery>) -> Response {
    if !st.vllm_compat.sleep_mode_enabled {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({
                "error": {
                    "message": "sleep mode is disabled; start with --enable-sleep-mode",
                    "type": "permission_error",
                    "code": "sleep_mode_disabled"
                }
            })),
        )
            .into_response();
    }
    let level = query.level.unwrap_or(1);
    let Some(base) = resolve_engine_base_url(&st, None, true) else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "error": {
                    "message": "no XEngine replica known for sleep",
                    "type": "server_error",
                    "code": "engine_unavailable"
                }
            })),
        )
            .into_response();
    };
    let url = format!("{base}/admin/sleep");
    match st
        .http
        .post(&url)
        .json(&json!({ "level": level }))
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => (
            StatusCode::OK,
            Json(json!({ "status": "sleeping", "level": level })),
        )
            .into_response(),
        Ok(resp) => relay_reqwest_response(resp).await,
        Err(err) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({
                "error": {
                    "message": format!("upstream /admin/sleep failed: {err}"),
                    "type": "server_error",
                    "code": "upstream_error"
                }
            })),
        )
            .into_response(),
    }
}

/// `POST /wake_up` → XEngine `POST /admin/wake`.
pub async fn vllm_wake_up(State(st): State<AppState>) -> Response {
    if !st.vllm_compat.sleep_mode_enabled {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({
                "error": {
                    "message": "sleep mode is disabled; start with --enable-sleep-mode",
                    "type": "permission_error",
                    "code": "sleep_mode_disabled"
                }
            })),
        )
            .into_response();
    }
    let Some(base) = resolve_engine_base_url(&st, None, true) else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "error": {
                    "message": "no XEngine replica known for wake_up",
                    "type": "server_error",
                    "code": "engine_unavailable"
                }
            })),
        )
            .into_response();
    };
    let url = format!("{base}/admin/wake");
    match st.http.post(&url).json(&json!({ "level": 1 })).send().await {
        Ok(resp) if resp.status().is_success() => (
            StatusCode::OK,
            Json(json!({ "status": "awake", "tags": Value::Null })),
        )
            .into_response(),
        Ok(resp) => relay_reqwest_response(resp).await,
        Err(err) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({
                "error": {
                    "message": format!("upstream /admin/wake failed: {err}"),
                    "type": "server_error",
                    "code": "upstream_error"
                }
            })),
        )
            .into_response(),
    }
}

/// `GET /is_sleeping` → XEngine `GET /admin/sleep` translated to `{"is_sleeping": bool}`.
pub async fn vllm_is_sleeping(State(st): State<AppState>) -> Response {
    let Some(base) = resolve_engine_base_url(&st, None, true) else {
        return (StatusCode::OK, Json(json!({ "is_sleeping": false }))).into_response();
    };
    let url = format!("{base}/admin/sleep");
    match st.http.get(&url).send().await {
        Ok(resp) if resp.status().is_success() => {
            let body: Value = resp.json().await.unwrap_or_default();
            let sleeping = body
                .get("sleeping")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            (StatusCode::OK, Json(json!({ "is_sleeping": sleeping }))).into_response()
        }
        Ok(resp) => relay_reqwest_response(resp).await,
        Err(err) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({
                "error": {
                    "message": format!("upstream /admin/sleep query failed: {err}"),
                    "type": "server_error",
                    "code": "upstream_error"
                }
            })),
        )
            .into_response(),
    }
}

/// `POST /reset_prefix_cache` → XEngine `POST /admin/reset-prefix-cache`.
pub async fn vllm_reset_prefix_cache(State(st): State<AppState>) -> Response {
    let Some(base) = resolve_engine_base_url(&st, None, false) else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "success": false })),
        )
            .into_response();
    };
    let url = format!("{base}/admin/reset-prefix-cache");
    match st.http.post(&url).send().await {
        Ok(resp) if resp.status().is_success() => {
            let body: Value = resp.json().await.unwrap_or_default();
            let success = body.get("success").and_then(Value::as_bool).unwrap_or(true);
            (StatusCode::OK, Json(json!({ "success": success }))).into_response()
        }
        Ok(resp) => relay_reqwest_response(resp).await,
        Err(err) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({
                "error": {
                    "message": format!("upstream /admin/reset-prefix-cache failed: {err}"),
                    "type": "server_error",
                    "code": "upstream_error"
                }
            })),
        )
            .into_response(),
    }
}

/// `POST /pause`, `POST /resume`, `GET /is_paused`.
pub async fn vllm_pause(State(st): State<AppState>) -> impl IntoResponse {
    st.vllm_compat.set_paused(true);
    (StatusCode::OK, Json(json!({ "is_paused": true })))
}

pub async fn vllm_resume(State(st): State<AppState>) -> impl IntoResponse {
    st.vllm_compat.set_paused(false);
    (StatusCode::OK, Json(json!({ "is_paused": false })))
}

pub async fn vllm_is_paused(State(st): State<AppState>) -> impl IntoResponse {
    (
        StatusCode::OK,
        Json(json!({ "is_paused": st.vllm_compat.is_paused() })),
    )
}

/// Render upstream vLLM Prometheus metrics (`vllm:*` with `model_name` & `engine="0"` labels)
/// derived from real Router `EndpointStats` and Gateway latency histograms.
pub fn render_vllm_compat_metrics(st: &AppState, out: &mut String) {
    let resolve_name = |model_uid: &str| -> String {
        st.router
            .as_ref()
            .and_then(|r| r.get_engine_model_name(model_uid))
            .unwrap_or_else(|| model_uid.to_owned())
    };

    if let Some(router) = st.router.as_ref() {
        let stats = router.all_stats_snapshot();
        if !stats.is_empty() {
            #[derive(Default)]
            struct Agg {
                running: Option<u64>,
                waiting: Option<u64>,
                kv_usage_sum: f64,
                kv_usage_count: u64,
                preemptions: Option<u64>,
                prefix_queries: Option<f64>,
                prefix_hits: Option<f64>,
            }
            let mut by_model: BTreeMap<String, Agg> = BTreeMap::new();
            for s in stats {
                let model_name = resolve_name(&s.model_uid);
                let agg = by_model.entry(model_name).or_default();
                if let Some(r) = s.running_requests {
                    agg.running = Some(agg.running.unwrap_or(0).saturating_add(r));
                }
                if let Some(w) = s.waiting_requests {
                    agg.waiting = Some(agg.waiting.unwrap_or(0).saturating_add(w));
                }
                if let Some(kv) = s.kv_cache_usage {
                    if kv.is_finite() {
                        agg.kv_usage_sum += kv;
                        agg.kv_usage_count += 1;
                    }
                }
                if let Some(p) = s.num_preemptions_total {
                    agg.preemptions = Some(agg.preemptions.unwrap_or(0).saturating_add(p));
                }
                if let Some(q) = s.prefix_cache_queries_total {
                    if q.is_finite() && q >= 0.0 {
                        agg.prefix_queries = Some(agg.prefix_queries.unwrap_or(0.0) + q);
                        if let Some(rate) = s.prefix_cache_hit_rate {
                            if rate.is_finite() && (0.0..=1.0).contains(&rate) {
                                agg.prefix_hits = Some(agg.prefix_hits.unwrap_or(0.0) + (q * rate));
                            }
                        }
                    }
                }
            }

            if by_model.values().any(|a| a.running.is_some()) {
                let _ = writeln!(
                    out,
                    "# HELP vllm:num_requests_running Number of requests in model execution batches.\n\
                     # TYPE vllm:num_requests_running gauge"
                );
                for (name, agg) in &by_model {
                    if let Some(v) = agg.running {
                        let esc = escape_prom_label(name);
                        let _ = writeln!(
                            out,
                            "vllm:num_requests_running{{model_name=\"{esc}\",engine=\"0\"}} {v}"
                        );
                    }
                }
            }
            if by_model.values().any(|a| a.waiting.is_some()) {
                let _ = writeln!(
                    out,
                    "# HELP vllm:num_requests_waiting Number of requests waiting to be processed.\n\
                     # TYPE vllm:num_requests_waiting gauge"
                );
                for (name, agg) in &by_model {
                    if let Some(v) = agg.waiting {
                        let esc = escape_prom_label(name);
                        let _ = writeln!(
                            out,
                            "vllm:num_requests_waiting{{model_name=\"{esc}\",engine=\"0\"}} {v}"
                        );
                    }
                }
            }
            if by_model.values().any(|a| a.kv_usage_count > 0) {
                let _ = writeln!(
                    out,
                    "# HELP vllm:kv_cache_usage_perc KV-cache usage. 1 means 100 percent usage.\n\
                     # TYPE vllm:kv_cache_usage_perc gauge"
                );
                for (name, agg) in &by_model {
                    if agg.kv_usage_count > 0 {
                        let esc = escape_prom_label(name);
                        let mean = agg.kv_usage_sum / agg.kv_usage_count as f64;
                        let _ = writeln!(
                            out,
                            "vllm:kv_cache_usage_perc{{model_name=\"{esc}\",engine=\"0\"}} {mean:.6}"
                        );
                    }
                }
            }
            if by_model.values().any(|a| a.preemptions.is_some()) {
                let _ = writeln!(
                    out,
                    "# HELP vllm:num_preemptions_total Cumulative number of preemption from the engine.\n\
                     # TYPE vllm:num_preemptions_total counter"
                );
                for (name, agg) in &by_model {
                    if let Some(v) = agg.preemptions {
                        let esc = escape_prom_label(name);
                        let _ = writeln!(
                            out,
                            "vllm:num_preemptions_total{{model_name=\"{esc}\",engine=\"0\"}} {v}"
                        );
                    }
                }
            }
            if by_model.values().any(|a| a.prefix_queries.is_some()) {
                let _ = writeln!(
                    out,
                    "# HELP vllm:prefix_cache_queries_total Number of prefix cache queries, in terms of number of queried tokens.\n\
                     # TYPE vllm:prefix_cache_queries_total counter"
                );
                for (name, agg) in &by_model {
                    if let Some(v) = agg.prefix_queries {
                        let esc = escape_prom_label(name);
                        let _ = writeln!(
                            out,
                            "vllm:prefix_cache_queries_total{{model_name=\"{esc}\",engine=\"0\"}} {v:.0}"
                        );
                    }
                }
            }
            if by_model.values().any(|a| a.prefix_hits.is_some()) {
                let _ = writeln!(
                    out,
                    "# HELP vllm:prefix_cache_hits_total Number of prefix cache hits, in terms of number of cached tokens.\n\
                     # TYPE vllm:prefix_cache_hits_total counter"
                );
                for (name, agg) in &by_model {
                    if let Some(v) = agg.prefix_hits {
                        let esc = escape_prom_label(name);
                        let _ = writeln!(
                            out,
                            "vllm:prefix_cache_hits_total{{model_name=\"{esc}\",engine=\"0\"}} {v:.0}"
                        );
                    }
                }
            }
        }
    }

    crate::metrics::render_vllm_latency_histograms(&st.metrics, &resolve_name, out);
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::{get, post};
    use axum::Router;
    use common::{
        EndpointInfo, EndpointKind, EndpointLifecycleState, EndpointStats, EndpointStatus,
        LoadObservation, ReplicaRole,
    };

    fn test_gateway_state(embedded: Arc<router::Router>, compat: VllmCompatState) -> AppState {
        let store = Arc::new(meta::MetaStoreHandle::in_memory());
        let http = reqwest::Client::builder().no_proxy().build().expect("http");
        AppState {
            _noop: Arc::new(()),
            router_base_url: String::new(),
            router: Some(embedded),
            retry_max: 0,
            retry_backoff_ms: 10,
            stage_timing: false,
            queues: None,
            http: http.clone(),
            upstream: Arc::new(common::ReqwestTransport::new(http)),
            store: store.clone(),
            auth: crate::platform_auth::build_gateway_auth(store),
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
            vllm_compat: compat,
        }
    }

    fn ready_endpoint(model_uid: &str, base_url: String) -> EndpointInfo {
        EndpointInfo {
            node_id: "attached-xengine".to_owned(),
            model_uid: model_uid.to_owned(),
            replica_id: 0,
            plan_version: 0,
            endpoint_kind: EndpointKind::NativeHttp,
            api_flavor: "openai".to_owned(),
            engine_type: Some("xengine".to_owned()),
            role: ReplicaRole::Mixed,
            base_url: Some(base_url),
            grpc_target: None,
            status: EndpointStatus::Ready,
            status_detail: None,
            last_heartbeat_ms: 0,
            lifecycle_state: Some(EndpointLifecycleState::Ready),
            render_fingerprint: None,
        }
    }

    #[tokio::test]
    async fn vllm_http_probes_tokenize_sleep_reset_and_metrics_work_end_to_end() {
        let sleeping = Arc::new(AtomicBool::new(false));
        let sleep_flag_get = sleeping.clone();
        let sleep_flag_post = sleeping.clone();
        let sleep_flag_wake = sleeping.clone();

        let mock_xengine = Router::new()
            .route(
                "/health_generate",
                get(|| async { (StatusCode::OK, Json(json!({"status": "ok"}))) }),
            )
            .route(
                "/tokenize",
                post(|Json(v): Json<Value>| async move {
                    let prompt = v["prompt"].as_str().unwrap_or("");
                    (
                        StatusCode::OK,
                        Json(json!({
                            "count": prompt.split_whitespace().count(),
                            "max_model_len": 4096,
                            "tokens": [1, 2],
                            "token_strs": Value::Null
                        })),
                    )
                }),
            )
            .route(
                "/detokenize",
                post(|| async { (StatusCode::OK, Json(json!({"prompt": "hello world"}))) }),
            )
            .route(
                "/admin/sleep",
                get(move || {
                    let f = sleep_flag_get.clone();
                    async move {
                        Json(json!({
                            "enabled": true,
                            "sleeping": f.load(Ordering::Acquire),
                            "phase": if f.load(Ordering::Acquire) { "sleeping" } else { "ready" }
                        }))
                    }
                })
                .post(move || {
                    let f = sleep_flag_post.clone();
                    async move {
                        f.store(true, Ordering::Release);
                        (
                            StatusCode::OK,
                            Json(json!({"status": "sleeping", "level": 1})),
                        )
                    }
                }),
            )
            .route(
                "/admin/wake",
                post(move || {
                    let f = sleep_flag_wake.clone();
                    async move {
                        f.store(false, Ordering::Release);
                        (StatusCode::OK, Json(json!({"status": "ready", "level": 1})))
                    }
                }),
            )
            .route(
                "/admin/reset-prefix-cache",
                post(|| async {
                    (
                        StatusCode::OK,
                        Json(json!({"success": true, "evicted_pages": 12})),
                    )
                }),
            );

        let xe_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock xe");
        let xe_addr = xe_listener.local_addr().expect("xe addr");
        tokio::spawn(async move {
            let _ = axum::serve(xe_listener, mock_xengine).await;
        });

        let embedded = router::Router::new();
        embedded.set_model_mapping("qwen-prod", "Qwen/Qwen3-32B");
        embedded.upsert_endpoint(ready_endpoint("qwen-prod", format!("http://{xe_addr}")));
        embedded.upsert_stats(EndpointStats {
            model_uid: "qwen-prod".to_owned(),
            replica_id: 0,
            last_updated_ms: 1,
            pending_requests: Some(5),
            load_observation: LoadObservation::Fresh,
            waiting_requests: Some(2),
            running_requests: Some(3),
            prefix_cache_hit_rate: Some(0.75),
            prompt_cache_hit_rate: None,
            kv_cache_usage: Some(0.42),
            prefix_cache_queries_total: Some(1000.0),
            num_preemptions_total: Some(1),
            workload: None,
        });

        let compat = VllmCompatState {
            compat_enabled: true,
            sleep_mode_enabled: true,
            world_size: 8,
            model_aliases: vec!["qwen-alias".to_owned()],
            ..VllmCompatState::default()
        };
        let st = test_gateway_state(embedded.clone(), compat);
        st.metrics.observe_ttft("qwen-prod", 0.12);
        st.metrics.observe_e2e_latency("qwen-prod", 1.5);

        let gw_app = Router::new()
            .route("/health", get(vllm_health))
            .route("/ready", get(vllm_ready))
            .route("/readyz", get(vllm_ready))
            .route("/ping", get(vllm_ready).post(vllm_ready))
            .route("/health_generate", get(vllm_health_generate))
            .route("/version", get(vllm_version))
            .route("/load", get(vllm_load))
            .route("/get_world_size", get(vllm_get_world_size))
            .route("/tokenize", post(vllm_tokenize))
            .route("/detokenize", post(vllm_detokenize))
            .route("/sleep", post(vllm_sleep))
            .route("/wake_up", post(vllm_wake_up))
            .route("/is_sleeping", get(vllm_is_sleeping))
            .route("/reset_prefix_cache", post(vllm_reset_prefix_cache))
            .route("/pause", post(vllm_pause))
            .route("/resume", post(vllm_resume))
            .route("/is_paused", get(vllm_is_paused))
            .route("/v1/models", get(crate::handlers::list_models))
            .route("/metrics", get(crate::metrics::metrics_handler))
            .with_state(st);

        let gw_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind gw");
        let gw_addr = gw_listener.local_addr().expect("gw addr");
        tokio::spawn(async move {
            let _ = axum::serve(gw_listener, gw_app).await;
        });
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("client");
        let base = format!("http://{gw_addr}");

        assert_eq!(
            client
                .get(format!("{base}/health"))
                .send()
                .await
                .expect("h")
                .status(),
            200
        );
        assert_eq!(
            client
                .get(format!("{base}/readyz"))
                .send()
                .await
                .expect("r")
                .status(),
            200
        );
        assert_eq!(
            client
                .post(format!("{base}/ping"))
                .send()
                .await
                .expect("p")
                .status(),
            200
        );
        assert_eq!(
            client
                .get(format!("{base}/health_generate"))
                .send()
                .await
                .expect("hg")
                .status(),
            200
        );

        let ver: Value = client
            .get(format!("{base}/version"))
            .send()
            .await
            .expect("v")
            .json()
            .await
            .expect("j");
        assert!(ver["version"].as_str().is_some());

        let load: Value = client
            .get(format!("{base}/load"))
            .send()
            .await
            .expect("l")
            .json()
            .await
            .expect("j");
        assert_eq!(load["server_load"], 5);

        let ws: Value = client
            .get(format!("{base}/get_world_size"))
            .send()
            .await
            .expect("w")
            .json()
            .await
            .expect("j");
        assert_eq!(ws["world_size"], 8);

        let tok: Value = client
            .post(format!("{base}/tokenize"))
            .json(&json!({"prompt": "hello world"}))
            .send()
            .await
            .expect("tok")
            .json()
            .await
            .expect("j");
        assert_eq!(tok["count"], 2);

        let detok: Value = client
            .post(format!("{base}/detokenize"))
            .json(&json!({"tokens": [1, 2]}))
            .send()
            .await
            .expect("detok")
            .json()
            .await
            .expect("j");
        assert_eq!(detok["prompt"], "hello world");

        let reset: Value = client
            .post(format!("{base}/reset_prefix_cache"))
            .send()
            .await
            .expect("reset")
            .json()
            .await
            .expect("j");
        assert_eq!(reset["success"], true);

        // Sleep -> remove endpoint from router (simulating /ready 503 during sleep) ->
        // /is_sleeping and /wake_up must STILL reach the remembered XEngine URL!
        let slp: Value = client
            .post(format!("{base}/sleep?level=1"))
            .send()
            .await
            .expect("sleep")
            .json()
            .await
            .expect("j");
        assert_eq!(slp["status"], "sleeping");
        embedded.remove_endpoint("qwen-prod", 0);
        assert_eq!(
            client
                .get(format!("{base}/health"))
                .send()
                .await
                .expect("h503")
                .status(),
            503
        );
        let is_slp: Value = client
            .get(format!("{base}/is_sleeping"))
            .send()
            .await
            .expect("is_slp")
            .json()
            .await
            .expect("j");
        assert_eq!(is_slp["is_sleeping"], true);
        let wake: Value = client
            .post(format!("{base}/wake_up"))
            .send()
            .await
            .expect("wake")
            .json()
            .await
            .expect("j");
        assert_eq!(wake["status"], "awake");

        // Pause / resume reflects on /is_paused and /ready.
        embedded.upsert_endpoint(ready_endpoint("qwen-prod", format!("http://{xe_addr}")));
        client
            .post(format!("{base}/pause"))
            .send()
            .await
            .expect("pause");
        assert_eq!(
            client
                .get(format!("{base}/ready"))
                .send()
                .await
                .expect("r503")
                .status(),
            503
        );
        let paused: Value = client
            .get(format!("{base}/is_paused"))
            .send()
            .await
            .expect("ip")
            .json()
            .await
            .expect("j");
        assert_eq!(paused["is_paused"], true);
        client
            .post(format!("{base}/resume"))
            .send()
            .await
            .expect("resume");
        assert_eq!(
            client
                .get(format!("{base}/ready"))
                .send()
                .await
                .expect("r200")
                .status(),
            200
        );

        // Prometheus /metrics must expose vllm:* metrics with model_name="Qwen/Qwen3-32B".
        let metrics_text = client
            .get(format!("{base}/metrics"))
            .send()
            .await
            .expect("metrics")
            .text()
            .await
            .expect("text");
        assert!(metrics_text
            .contains("vllm:num_requests_running{model_name=\"Qwen/Qwen3-32B\",engine=\"0\"} 3"));
        assert!(metrics_text
            .contains("vllm:num_requests_waiting{model_name=\"Qwen/Qwen3-32B\",engine=\"0\"} 2"));
        assert!(metrics_text.contains(
            "vllm:kv_cache_usage_perc{model_name=\"Qwen/Qwen3-32B\",engine=\"0\"} 0.420000"
        ));
        assert!(metrics_text.contains(
            "vllm:prefix_cache_queries_total{model_name=\"Qwen/Qwen3-32B\",engine=\"0\"} 1000"
        ));
        assert!(metrics_text.contains(
            "vllm:prefix_cache_hits_total{model_name=\"Qwen/Qwen3-32B\",engine=\"0\"} 750"
        ));
        assert!(metrics_text
            .contains("vllm:num_preemptions_total{model_name=\"Qwen/Qwen3-32B\",engine=\"0\"} 1"));
        assert!(metrics_text.contains(
            "vllm:time_to_first_token_seconds_count{model_name=\"Qwen/Qwen3-32B\",engine=\"0\"} 1"
        ));
        assert!(metrics_text.contains(
            "vllm:e2e_request_latency_seconds_count{model_name=\"Qwen/Qwen3-32B\",engine=\"0\"} 1"
        ));
    }
}
