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
const SSE_GAP_BOUNDS: &[f64] = &[0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0];
const SSE_GAP_WINDOW_CAP: usize = 1024;

/// Service-side goodput SLO thresholds (in seconds).
#[derive(Debug, Clone, Copy)]
pub struct GoodputSloConfig {
    pub max_ttft_secs: f64,
    pub max_tpot_secs: f64,
    pub max_sse_gap_secs: f64,
}

impl Default for GoodputSloConfig {
    fn default() -> Self {
        Self::from_env()
    }
}

impl GoodputSloConfig {
    pub fn from_env() -> Self {
        let env_ms = |k: &str, default_ms: u64| -> f64 {
            std::env::var(k)
                .ok()
                .and_then(|v| v.trim().parse::<u64>().ok())
                .filter(|&v| v > 0)
                .unwrap_or(default_ms) as f64
                / 1000.0
        };
        Self {
            max_ttft_secs: env_ms("NEBULA_GOODPUT_TTFT_SLO_MS", 2_000),
            max_tpot_secs: env_ms("NEBULA_GOODPUT_TPOT_SLO_MS", 50),
            max_sse_gap_secs: env_ms("NEBULA_GOODPUT_SSE_GAP_SLO_MS", 500),
        }
    }

    pub fn classify(
        &self,
        completed_ok: bool,
        ttft_secs: Option<f64>,
        tpot_secs: Option<f64>,
        max_sse_gap_secs: Option<f64>,
    ) -> GoodputOutcome {
        if !completed_ok {
            return GoodputOutcome::Failed;
        }
        if ttft_secs.is_some_and(|t| t > self.max_ttft_secs) {
            return GoodputOutcome::MissedTtft;
        }
        if tpot_secs.is_some_and(|t| t > self.max_tpot_secs) {
            return GoodputOutcome::MissedTpot;
        }
        if max_sse_gap_secs.is_some_and(|g| g > self.max_sse_gap_secs) {
            return GoodputOutcome::MissedSseGap;
        }
        GoodputOutcome::Met
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GoodputOutcome {
    Met,
    MissedTtft,
    MissedTpot,
    MissedSseGap,
    Failed,
}

#[derive(Debug, Default)]
pub struct ModelGoodputCounters {
    pub met: AtomicU64,
    pub missed_ttft: AtomicU64,
    pub missed_tpot: AtomicU64,
    pub missed_sse_gap: AtomicU64,
    pub failed: AtomicU64,
    pub goodput_output_tokens: AtomicU64,
}

impl ModelGoodputCounters {
    pub fn record(&self, outcome: GoodputOutcome, output_tokens: u64) {
        match outcome {
            GoodputOutcome::Met => {
                self.met.fetch_add(1, Ordering::Relaxed);
                if output_tokens > 0 {
                    self.goodput_output_tokens
                        .fetch_add(output_tokens, Ordering::Relaxed);
                }
            }
            GoodputOutcome::MissedTtft => {
                self.missed_ttft.fetch_add(1, Ordering::Relaxed);
            }
            GoodputOutcome::MissedTpot => {
                self.missed_tpot.fetch_add(1, Ordering::Relaxed);
            }
            GoodputOutcome::MissedSseGap => {
                self.missed_sse_gap.fetch_add(1, Ordering::Relaxed);
            }
            GoodputOutcome::Failed => {
                self.failed.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    pub fn total(&self) -> u64 {
        self.met.load(Ordering::Relaxed)
            + self.missed_ttft.load(Ordering::Relaxed)
            + self.missed_tpot.load(Ordering::Relaxed)
            + self.missed_sse_gap.load(Ordering::Relaxed)
            + self.failed.load(Ordering::Relaxed)
    }

    pub fn ratio(&self) -> Option<f64> {
        let total = self.total();
        if total == 0 {
            return None;
        }
        Some(self.met.load(Ordering::Relaxed) as f64 / total as f64)
    }
}

/// Bounded sliding window for computing exact rolling P99 SSE inter-chunk gap.
#[derive(Debug, Default)]
pub struct SseGapWindow {
    samples_us: std::sync::Mutex<std::collections::VecDeque<u64>>,
}

impl SseGapWindow {
    pub fn observe(&self, seconds: f64) {
        let us = (seconds.max(0.0) * 1_000_000.0) as u64;
        if let Ok(mut guard) = self.samples_us.lock() {
            if guard.len() >= SSE_GAP_WINDOW_CAP {
                guard.pop_front();
            }
            guard.push_back(us);
        }
    }

    pub fn p99_secs(&self) -> Option<f64> {
        let guard = self.samples_us.lock().ok()?;
        if guard.is_empty() {
            return None;
        }
        let mut sorted: Vec<u64> = guard.iter().copied().collect();
        drop(guard);
        sorted.sort_unstable();
        let idx = ((sorted.len() as f64 * 0.99).ceil() as usize)
            .saturating_sub(1)
            .min(sorted.len() - 1);
        Some(sorted[idx] as f64 / 1_000_000.0)
    }
}

/// Structured gateway service-side Goodput & P99 SSE chunk gap summary per model.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelServiceTelemetry {
    pub model_uid: String,
    pub goodput_met: u64,
    pub goodput_total: u64,
    pub goodput_ratio: Option<f64>,
    pub goodput_output_tokens: u64,
    pub sse_chunk_gap_p99_secs: Option<f64>,
}

type ModelGoodputMap =
    std::sync::RwLock<std::collections::BTreeMap<String, std::sync::Arc<ModelGoodputCounters>>>;
type ModelSseGapWindows =
    std::sync::RwLock<std::collections::BTreeMap<String, std::sync::Arc<SseGapWindow>>>;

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
    pub sse_chunk_gap: ModelHistograms,
    pub sse_gap_windows: ModelSseGapWindows,
    pub goodput_by_model: ModelGoodputMap,
    pub goodput_slo: GoodputSloConfig,
}

impl Metrics {
    pub fn with_goodput_slo(slo: GoodputSloConfig) -> Self {
        Self {
            goodput_slo: slo,
            ..Default::default()
        }
    }

    pub fn observe_e2e_latency(&self, model_uid: &str, seconds: f64) {
        observe_model_histogram(&self.e2e_latency, E2E_BOUNDS, model_uid, seconds);
    }

    pub fn observe_ttft(&self, model_uid: &str, seconds: f64) {
        observe_model_histogram(&self.ttft, TTFT_BOUNDS, model_uid, seconds);
    }

    pub fn observe_tpot(&self, model_uid: &str, seconds: f64) {
        observe_model_histogram(&self.tpot, TPOT_BOUNDS, model_uid, seconds);
    }

    /// Observe an inter-token SSE chunk gap (updates histogram + rolling P99 window).
    pub fn observe_sse_chunk_gap(&self, model_uid: &str, seconds: f64) {
        observe_model_histogram(&self.sse_chunk_gap, SSE_GAP_BOUNDS, model_uid, seconds);
        if let Ok(guard) = self.sse_gap_windows.read() {
            if let Some(w) = guard.get(model_uid) {
                w.observe(seconds);
                return;
            }
        }
        if let Ok(mut guard) = self.sse_gap_windows.write() {
            let w = guard
                .entry(model_uid.to_string())
                .or_insert_with(|| std::sync::Arc::new(SseGapWindow::default()))
                .clone();
            drop(guard);
            w.observe(seconds);
        }
    }

    /// Classify and record a completed or failed request against service-side goodput SLOs.
    pub fn record_goodput(
        &self,
        model_uid: &str,
        completed_ok: bool,
        ttft_secs: Option<f64>,
        tpot_secs: Option<f64>,
        max_sse_gap_secs: Option<f64>,
        output_tokens: u64,
    ) -> GoodputOutcome {
        let outcome =
            self.goodput_slo
                .classify(completed_ok, ttft_secs, tpot_secs, max_sse_gap_secs);
        if let Ok(guard) = self.goodput_by_model.read() {
            if let Some(c) = guard.get(model_uid) {
                c.record(outcome, output_tokens);
                return outcome;
            }
        }
        if let Ok(mut guard) = self.goodput_by_model.write() {
            let c = guard
                .entry(model_uid.to_string())
                .or_insert_with(|| std::sync::Arc::new(ModelGoodputCounters::default()))
                .clone();
            drop(guard);
            c.record(outcome, output_tokens);
        }
        outcome
    }

    /// Snapshot per-model service-side Goodput and rolling P99 SSE chunk gap metrics.
    pub fn service_telemetry_snapshot(&self) -> Vec<ModelServiceTelemetry> {
        let mut models = std::collections::BTreeSet::new();
        if let Ok(g) = self.goodput_by_model.read() {
            models.extend(g.keys().cloned());
        }
        if let Ok(g) = self.sse_gap_windows.read() {
            models.extend(g.keys().cloned());
        }
        let goodput_guard = self.goodput_by_model.read().ok();
        let gap_guard = self.sse_gap_windows.read().ok();
        models
            .into_iter()
            .map(|model_uid| {
                let (met, total, ratio, tokens) = goodput_guard
                    .as_ref()
                    .and_then(|g| g.get(&model_uid))
                    .map(|c| {
                        (
                            c.met.load(Ordering::Relaxed),
                            c.total(),
                            c.ratio(),
                            c.goodput_output_tokens.load(Ordering::Relaxed),
                        )
                    })
                    .unwrap_or((0, 0, None, 0));
                let p99 = gap_guard
                    .as_ref()
                    .and_then(|g| g.get(&model_uid))
                    .and_then(|w| w.p99_secs());
                ModelServiceTelemetry {
                    model_uid,
                    goodput_met: met,
                    goodput_total: total,
                    goodput_ratio: ratio,
                    goodput_output_tokens: tokens,
                    sse_chunk_gap_p99_secs: p99,
                }
            })
            .collect()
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
    render_model_histograms(
        &metrics.sse_chunk_gap,
        "nebula_gateway_sse_chunk_gap_seconds",
        "Inter-token SSE chunk gap latency in seconds for streaming responses.",
        &mut body,
    );

    let service_snapshot = metrics.service_telemetry_snapshot();
    if service_snapshot
        .iter()
        .any(|s| s.sse_chunk_gap_p99_secs.is_some())
    {
        body.push_str(
            "# HELP nebula_gateway_sse_chunk_gap_p99_seconds Rolling P99 inter-token SSE chunk gap in seconds.\n\
             # TYPE nebula_gateway_sse_chunk_gap_p99_seconds gauge\n",
        );
        for snap in &service_snapshot {
            if let Some(p99) = snap.sse_chunk_gap_p99_secs {
                body.push_str(&format!(
                    "nebula_gateway_sse_chunk_gap_p99_seconds{{model_uid=\"{}\"}} {p99:.6}\n",
                    snap.model_uid
                ));
            }
        }
    }

    if let Ok(guard) = metrics.goodput_by_model.read() {
        if !guard.is_empty() {
            body.push_str(
                "# HELP nebula_gateway_goodput_requests_total Service-side goodput outcomes per model.\n\
                 # TYPE nebula_gateway_goodput_requests_total counter\n",
            );
            for (model_uid, c) in guard.iter() {
                body.push_str(&format!(
                    "nebula_gateway_goodput_requests_total{{model_uid=\"{model_uid}\",outcome=\"met\"}} {}\n\
                     nebula_gateway_goodput_requests_total{{model_uid=\"{model_uid}\",outcome=\"missed_ttft\"}} {}\n\
                     nebula_gateway_goodput_requests_total{{model_uid=\"{model_uid}\",outcome=\"missed_tpot\"}} {}\n\
                     nebula_gateway_goodput_requests_total{{model_uid=\"{model_uid}\",outcome=\"missed_sse_gap\"}} {}\n\
                     nebula_gateway_goodput_requests_total{{model_uid=\"{model_uid}\",outcome=\"failed\"}} {}\n",
                    c.met.load(Ordering::Relaxed),
                    c.missed_ttft.load(Ordering::Relaxed),
                    c.missed_tpot.load(Ordering::Relaxed),
                    c.missed_sse_gap.load(Ordering::Relaxed),
                    c.failed.load(Ordering::Relaxed),
                ));
            }
        }
    }

    if service_snapshot.iter().any(|s| s.goodput_total > 0) {
        body.push_str(
            "# HELP nebula_gateway_goodput_ratio Fraction of requests meeting service-side TTFT/TPOT/SSE-gap SLOs.\n\
             # TYPE nebula_gateway_goodput_ratio gauge\n",
        );
        for snap in &service_snapshot {
            if let Some(ratio) = snap.goodput_ratio {
                body.push_str(&format!(
                    "nebula_gateway_goodput_ratio{{model_uid=\"{}\"}} {ratio:.6}\n",
                    snap.model_uid
                ));
            }
        }
        body.push_str(
            "# HELP nebula_gateway_goodput_output_tokens_total Output tokens delivered by SLO-meeting requests.\n\
             # TYPE nebula_gateway_goodput_output_tokens_total counter\n",
        );
        for snap in &service_snapshot {
            if snap.goodput_total > 0 {
                body.push_str(&format!(
                    "nebula_gateway_goodput_output_tokens_total{{model_uid=\"{}\"}} {}\n",
                    snap.model_uid, snap.goodput_output_tokens
                ));
            }
        }
    }

    body
}

/// Embedded mode: expose the in-process Router's counters using the same metric
/// names as a standalone `nebula-router`, so existing dashboards keep working.
pub fn render_router_metrics(router: &router::Router) -> String {
    use std::fmt::Write as _;
    let mut body = String::new();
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
        "# HELP nebula_router_degraded_fallback_total Routes that fell back to Degraded replicas because no healthy Ready replica was available.\n\
         # TYPE nebula_router_degraded_fallback_total counter\n\
         nebula_router_degraded_fallback_total {}",
        router.degraded_fallback_total()
    );
    let _ = writeln!(
        body,
        "# HELP nebula_router_render_fingerprint_mismatch_total Routes observing heterogeneous or mismatched render_fingerprint across candidates.\n\
         # TYPE nebula_router_render_fingerprint_mismatch_total counter\n\
         nebula_router_render_fingerprint_mismatch_total {}",
        router.render_fingerprint_mismatch_total()
    );
    let _ = writeln!(
        body,
        "# HELP nebula_router_workload_shadow_diverged_total Shadow WorkloadAware evaluations that diverged from the primary decision.\n\
         # TYPE nebula_router_workload_shadow_diverged_total counter\n\
         nebula_router_workload_shadow_diverged_total {}",
        router.workload_shadow_diverged_total()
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
    let _start = std::time::Instant::now();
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

    Ok(resp)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn goodput_and_p99_sse_chunk_gap_metrics_render_cleanly() {
        let slo = GoodputSloConfig {
            max_ttft_secs: 1.0,
            max_tpot_secs: 0.05,
            max_sse_gap_secs: 0.25,
        };
        let m = Metrics::with_goodput_slo(slo);

        // Observe 100 gaps: 98 fast (0.02s) and 2 stalls (0.80s) => nearest-rank P99 (rank 99) = 0.80s.
        for _ in 0..98 {
            m.observe_sse_chunk_gap("qwen", 0.02);
        }
        m.observe_sse_chunk_gap("qwen", 0.80);
        m.observe_sse_chunk_gap("qwen", 0.80);

        assert_eq!(
            m.record_goodput("qwen", true, Some(0.2), Some(0.02), Some(0.05), 120),
            GoodputOutcome::Met
        );
        assert_eq!(
            m.record_goodput("qwen", true, Some(1.5), Some(0.02), Some(0.05), 80),
            GoodputOutcome::MissedTtft
        );
        assert_eq!(
            m.record_goodput("qwen", true, Some(0.2), Some(0.08), Some(0.05), 80),
            GoodputOutcome::MissedTpot
        );
        assert_eq!(
            m.record_goodput("qwen", true, Some(0.2), Some(0.02), Some(0.80), 80),
            GoodputOutcome::MissedSseGap
        );
        assert_eq!(
            m.record_goodput("qwen", false, None, None, None, 0),
            GoodputOutcome::Failed
        );

        let snap = m.service_telemetry_snapshot();
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].model_uid, "qwen");
        assert_eq!(snap[0].goodput_met, 1);
        assert_eq!(snap[0].goodput_total, 5);
        assert!((snap[0].goodput_ratio.unwrap() - 0.2).abs() < 1e-6);
        assert_eq!(snap[0].goodput_output_tokens, 120);
        assert!((snap[0].sse_chunk_gap_p99_secs.unwrap() - 0.80).abs() < 1e-5);

        let rendered = render_metrics(&m);
        assert!(
            rendered.contains("nebula_gateway_sse_chunk_gap_seconds_count{model_uid=\"qwen\"} 100")
        );
        assert!(rendered
            .contains("nebula_gateway_sse_chunk_gap_p99_seconds{model_uid=\"qwen\"} 0.800000"));
        assert!(rendered.contains(
            "nebula_gateway_goodput_requests_total{model_uid=\"qwen\",outcome=\"met\"} 1"
        ));
        assert!(rendered.contains("nebula_gateway_goodput_requests_total{model_uid=\"qwen\",outcome=\"missed_sse_gap\"} 1"));
        assert!(rendered.contains("nebula_gateway_goodput_ratio{model_uid=\"qwen\"} 0.200000"));
        assert!(
            rendered.contains("nebula_gateway_goodput_output_tokens_total{model_uid=\"qwen\"} 120")
        );
    }
}
