use std::sync::atomic::{AtomicU64, Ordering};

use crate::state::AppState;
use axum::{
    body::Body,
    extract::State,
    http::Request,
    middleware::Next,
    response::{IntoResponse, Response},
};

#[derive(Debug)]
pub struct Histogram {
    bounds: &'static [f64],
    counts: Vec<AtomicU64>,
    sum_micros: AtomicU64,
    total_count: AtomicU64,
}

const E2E_BOUNDS: &[f64] = &[
    0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0, 120.0, 300.0,
];
const TTFT_BOUNDS: &[f64] = &[0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0];
const TPOT_BOUNDS: &[f64] = &[0.005, 0.01, 0.02, 0.035, 0.05, 0.075, 0.1, 0.2, 0.5, 1.0];

impl Histogram {
    fn new(bounds: &'static [f64]) -> Self {
        let counts = (0..=bounds.len()).map(|_| AtomicU64::new(0)).collect();
        Self {
            bounds,
            counts,
            sum_micros: AtomicU64::new(0),
            total_count: AtomicU64::new(0),
        }
    }

    pub fn observe(&self, seconds: f64) {
        let micros = (seconds * 1_000_000.0).max(0.0) as u64;
        self.sum_micros.fetch_add(micros, Ordering::Relaxed);
        self.total_count.fetch_add(1, Ordering::Relaxed);
        for (i, &b) in self.bounds.iter().enumerate() {
            if seconds <= b {
                self.counts[i].fetch_add(1, Ordering::Relaxed);
            }
        }
        self.counts[self.bounds.len()].fetch_add(1, Ordering::Relaxed);
    }

    fn render_for_model(&self, name: &str, model_uid: &str, out: &mut String) {
        use std::fmt::Write;
        for (i, &b) in self.bounds.iter().enumerate() {
            let c = self.counts[i].load(Ordering::Relaxed);
            let _ = writeln!(
                out,
                "{name}_bucket{{model_uid=\"{model_uid}\",le=\"{b}\"}} {c}"
            );
        }
        let inf = self.counts[self.bounds.len()].load(Ordering::Relaxed);
        let _ = writeln!(
            out,
            "{name}_bucket{{model_uid=\"{model_uid}\",le=\"+Inf\"}} {inf}"
        );
        let sum_secs = self.sum_micros.load(Ordering::Relaxed) as f64 / 1_000_000.0;
        let count = self.total_count.load(Ordering::Relaxed);
        let _ = writeln!(out, "{name}_sum{{model_uid=\"{model_uid}\"}} {sum_secs:.6}");
        let _ = writeln!(out, "{name}_count{{model_uid=\"{model_uid}\"}} {count}");
    }
}

type ModelHistograms =
    std::sync::RwLock<std::collections::BTreeMap<String, std::sync::Arc<Histogram>>>;

fn observe_model_histogram(
    map: &ModelHistograms,
    bounds: &'static [f64],
    model_uid: &str,
    seconds: f64,
) {
    if let Ok(guard) = map.read() {
        if let Some(h) = guard.get(model_uid) {
            h.observe(seconds);
            return;
        }
    }
    if let Ok(mut guard) = map.write() {
        let h = guard
            .entry(model_uid.to_string())
            .or_insert_with(|| std::sync::Arc::new(Histogram::new(bounds)))
            .clone();
        drop(guard);
        h.observe(seconds);
    }
}

fn render_model_histograms(map: &ModelHistograms, name: &str, help: &str, out: &mut String) {
    use std::fmt::Write;
    let Ok(guard) = map.read() else {
        return;
    };
    if guard.is_empty() {
        return;
    }
    let _ = writeln!(out, "# HELP {name} {help}");
    let _ = writeln!(out, "# TYPE {name} histogram");
    for (model_uid, hist) in guard.iter() {
        hist.render_for_model(name, model_uid, out);
    }
}

#[derive(Debug, Default)]
pub struct Metrics {
    pub requests_total: AtomicU64,
    pub requests_inflight: AtomicU64,
    pub status_2xx: AtomicU64,
    pub status_4xx: AtomicU64,
    pub status_5xx: AtomicU64,
    pub auth_missing: AtomicU64,
    pub auth_invalid: AtomicU64,
    pub auth_forbidden: AtomicU64,
    pub auth_rate_limited: AtomicU64,
    /// Low-cardinality tenant denials by reason (never label by tenant_id).
    pub tenant_denied_rps: AtomicU64,
    pub tenant_denied_concurrency: AtomicU64,
    pub tenant_denied_model: AtomicU64,
    pub tenant_denied_token_budget: AtomicU64,
    pub tenant_denied_disabled: AtomicU64,
    pub tenant_denied_pin_admission: AtomicU64,
    pub request_too_large_total: AtomicU64,
    pub upstream_error_connect_total: AtomicU64,
    pub upstream_error_5xx_total: AtomicU64,
    pub upstream_error_timeout_total: AtomicU64,
    pub upstream_error_other_total: AtomicU64,
    /// Embedded-mode upstream retries (parity with nebula_router_retry_total).
    pub retry_total: AtomicU64,
    pub retry_success_total: AtomicU64,
    pub hint_received_total: AtomicU64,
    pub hint_forwarded_total: AtomicU64,
    pub hint_rejected_total: AtomicU64,
    pub hint_untrusted_total: AtomicU64,
    /// Tenant quota lookups that failed and fell back to "serve without quota".
    /// Non-zero means the hot-path MetaStore read is degraded — treat it as an alarm.
    pub tenant_lookup_failed_total: AtomicU64,
    /// Client disconnect / explicit abort — not counted as 5xx error budget.
    pub requests_aborted_total: AtomicU64,
    /// Streams that ended with an upstream error before `[DONE]` (truncated 200).
    pub upstream_stream_error_total: AtomicU64,
    /// Embedded mode: requests retried on another replica because no first byte arrived
    /// within the budget (pre-first-byte commitment, issue #42).
    pub first_byte_retry_total: AtomicU64,
    /// Engine queue admission denials by low-cardinality reason.
    pub queue_denied_full_total: AtomicU64,
    pub queue_denied_tenant_total: AtomicU64,
    pub queue_denied_timeout_total: AtomicU64,
    /// Session ID resolutions by low-cardinality source (`header`, `fallback_header`, `body`).
    pub session_extracted_header_total: AtomicU64,
    pub session_extracted_fallback_header_total: AtomicU64,
    pub session_extracted_body_total: AtomicU64,
    pub e2e_latency: ModelHistograms,
    pub ttft: ModelHistograms,
    pub tpot: ModelHistograms,
}

impl Metrics {
    pub fn observe_e2e_latency(&self, model_uid: &str, seconds: f64) {
        observe_model_histogram(&self.e2e_latency, E2E_BOUNDS, model_uid, seconds);
    }

    pub fn observe_ttft(&self, model_uid: &str, seconds: f64) {
        observe_model_histogram(&self.ttft, TTFT_BOUNDS, model_uid, seconds);
    }

    pub fn observe_tpot(&self, model_uid: &str, seconds: f64) {
        observe_model_histogram(&self.tpot, TPOT_BOUNDS, model_uid, seconds);
    }

    pub fn record_session_extracted(&self, source: common::SessionIdSource) {
        match source {
            common::SessionIdSource::PrimaryHeader => {
                self.session_extracted_header_total
                    .fetch_add(1, Ordering::Relaxed);
            }
            common::SessionIdSource::FallbackHeader => {
                self.session_extracted_fallback_header_total
                    .fetch_add(1, Ordering::Relaxed);
            }
            common::SessionIdSource::BodyField => {
                self.session_extracted_body_total
                    .fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    pub fn record_tenant_deny(&self, code: &str) {
        match code {
            "tenant_rps_exceeded" => {
                self.tenant_denied_rps.fetch_add(1, Ordering::Relaxed);
                self.auth_rate_limited.fetch_add(1, Ordering::Relaxed);
            }
            "tenant_concurrency_exceeded" => {
                self.tenant_denied_concurrency
                    .fetch_add(1, Ordering::Relaxed);
            }
            "tenant_model_denied" => {
                self.tenant_denied_model.fetch_add(1, Ordering::Relaxed);
            }
            "tenant_token_budget_exceeded" => {
                self.tenant_denied_token_budget
                    .fetch_add(1, Ordering::Relaxed);
            }
            "tenant_disabled" => {
                self.tenant_denied_disabled.fetch_add(1, Ordering::Relaxed);
            }
            "tenant_pin_admission_exceeded" => {
                self.tenant_denied_pin_admission
                    .fetch_add(1, Ordering::Relaxed);
            }
            _ => {}
        }
    }

    pub fn record_queue_deny(&self, code: &str) {
        match code {
            "tenant_queue_full" => self
                .queue_denied_tenant_total
                .fetch_add(1, Ordering::Relaxed),
            "queue_timeout" => self
                .queue_denied_timeout_total
                .fetch_add(1, Ordering::Relaxed),
            _ => self.queue_denied_full_total.fetch_add(1, Ordering::Relaxed),
        };
    }

    pub fn record_upstream_error(&self, kind: &str) {
        match kind {
            "connect" => {
                self.upstream_error_connect_total
                    .fetch_add(1, Ordering::Relaxed);
            }
            "timeout" => {
                self.upstream_error_timeout_total
                    .fetch_add(1, Ordering::Relaxed);
            }
            "upstream_5xx" => {
                self.upstream_error_5xx_total
                    .fetch_add(1, Ordering::Relaxed);
            }
            _ => {
                self.upstream_error_other_total
                    .fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

pub fn render_metrics(metrics: &Metrics) -> String {
    let mut body = String::new();

    body.push_str(&format!(
        "# HELP nebula_gateway_requests_total Total requests handled by gateway.\n\
         # TYPE nebula_gateway_requests_total counter\n\
         nebula_gateway_requests_total {}\n",
        metrics.requests_total.load(Ordering::Relaxed),
    ));
    body.push_str(&format!(
        "# HELP nebula_gateway_requests_inflight Currently in-flight requests.\n\
         # TYPE nebula_gateway_requests_inflight gauge\n\
         nebula_gateway_requests_inflight {}\n",
        metrics.requests_inflight.load(Ordering::Relaxed),
    ));
    body.push_str(&format!(
        "# HELP nebula_gateway_responses_2xx Total 2xx responses.\n\
         # TYPE nebula_gateway_responses_2xx counter\n\
         nebula_gateway_responses_2xx {}\n",
        metrics.status_2xx.load(Ordering::Relaxed),
    ));
    body.push_str(&format!(
        "# HELP nebula_gateway_responses_4xx Total 4xx responses.\n\
         # TYPE nebula_gateway_responses_4xx counter\n\
         nebula_gateway_responses_4xx {}\n",
        metrics.status_4xx.load(Ordering::Relaxed),
    ));
    body.push_str(&format!(
        "# HELP nebula_gateway_responses_5xx Total 5xx responses.\n\
         # TYPE nebula_gateway_responses_5xx counter\n\
         nebula_gateway_responses_5xx {}\n",
        metrics.status_5xx.load(Ordering::Relaxed),
    ));
    body.push_str(&format!(
        "# HELP nebula_gateway_first_byte_retry_total Requests retried because no first byte arrived in time (embedded mode).\n\
         # TYPE nebula_gateway_first_byte_retry_total counter\n\
         nebula_gateway_first_byte_retry_total {}\n",
        metrics.first_byte_retry_total.load(Ordering::Relaxed),
    ));
    body.push_str(&format!(
        "# HELP nebula_gateway_upstream_stream_error_total Streams ended by an upstream error before [DONE] (client sees a truncated 200).\n\
         # TYPE nebula_gateway_upstream_stream_error_total counter\n\
         nebula_gateway_upstream_stream_error_total {}\n",
        metrics.upstream_stream_error_total.load(Ordering::Relaxed),
    ));
    body.push_str(&format!(
        "# HELP nebula_gateway_auth_missing Requests with missing auth credentials.\n\
         # TYPE nebula_gateway_auth_missing counter\n\
         nebula_gateway_auth_missing {}\n",
        metrics.auth_missing.load(Ordering::Relaxed),
    ));
    body.push_str(&format!(
        "# HELP nebula_gateway_auth_invalid Requests with invalid auth credentials.\n\
         # TYPE nebula_gateway_auth_invalid counter\n\
         nebula_gateway_auth_invalid {}\n",
        metrics.auth_invalid.load(Ordering::Relaxed),
    ));
    body.push_str(&format!(
        "# HELP nebula_gateway_auth_forbidden Requests denied due to insufficient permissions.\n\
         # TYPE nebula_gateway_auth_forbidden counter\n\
         nebula_gateway_auth_forbidden {}\n",
        metrics.auth_forbidden.load(Ordering::Relaxed),
    ));
    body.push_str(&format!(
        "# HELP nebula_gateway_auth_rate_limited Requests rejected due to rate limiting.\n\
         # TYPE nebula_gateway_auth_rate_limited counter\n\
         nebula_gateway_auth_rate_limited {}\n",
        metrics.auth_rate_limited.load(Ordering::Relaxed),
    ));
    body.push_str(
        "# HELP nebula_gateway_tenant_denied_total Tenant quota denials by reason (no tenant_id label).\n\
         # TYPE nebula_gateway_tenant_denied_total counter\n",
    );
    body.push_str(&format!(
        "nebula_gateway_tenant_denied_total{{reason=\"rps\"}} {}\n",
        metrics.tenant_denied_rps.load(Ordering::Relaxed),
    ));
    body.push_str(&format!(
        "nebula_gateway_tenant_denied_total{{reason=\"concurrency\"}} {}\n",
        metrics.tenant_denied_concurrency.load(Ordering::Relaxed),
    ));
    body.push_str(&format!(
        "nebula_gateway_tenant_denied_total{{reason=\"model\"}} {}\n",
        metrics.tenant_denied_model.load(Ordering::Relaxed),
    ));
    body.push_str(&format!(
        "nebula_gateway_tenant_denied_total{{reason=\"token_budget\"}} {}\n",
        metrics.tenant_denied_token_budget.load(Ordering::Relaxed),
    ));
    body.push_str(&format!(
        "nebula_gateway_tenant_denied_total{{reason=\"disabled\"}} {}\n",
        metrics.tenant_denied_disabled.load(Ordering::Relaxed),
    ));
    body.push_str(&format!(
        "nebula_gateway_tenant_denied_total{{reason=\"pin_admission\"}} {}\n",
        metrics.tenant_denied_pin_admission.load(Ordering::Relaxed),
    ));
    body.push_str(&format!(
        "# HELP nebula_gateway_request_too_large_total Requests rejected due to max body size.\n\
         # TYPE nebula_gateway_request_too_large_total counter\n\
         nebula_gateway_request_too_large_total {}\n",
        metrics.request_too_large_total.load(Ordering::Relaxed),
    ));
    body.push_str(
        "# HELP nebula_gateway_session_id_extracted_total Session IDs resolved at Gateway ingress by source.\n\
         # TYPE nebula_gateway_session_id_extracted_total counter\n",
    );
    body.push_str(&format!(
        "nebula_gateway_session_id_extracted_total{{source=\"header\"}} {}\n",
        metrics
            .session_extracted_header_total
            .load(Ordering::Relaxed),
    ));
    body.push_str(&format!(
        "nebula_gateway_session_id_extracted_total{{source=\"fallback_header\"}} {}\n",
        metrics
            .session_extracted_fallback_header_total
            .load(Ordering::Relaxed),
    ));
    body.push_str(&format!(
        "nebula_gateway_session_id_extracted_total{{source=\"body\"}} {}\n",
        metrics.session_extracted_body_total.load(Ordering::Relaxed),
    ));
    body.push_str("# HELP nebula_gateway_upstream_error_total Upstream proxy errors by kind.\n# TYPE nebula_gateway_upstream_error_total counter\n");
    body.push_str(&format!(
        "nebula_gateway_upstream_error_total{{kind=\"connect\"}} {}\n",
        metrics.upstream_error_connect_total.load(Ordering::Relaxed),
    ));
    body.push_str(&format!(
        "nebula_gateway_upstream_error_total{{kind=\"timeout\"}} {}\n",
        metrics.upstream_error_timeout_total.load(Ordering::Relaxed),
    ));
    body.push_str(&format!(
        "nebula_gateway_upstream_error_total{{kind=\"upstream_5xx\"}} {}\n",
        metrics.upstream_error_5xx_total.load(Ordering::Relaxed),
    ));
    body.push_str(&format!(
        "nebula_gateway_upstream_error_total{{kind=\"other\"}} {}\n",
        metrics.upstream_error_other_total.load(Ordering::Relaxed),
    ));
    body.push_str(&format!(
        "# HELP nebula_gateway_retry_total Upstream retries after 5xx/transport error (embedded router).\n\
         # TYPE nebula_gateway_retry_total counter\n\
         nebula_gateway_retry_total {}\n",
        metrics.retry_total.load(Ordering::Relaxed),
    ));
    body.push_str(&format!(
        "# HELP nebula_gateway_retry_success_total Retried requests that eventually succeeded.\n\
         # TYPE nebula_gateway_retry_success_total counter\n\
         nebula_gateway_retry_success_total {}\n",
        metrics.retry_success_total.load(Ordering::Relaxed),
    ));
    body.push_str(
        "# HELP nebula_gateway_hint_total Hint processing counters by stage.\n\
         # TYPE nebula_gateway_hint_total counter\n",
    );
    body.push_str(&format!(
        "nebula_gateway_hint_total{{stage=\"received\"}} {}\n",
        metrics.hint_received_total.load(Ordering::Relaxed),
    ));
    body.push_str(&format!(
        "nebula_gateway_hint_total{{stage=\"forwarded\"}} {}\n",
        metrics.hint_forwarded_total.load(Ordering::Relaxed),
    ));
    body.push_str(&format!(
        "nebula_gateway_hint_total{{stage=\"rejected\"}} {}\n",
        metrics.hint_rejected_total.load(Ordering::Relaxed),
    ));
    body.push_str(
        "# HELP nebula_gateway_tenant_lookup_failed_total Tenant quota reads that failed;\
         \n# TYPE nebula_gateway_tenant_lookup_failed_total counter\n",
    );
    body.push_str(&format!(
        "nebula_gateway_tenant_lookup_failed_total {}\n",
        metrics.tenant_lookup_failed_total.load(Ordering::Relaxed),
    ));
    body.push_str(&format!(
        "nebula_gateway_hint_total{{stage=\"untrusted\"}} {}\n",
        metrics.hint_untrusted_total.load(Ordering::Relaxed),
    ));
    body.push_str(&format!(
        "# HELP nebula_gateway_requests_aborted_total Client disconnect/abort (excluded from 5xx error budget).\n\
         # TYPE nebula_gateway_requests_aborted_total counter\n\
         nebula_gateway_requests_aborted_total {}\n",
        metrics.requests_aborted_total.load(Ordering::Relaxed),
    ));
    body.push_str(
        "# HELP nebula_gateway_queue_denied_total Engine queue admission denials by reason.\n\
         # TYPE nebula_gateway_queue_denied_total counter\n",
    );
    body.push_str(&format!(
        "nebula_gateway_queue_denied_total{{reason=\"queue_full\"}} {}\n",
        metrics.queue_denied_full_total.load(Ordering::Relaxed),
    ));
    body.push_str(&format!(
        "nebula_gateway_queue_denied_total{{reason=\"tenant_queue_full\"}} {}\n",
        metrics.queue_denied_tenant_total.load(Ordering::Relaxed),
    ));
    body.push_str(&format!(
        "nebula_gateway_queue_denied_total{{reason=\"queue_timeout\"}} {}\n",
        metrics.queue_denied_timeout_total.load(Ordering::Relaxed),
    ));

    render_model_histograms(
        &metrics.e2e_latency,
        "nebula_route_latency_seconds",
        "End-to-end request duration in seconds.",
        &mut body,
    );
    render_model_histograms(
        &metrics.ttft,
        "nebula_route_ttft_seconds",
        "Time to first response byte in seconds.",
        &mut body,
    );
    render_model_histograms(
        &metrics.tpot,
        "nebula_route_tpot_seconds",
        "Mean time per output token (inter-chunk decode latency) in seconds for streaming responses.",
        &mut body,
    );

    body
}

/// Embedded mode: expose the in-process Router's counters using the same metric
/// names as a standalone `nebula-router`, so existing dashboards keep working.
pub fn render_router_metrics(router: &router::Router) -> String {
    use std::fmt::Write as _;
    let mut body = String::new();
    let (ok, failed) = router.agent_retention_sync_stats();
    let _ = writeln!(body, "nebula_router_agent_retention_sync_ok_total {ok}");
    let _ = writeln!(
        body,
        "nebula_router_agent_retention_sync_failed_total {failed}"
    );
    let _ = writeln!(
        body,
        "nebula_router_prefix_index_entries {}",
        router.prefix_index_entries()
    );
    let _ = writeln!(
        body,
        "# HELP nebula_router_route_stale_stats_dropped_total stale routing stats dropped at route-time freshness gate.\n\
         # TYPE nebula_router_route_stale_stats_dropped_total counter\n\
         nebula_router_route_stale_stats_dropped_total {}",
        router.route_stale_stats_dropped_total()
    );
    let _ = writeln!(
        body,
        "# HELP nebula_router_route_circuit_skipped_total candidates skipped due to open endpoint circuit breaker.\n\
         # TYPE nebula_router_route_circuit_skipped_total counter\n\
         nebula_router_route_circuit_skipped_total {}",
        router.route_circuit_skipped_total()
    );
    let _ = writeln!(
        body,
        "# HELP nebula_router_circuit_open_total endpoint circuit breaker openings.\n\
         # TYPE nebula_router_circuit_open_total counter\n\
         nebula_router_circuit_open_total {}",
        router.circuit_open_total()
    );
    let _ = writeln!(
        body,
        "# HELP nebula_router_affinity_hit_total Affinity/hint hits by kind.\n\
         # TYPE nebula_router_affinity_hit_total counter\n\
         nebula_router_affinity_hit_total{{kind=\"session\"}} {}\n\
         nebula_router_affinity_hit_total{{kind=\"prefix_hint\"}} {}",
        router.session_affinity_hit_total(),
        router.prefix_hint_hit_total()
    );
    let _ = writeln!(
        body,
        "# HELP nebula_router_session_affinity_spillover_total Sticky session turns that escaped an overloaded or congested anchor replica.\n\
         # TYPE nebula_router_session_affinity_spillover_total counter\n\
         nebula_router_session_affinity_spillover_total {}",
        router.session_affinity_spillover_total()
    );
    let _ = writeln!(
        body,
        "# HELP nebula_router_hint_total Hint lifecycle counters by stage.\n\
         # TYPE nebula_router_hint_total counter\n\
         nebula_router_hint_total{{stage=\"received\"}} {}\n\
         nebula_router_hint_total{{stage=\"adopted\"}} {}\n\
         nebula_router_hint_total{{stage=\"conflict_rejected\"}} {}\n\
         nebula_router_hint_total{{stage=\"expired\"}} {}\n\
         nebula_router_hint_total{{stage=\"stale_degraded\"}} {}",
        router.hint_received_total(),
        router.hint_adopted_total(),
        router.hint_conflict_rejected_total(),
        router.hint_expired_total(),
        router.hint_stale_degraded_total()
    );
    let pre_fb = router.stage_fallback_total("prefill");
    let dec_fb = router.stage_fallback_total("decode");
    let _ = writeln!(
        body,
        "# HELP nebula_router_stage_fallback_total pd_split stage pool empty fallbacks by stage.\n\
         # TYPE nebula_router_stage_fallback_total counter\n\
         nebula_router_stage_fallback_total{{stage=\"prefill\"}} {pre_fb}\n\
         nebula_router_stage_fallback_total{{stage=\"decode\"}} {dec_fb}"
    );
    let _ = writeln!(
        body,
        "# HELP nebula_router_stage_prefill_spillover_total pd_split cold requests spilled over from a saturated Prefill pool to an idle Decode pool.\n\
         # TYPE nebula_router_stage_prefill_spillover_total counter\n\
         nebula_router_stage_prefill_spillover_total {}",
        router.stage_prefill_spillover_total()
    );
    let _ = writeln!(
        body,
        "# HELP nebula_router_saved_prefill_tokens_total Prefill tokens the served replica already held (cache-hit savings).\n\
         # TYPE nebula_router_saved_prefill_tokens_total counter"
    );
    for (model, tokens) in router.saved_prefill_tokens_by_model() {
        let _ = writeln!(
            body,
            "nebula_router_saved_prefill_tokens_total{{model_uid=\"{model}\"}} {tokens}"
        );
    }
    let _ = writeln!(
        body,
        "# HELP nebula_router_routed_prompt_tokens_total Tokenized prompt tokens evaluated on the routing path.\n\
         # TYPE nebula_router_routed_prompt_tokens_total counter"
    );
    for (model, tokens) in router.routed_prompt_tokens_by_model() {
        let _ = writeln!(
            body,
            "nebula_router_routed_prompt_tokens_total{{model_uid=\"{model}\"}} {tokens}"
        );
    }
    let _ = writeln!(
        body,
        "# HELP nebula_router_pd_short_bypass_total pd_split short prompts (< NEBULA_PD_BYPASS_TOKENS) bypassed directly to Decode pool.\n\
         # TYPE nebula_router_pd_short_bypass_total counter\n\
         nebula_router_pd_short_bypass_total {}",
        router.pd_short_bypass_total()
    );
    let _ = writeln!(
        body,
        "# HELP nebula_router_pd_decode_local_hit_total pd_split warm requests served by a Decode replica that already holds the prefix in local GPU VRAM.\n\
         # TYPE nebula_router_pd_decode_local_hit_total counter\n\
         nebula_router_pd_decode_local_hit_total {}",
        router.pd_decode_local_hit_total()
    );
    let (pd_lookups, pd_warm) = router.pd_lookup_stats();
    let _ = writeln!(
        body,
        "# HELP nebula_router_pd_lookup_total Nebula KV manager /v1/kv/lookup queries for pd_split warm detection.\n\
         # TYPE nebula_router_pd_lookup_total counter\n\
         nebula_router_pd_lookup_total {pd_lookups}\n\
         # HELP nebula_router_pd_lookup_warm_total Nebula KV manager /v1/kv/lookup hits that routed to decode.\n\
         # TYPE nebula_router_pd_lookup_warm_total counter\n\
         nebula_router_pd_lookup_warm_total {pd_warm}"
    );
    let _ = writeln!(
        body,
        "# HELP nebula_router_tool_pause_marked_total Sessions marked in tool-pause after tool_calls.\n\
         # TYPE nebula_router_tool_pause_marked_total counter\n\
         nebula_router_tool_pause_marked_total {}",
        router.tool_pause_marked_total()
    );
    let _ = writeln!(
        body,
        "# HELP nebula_router_tool_continuation_hit_total Tool-continuation turns matched against active tool-pause leases.\n\
         # TYPE nebula_router_tool_continuation_hit_total counter\n\
         nebula_router_tool_continuation_hit_total {}",
        router.tool_continuation_hit_total()
    );
    let (pin_ok, pin_failed, pin_skipped, pin_tokens) = router.tool_pause_pin_stats();
    let _ = writeln!(
        body,
        "# HELP nebula_router_tool_pause_pin_total Tool-Pause L1 pins issued to Nebula KV manager /v1/kv/pin (result=ok|failed|skipped).\n\
         # TYPE nebula_router_tool_pause_pin_total counter\n\
         nebula_router_tool_pause_pin_total{{result=\"ok\"}} {pin_ok}\n\
         nebula_router_tool_pause_pin_total{{result=\"failed\"}} {pin_failed}\n\
         nebula_router_tool_pause_pin_total{{result=\"skipped\"}} {pin_skipped}\n\
         # HELP nebula_router_tool_pause_pinned_tokens_total L1 tokens actually pinned by Tool-Pause leases.\n\
         # TYPE nebula_router_tool_pause_pinned_tokens_total counter\n\
         nebula_router_tool_pause_pinned_tokens_total {pin_tokens}"
    );
    body
}
/// Per-model engine-queue gauges when queue admission is enabled.
fn render_queue_metrics(queues: &common::queue::EngineQueues) -> String {
    use std::fmt::Write as _;
    let mut body = String::new();
    let _ = writeln!(
        body,
        "# HELP nebula_gateway_queue_inflight In-flight requests per model (engine queue).\n\
         # TYPE nebula_gateway_queue_inflight gauge"
    );
    let _ = writeln!(
        body,
        "# HELP nebula_gateway_queue_depth Waiting requests per model (engine queue).\n\
         # TYPE nebula_gateway_queue_depth gauge"
    );
    let _ = writeln!(
        body,
        "# HELP nebula_gateway_queue_admitted_continuation_total Tool-continuation requests admitted with priority headroom.\n\
         # TYPE nebula_gateway_queue_admitted_continuation_total counter"
    );
    for (model, q) in queues.snapshot() {
        let _ = writeln!(
            body,
            "nebula_gateway_queue_inflight{{model=\"{model}\"}} {}",
            q.inflight()
        );
        let _ = writeln!(
            body,
            "nebula_gateway_queue_depth{{model=\"{model}\"}} {}",
            q.depth()
        );
        let _ = writeln!(
            body,
            "nebula_gateway_queue_admitted_continuation_total{{model=\"{model}\"}} {}",
            q.admitted_continuation_total()
        );
    }
    body
}

pub async fn metrics_handler(State(st): State<AppState>) -> impl IntoResponse {
    let mut body = render_metrics(&st.metrics);
    // Cluster quota membership (issue #68): the divisor this replica is using and
    // whether the view it came from is still trusted.
    body.push_str(
        "# HELP nebula_gateway_quota_members Live Gateway replicas this quota shard is divided by.\n\
         # TYPE nebula_gateway_quota_members gauge\n",
    );
    // Absent, not 0, when the divisor is pinned: there is no live membership.
    if let Some(n) = st.tenant_admission.live_member_count() {
        body.push_str(&format!("nebula_gateway_quota_members {n}\n"));
    }
    body.push_str(
        "# HELP nebula_gateway_quota_view_fresh 1 when the membership view is trusted.\n\
         # TYPE nebula_gateway_quota_view_fresh gauge\n",
    );
    if st.member_registry.is_some() {
        let fresh = st.tenant_admission.live_member_count().is_some();
        body.push_str(&format!(
            "nebula_gateway_quota_view_fresh {}\n",
            u8::from(fresh)
        ));
    }
    body.push_str(
        "# HELP nebula_gateway_quota_degraded_total Tenant admissions decided under an untrusted membership view.\n\
         # TYPE nebula_gateway_quota_degraded_total counter\n",
    );
    body.push_str(&format!(
        "nebula_gateway_quota_degraded_total {}\n",
        st.tenant_admission.degraded_total()
    ));
    if let Some(router) = st.router.as_ref() {
        body.push_str(&render_router_metrics(router));
    }
    if let Some(queues) = st.queues.as_ref() {
        body.push_str(&render_queue_metrics(queues));
    }
    // Engine data-plane transport counters. Fields the transport cannot measure are
    // omitted, never reported as 0 (a fake zero would hide "not measured").
    st.upstream.stats().render_prometheus(&mut body);
    (
        axum::http::StatusCode::OK,
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        body,
    )
}

pub async fn track_requests(
    State(st): State<AppState>,
    req: Request<Body>,
    next: Next,
) -> Result<Response, std::convert::Infallible> {
    let start = std::time::Instant::now();
    st.metrics.requests_inflight.fetch_add(1, Ordering::Relaxed);
    let resp = next.run(req).await;
    st.metrics.requests_inflight.fetch_sub(1, Ordering::Relaxed);
    st.metrics.requests_total.fetch_add(1, Ordering::Relaxed);

    let status = resp.status().as_u16();
    if status >= 500 {
        st.metrics.status_5xx.fetch_add(1, Ordering::Relaxed);
    } else if status >= 400 {
        st.metrics.status_4xx.fetch_add(1, Ordering::Relaxed);
    } else if status >= 200 {
        st.metrics.status_2xx.fetch_add(1, Ordering::Relaxed);
    }

    // Dual-write to xtrace (Prometheus already updated above). Abort counting is
    // separate in handlers; here we mirror aggregate gateway traffic.
    st.dual_write.emit_request_outcome(
        "gateway",
        None,
        status,
        Some(start.elapsed().as_secs_f64()),
        false,
    );

    Ok(resp)
}
