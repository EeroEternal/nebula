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

/// Timing semantics for a request when evaluating service-side goodput SLOs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestTimingMode {
    /// Multi-token SSE stream (`output_tokens > 1`): TTFT, TPOT, E2EL, and per-request
    /// P99 SSE inter-frame gap are all applicable.
    Streaming,
    /// Single-token SSE stream (`output_tokens == 1`): TTFT and E2EL are valid while
    /// inter-token TPOT and inter-frame SSE gaps are inherently absent (`None`).
    SingleToken,
    /// Non-streaming HTTP response: only E2EL is measurable; TTFT/TPOT/SSE gaps are
    /// never fabricated from total response latency.
    NonStreaming,
}

/// Measured timing evidence for a single request evaluated against `GoodputSloConfig`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GoodputObservation {
    pub completed_ok: bool,
    pub mode: RequestTimingMode,
    pub ttft_secs: Option<f64>,
    pub tpot_secs: Option<f64>,
    pub e2el_secs: Option<f64>,
    pub p99_sse_gap_secs: Option<f64>,
    pub max_sse_gap_secs: Option<f64>,
    pub sse_chunk_count: u64,
    pub output_tokens: Option<u64>,
}

impl GoodputObservation {
    /// Construct a streaming observation directly from an `SseDecodeTracker`.
    pub fn from_sse_tracker(
        tracker: &router::SseDecodeTracker,
        transport_ok: bool,
        ttft_secs: Option<f64>,
        tpot_secs: Option<f64>,
        e2el_secs: Option<f64>,
    ) -> Self {
        let sse_chunk_count = tracker.content_chunk_count();
        let output_tokens = tracker.reported_output_tokens();
        let completed_ok = transport_ok && tracker.stream_completed() && !tracker.stream_aborted();
        let mode = if output_tokens == Some(1) && sse_chunk_count == 1 {
            RequestTimingMode::SingleToken
        } else {
            RequestTimingMode::Streaming
        };
        Self {
            completed_ok,
            mode,
            ttft_secs: if tracker.has_content_chunks() {
                ttft_secs
            } else {
                None
            },
            tpot_secs,
            e2el_secs,
            p99_sse_gap_secs: tracker.p99_sse_chunk_gap_secs(),
            max_sse_gap_secs: tracker.max_sse_chunk_gap_secs(),
            sse_chunk_count,
            output_tokens,
        }
    }
}

/// Service-side goodput SLO thresholds (in seconds).
///
/// `None` disables an individual threshold; `Some(limit)` requires the corresponding
/// metric to be measured (where applicable for `RequestTimingMode`) and `<= limit`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GoodputSloConfig {
    pub ttft_slo_secs: Option<f64>,
    pub tpot_slo_secs: Option<f64>,
    pub e2el_slo_secs: Option<f64>,
    pub max_sse_gap_p99_secs: Option<f64>,
    pub max_sse_gap_secs: Option<f64>,
}

impl Default for GoodputSloConfig {
    fn default() -> Self {
        Self::from_env()
    }
}

impl GoodputSloConfig {
    pub fn from_env() -> Self {
        let env_opt_ms = |keys: &[&str], default_ms: Option<u64>| -> Option<f64> {
            for key in keys {
                if let Ok(raw) = std::env::var(key) {
                    let trimmed = raw.trim();
                    if trimmed.eq_ignore_ascii_case("none")
                        || trimmed.eq_ignore_ascii_case("off")
                        || trimmed == "0"
                    {
                        return None;
                    }
                    if let Ok(ms) = trimmed.parse::<u64>() {
                        if ms > 0 {
                            return Some(ms as f64 / 1000.0);
                        }
                    }
                }
            }
            default_ms.map(|ms| ms as f64 / 1000.0)
        };
        Self {
            ttft_slo_secs: env_opt_ms(&["NEBULA_GOODPUT_TTFT_SLO_MS"], Some(2_000)),
            tpot_slo_secs: env_opt_ms(&["NEBULA_GOODPUT_TPOT_SLO_MS"], Some(50)),
            e2el_slo_secs: env_opt_ms(&["NEBULA_GOODPUT_E2EL_SLO_MS"], None),
            max_sse_gap_p99_secs: env_opt_ms(
                &[
                    "NEBULA_GOODPUT_SSE_GAP_P99_SLO_MS",
                    "NEBULA_GOODPUT_SSE_GAP_SLO_MS",
                ],
                Some(500),
            ),
            max_sse_gap_secs: env_opt_ms(&["NEBULA_GOODPUT_SSE_GAP_MAX_SLO_MS"], None),
        }
    }

    pub fn classify_observation(&self, obs: &GoodputObservation) -> GoodputOutcome {
        self.classify(obs)
    }

    pub fn classify(&self, obs: &GoodputObservation) -> GoodputOutcome {
        // Case 6: Aborted / incomplete / failed request or stream is always Failed.
        if !obs.completed_ok {
            return GoodputOutcome::Failed;
        }
        let any_configured = self.ttft_slo_secs.is_some()
            || self.tpot_slo_secs.is_some()
            || self.e2el_slo_secs.is_some()
            || self.max_sse_gap_p99_secs.is_some()
            || self.max_sse_gap_secs.is_some();
        if !any_configured {
            return GoodputOutcome::InsufficientEvidence;
        }

        match obs.mode {
            RequestTimingMode::NonStreaming => self.classify_non_streaming(obs),
            RequestTimingMode::SingleToken | RequestTimingMode::Streaming => {
                // Case 5: Usage-only SSE frame, 0 emitted content tokens, or missing usage
                // metadata => InsufficientEvidence.
                if obs.sse_chunk_count == 0 {
                    return GoodputOutcome::InsufficientEvidence;
                }
                let Some(output_tokens) = obs.output_tokens else {
                    return GoodputOutcome::InsufficientEvidence;
                };
                if output_tokens == 0 {
                    return GoodputOutcome::InsufficientEvidence;
                }
                if output_tokens == 1 && obs.sse_chunk_count == 1 {
                    self.classify_single_token(obs)
                } else {
                    self.classify_streaming(obs, output_tokens)
                }
            }
        }
    }

    fn classify_non_streaming(&self, obs: &GoodputObservation) -> GoodputOutcome {
        // Case 4: Non-streaming only measures E2EL; if any streaming-only SLO
        // (ttft, tpot, sse_gap) is configured, return InsufficientEvidence.
        let has_streaming_only_slo = self.ttft_slo_secs.is_some()
            || self.tpot_slo_secs.is_some()
            || self.max_sse_gap_p99_secs.is_some()
            || self.max_sse_gap_secs.is_some();
        if has_streaming_only_slo {
            return GoodputOutcome::InsufficientEvidence;
        }
        let Some(limit) = self.e2el_slo_secs else {
            return GoodputOutcome::InsufficientEvidence;
        };
        let Some(e2el) = obs.e2el_secs else {
            return GoodputOutcome::InsufficientEvidence;
        };
        if e2el > limit {
            GoodputOutcome::MissedE2el
        } else {
            GoodputOutcome::Met
        }
    }

    fn classify_single_token(&self, obs: &GoodputObservation) -> GoodputOutcome {
        // Case 2: Single-token single-frame streaming (output_tokens == 1, sse_chunk_count == 1):
        // TPOT and SSE gap are not applicable. Evaluate remaining applicable SLOs (TTFT, E2EL);
        // if 0 applicable SLOs are configured, return InsufficientEvidence.
        let applicable_configured = self.ttft_slo_secs.is_some() || self.e2el_slo_secs.is_some();
        if !applicable_configured {
            return GoodputOutcome::InsufficientEvidence;
        }
        if let (Some(limit), Some(val)) = (self.ttft_slo_secs, obs.ttft_secs) {
            if val > limit {
                return GoodputOutcome::MissedTtft;
            }
        }
        if let (Some(limit), Some(val)) = (self.e2el_slo_secs, obs.e2el_secs) {
            if val > limit {
                return GoodputOutcome::MissedE2el;
            }
        }
        if (self.ttft_slo_secs.is_some() && obs.ttft_secs.is_none())
            || (self.e2el_slo_secs.is_some() && obs.e2el_secs.is_none())
        {
            return GoodputOutcome::InsufficientEvidence;
        }
        GoodputOutcome::Met
    }

    fn classify_streaming(&self, obs: &GoodputObservation, output_tokens: u64) -> GoodputOutcome {
        let sse_gap_slo_configured =
            self.max_sse_gap_p99_secs.is_some() || self.max_sse_gap_secs.is_some();

        // Case 3: Multi-token single SSE chunk (output_tokens > 1, sse_chunk_count == 1, 0 gaps):
        // streaming smoothness was unobservable -> if any sse_gap SLO is configured, return
        // InsufficientEvidence even if TTFT/E2EL are also configured.
        if output_tokens > 1 && obs.sse_chunk_count == 1 && sse_gap_slo_configured {
            return GoodputOutcome::InsufficientEvidence;
        }

        // Case 1: Multi-frame streaming (sse_chunk_count >= 2) or multi-token single chunk
        // without sse_gap SLOs. Check known violations first (fail-closed).
        if let (Some(limit), Some(val)) = (self.ttft_slo_secs, obs.ttft_secs) {
            if val > limit {
                return GoodputOutcome::MissedTtft;
            }
        }
        if let (Some(limit), Some(val)) = (self.tpot_slo_secs, obs.tpot_secs) {
            if val > limit {
                return GoodputOutcome::MissedTpot;
            }
        }
        if let (Some(limit), Some(val)) = (self.e2el_slo_secs, obs.e2el_secs) {
            if val > limit {
                return GoodputOutcome::MissedE2el;
            }
        }
        if let (Some(limit), Some(val)) = (self.max_sse_gap_p99_secs, obs.p99_sse_gap_secs) {
            if val > limit {
                return GoodputOutcome::MissedSseGap;
            }
        }
        if let (Some(limit), Some(val)) = (self.max_sse_gap_secs, obs.max_sse_gap_secs) {
            if val > limit {
                return GoodputOutcome::MissedSseGap;
            }
        }
        // Never return Met if any configured SLO lacks its required measured metric.
        if (self.ttft_slo_secs.is_some() && obs.ttft_secs.is_none())
            || (self.tpot_slo_secs.is_some() && obs.tpot_secs.is_none())
            || (self.e2el_slo_secs.is_some() && obs.e2el_secs.is_none())
            || (self.max_sse_gap_p99_secs.is_some() && obs.p99_sse_gap_secs.is_none())
            || (self.max_sse_gap_secs.is_some() && obs.max_sse_gap_secs.is_none())
        {
            return GoodputOutcome::InsufficientEvidence;
        }
        GoodputOutcome::Met
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GoodputOutcome {
    Met,
    MissedTtft,
    MissedTpot,
    MissedE2el,
    MissedSseGap,
    InsufficientEvidence,
    Failed,
}

#[derive(Debug, Default)]
pub struct ModelGoodputCounters {
    pub met: AtomicU64,
    pub missed_ttft: AtomicU64,
    pub missed_tpot: AtomicU64,
    pub missed_e2el: AtomicU64,
    pub missed_sse_gap: AtomicU64,
    pub insufficient_evidence: AtomicU64,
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
            GoodputOutcome::MissedE2el => {
                self.missed_e2el.fetch_add(1, Ordering::Relaxed);
            }
            GoodputOutcome::MissedSseGap => {
                self.missed_sse_gap.fetch_add(1, Ordering::Relaxed);
            }
            GoodputOutcome::InsufficientEvidence => {
                self.insufficient_evidence.fetch_add(1, Ordering::Relaxed);
            }
            GoodputOutcome::Failed => {
                self.failed.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Requests with sufficient evidence to evaluate SLO compliance (plus failed requests).
    pub fn evaluated_total(&self) -> u64 {
        self.met.load(Ordering::Relaxed)
            + self.missed_ttft.load(Ordering::Relaxed)
            + self.missed_tpot.load(Ordering::Relaxed)
            + self.missed_e2el.load(Ordering::Relaxed)
            + self.missed_sse_gap.load(Ordering::Relaxed)
            + self.failed.load(Ordering::Relaxed)
    }

    pub fn total(&self) -> u64 {
        self.evaluated_total() + self.insufficient_evidence.load(Ordering::Relaxed)
    }

    pub fn ratio(&self) -> Option<f64> {
        let evaluated = self.evaluated_total();
        if evaluated == 0 {
            return None;
        }
        Some(self.met.load(Ordering::Relaxed) as f64 / evaluated as f64)
    }
}

/// Bounded sliding window for computing rolling P99 and max SSE inter-chunk gap.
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
        let samples_secs: Vec<f64> = guard.iter().map(|&us| us as f64 / 1_000_000.0).collect();
        drop(guard);
        router::linear_percentile(&samples_secs, 99.0)
    }

    pub fn max_secs(&self) -> Option<f64> {
        let guard = self.samples_us.lock().ok()?;
        guard
            .iter()
            .copied()
            .max()
            .map(|us| us as f64 / 1_000_000.0)
    }
}

/// Structured gateway service-side Goodput & SSE chunk gap summary per model.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelServiceTelemetry {
    pub model_uid: String,
    pub goodput_met: u64,
    pub goodput_total: u64,
    pub goodput_insufficient_evidence: u64,
    pub goodput_ratio: Option<f64>,
    pub goodput_output_tokens: u64,
    pub sse_chunk_gap_p99_secs: Option<f64>,
    pub sse_chunk_gap_max_secs: Option<f64>,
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

    fn render_for_vllm_model(&self, name: &str, escaped_model_name: &str, out: &mut String) {
        use std::fmt::Write;
        for (i, &b) in self.bounds.iter().enumerate() {
            let c = self.counts[i].load(Ordering::Relaxed);
            let _ = writeln!(
                out,
                "{name}_bucket{{model_name=\"{escaped_model_name}\",engine=\"0\",le=\"{b}\"}} {c}"
            );
        }
        let inf = self.counts[self.bounds.len()].load(Ordering::Relaxed);
        let _ = writeln!(
            out,
            "{name}_bucket{{model_name=\"{escaped_model_name}\",engine=\"0\",le=\"+Inf\"}} {inf}"
        );
        let sum_secs = self.sum_micros.load(Ordering::Relaxed) as f64 / 1_000_000.0;
        let count = self.total_count.load(Ordering::Relaxed);
        let _ = writeln!(
            out,
            "{name}_sum{{model_name=\"{escaped_model_name}\",engine=\"0\"}} {sum_secs:.6}"
        );
        let _ = writeln!(
            out,
            "{name}_count{{model_name=\"{escaped_model_name}\",engine=\"0\"}} {count}"
        );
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

pub(crate) fn render_vllm_latency_histograms(
    metrics: &Metrics,
    resolve_name: &dyn Fn(&str) -> String,
    out: &mut String,
) {
    // Only emit histograms with true matching semantics. `sse_chunk_gap` is intentionally NOT
    // mapped to `vllm:inter_token_latency_seconds` because SSE frames may bundle multiple tokens
    // or carry usage-only trailers.
    let pairs: [(&ModelHistograms, &str, &str); 3] = [
        (
            &metrics.e2e_latency,
            "vllm:e2e_request_latency_seconds",
            "Histogram of e2e request latency in seconds.",
        ),
        (
            &metrics.ttft,
            "vllm:time_to_first_token_seconds",
            "Histogram of time to first token in seconds.",
        ),
        (
            &metrics.tpot,
            "vllm:request_time_per_output_token_seconds",
            "Histogram of time per output token in seconds.",
        ),
    ];
    use std::fmt::Write;
    for (map, name, help) in pairs {
        let Ok(guard) = map.read() else {
            continue;
        };
        if guard.is_empty() {
            continue;
        }
        let _ = writeln!(out, "# HELP {name} {help}");
        let _ = writeln!(out, "# TYPE {name} histogram");
        for (model_uid, hist) in guard.iter() {
            let model_name = resolve_name(model_uid);
            let escaped = crate::vllm_compat::escape_prom_label(&model_name);
            hist.render_for_vllm_model(name, &escaped, out);
        }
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
    pub fn record_goodput_observation(
        &self,
        model_uid: &str,
        obs: GoodputObservation,
    ) -> GoodputOutcome {
        let outcome = self.goodput_slo.classify_observation(&obs);
        let output_tokens = obs.output_tokens.unwrap_or(0);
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

    /// Snapshot per-model service-side Goodput and rolling P99/max SSE chunk gap metrics.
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
                let (met, total, insufficient, ratio, tokens) = goodput_guard
                    .as_ref()
                    .and_then(|g| g.get(&model_uid))
                    .map(|c| {
                        (
                            c.met.load(Ordering::Relaxed),
                            c.total(),
                            c.insufficient_evidence.load(Ordering::Relaxed),
                            c.ratio(),
                            c.goodput_output_tokens.load(Ordering::Relaxed),
                        )
                    })
                    .unwrap_or((0, 0, 0, None, 0));
                let p99 = gap_guard
                    .as_ref()
                    .and_then(|g| g.get(&model_uid))
                    .and_then(|w| w.p99_secs());
                let max_gap = gap_guard
                    .as_ref()
                    .and_then(|g| g.get(&model_uid))
                    .and_then(|w| w.max_secs());
                ModelServiceTelemetry {
                    model_uid,
                    goodput_met: met,
                    goodput_total: total,
                    goodput_insufficient_evidence: insufficient,
                    goodput_ratio: ratio,
                    goodput_output_tokens: tokens,
                    sse_chunk_gap_p99_secs: p99,
                    sse_chunk_gap_max_secs: max_gap,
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
    if service_snapshot
        .iter()
        .any(|s| s.sse_chunk_gap_max_secs.is_some())
    {
        body.push_str(
            "# HELP nebula_gateway_sse_chunk_gap_max_seconds Rolling maximum inter-token SSE chunk gap in seconds.\n\
             # TYPE nebula_gateway_sse_chunk_gap_max_seconds gauge\n",
        );
        for snap in &service_snapshot {
            if let Some(max_gap) = snap.sse_chunk_gap_max_secs {
                body.push_str(&format!(
                    "nebula_gateway_sse_chunk_gap_max_seconds{{model_uid=\"{}\"}} {max_gap:.6}\n",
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
                     nebula_gateway_goodput_requests_total{{model_uid=\"{model_uid}\",outcome=\"missed_e2el\"}} {}\n\
                     nebula_gateway_goodput_requests_total{{model_uid=\"{model_uid}\",outcome=\"missed_sse_gap\"}} {}\n\
                     nebula_gateway_goodput_requests_total{{model_uid=\"{model_uid}\",outcome=\"insufficient_evidence\"}} {}\n\
                     nebula_gateway_goodput_requests_total{{model_uid=\"{model_uid}\",outcome=\"failed\"}} {}\n",
                    c.met.load(Ordering::Relaxed),
                    c.missed_ttft.load(Ordering::Relaxed),
                    c.missed_tpot.load(Ordering::Relaxed),
                    c.missed_e2el.load(Ordering::Relaxed),
                    c.missed_sse_gap.load(Ordering::Relaxed),
                    c.insufficient_evidence.load(Ordering::Relaxed),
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
    // vLLM-compatible Prometheus metrics (`vllm:*` with `model_name` label) for drop-in
    // integration with external serving platforms (llm-d, AIBrix, KEDA, vLLM Production Stack).
    crate::vllm_compat::render_vllm_compat_metrics(&st, &mut body);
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
            ttft_slo_secs: Some(1.0),
            tpot_slo_secs: Some(0.05),
            e2el_slo_secs: None,
            max_sse_gap_p99_secs: Some(0.25),
            max_sse_gap_secs: None,
        };
        let m = Metrics::with_goodput_slo(slo);

        // Observe 100 gaps: 98 fast (0.02s) and 2 stalls (0.80s) => P99 = 0.80s, max = 0.80s.
        for _ in 0..98 {
            m.observe_sse_chunk_gap("qwen", 0.02);
        }
        m.observe_sse_chunk_gap("qwen", 0.80);
        m.observe_sse_chunk_gap("qwen", 0.80);

        assert_eq!(
            m.record_goodput_observation(
                "qwen",
                GoodputObservation {
                    completed_ok: true,
                    mode: RequestTimingMode::Streaming,
                    ttft_secs: Some(0.2),
                    tpot_secs: Some(0.02),
                    e2el_secs: Some(2.6),
                    p99_sse_gap_secs: Some(0.05),
                    max_sse_gap_secs: Some(0.10),
                    sse_chunk_count: 120,
                    output_tokens: Some(120),
                },
            ),
            GoodputOutcome::Met
        );
        assert_eq!(
            m.record_goodput_observation(
                "qwen",
                GoodputObservation {
                    completed_ok: true,
                    mode: RequestTimingMode::Streaming,
                    ttft_secs: Some(1.5),
                    tpot_secs: Some(0.02),
                    e2el_secs: Some(3.1),
                    p99_sse_gap_secs: Some(0.05),
                    max_sse_gap_secs: Some(0.10),
                    sse_chunk_count: 80,
                    output_tokens: Some(80),
                },
            ),
            GoodputOutcome::MissedTtft
        );
        assert_eq!(
            m.record_goodput_observation(
                "qwen",
                GoodputObservation {
                    completed_ok: true,
                    mode: RequestTimingMode::Streaming,
                    ttft_secs: Some(0.2),
                    tpot_secs: Some(0.08),
                    e2el_secs: Some(6.6),
                    p99_sse_gap_secs: Some(0.05),
                    max_sse_gap_secs: Some(0.10),
                    sse_chunk_count: 80,
                    output_tokens: Some(80),
                },
            ),
            GoodputOutcome::MissedTpot
        );
        assert_eq!(
            m.record_goodput_observation(
                "qwen",
                GoodputObservation {
                    completed_ok: true,
                    mode: RequestTimingMode::Streaming,
                    ttft_secs: Some(0.2),
                    tpot_secs: Some(0.02),
                    e2el_secs: Some(1.8),
                    p99_sse_gap_secs: Some(0.80),
                    max_sse_gap_secs: Some(0.80),
                    sse_chunk_count: 80,
                    output_tokens: Some(80),
                },
            ),
            GoodputOutcome::MissedSseGap
        );
        assert_eq!(
            m.record_goodput_observation(
                "qwen",
                GoodputObservation {
                    completed_ok: false,
                    mode: RequestTimingMode::Streaming,
                    ttft_secs: None,
                    tpot_secs: None,
                    e2el_secs: None,
                    p99_sse_gap_secs: None,
                    max_sse_gap_secs: None,
                    sse_chunk_count: 0,
                    output_tokens: None,
                },
            ),
            GoodputOutcome::Failed
        );
        // Missing evidence MUST return InsufficientEvidence and increment its own counter (NOT met).
        assert_eq!(
            m.record_goodput_observation(
                "qwen",
                GoodputObservation {
                    completed_ok: true,
                    mode: RequestTimingMode::Streaming,
                    ttft_secs: None,
                    tpot_secs: None,
                    e2el_secs: None,
                    p99_sse_gap_secs: None,
                    max_sse_gap_secs: None,
                    sse_chunk_count: 0,
                    output_tokens: None,
                },
            ),
            GoodputOutcome::InsufficientEvidence
        );

        let snap = m.service_telemetry_snapshot();
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].model_uid, "qwen");
        assert_eq!(snap[0].goodput_met, 1);
        assert_eq!(snap[0].goodput_insufficient_evidence, 1);
        assert_eq!(snap[0].goodput_total, 6);
        // Ratio excludes InsufficientEvidence from denominator: 1 / 5 = 0.2.
        assert!((snap[0].goodput_ratio.unwrap() - 0.2).abs() < 1e-6);
        assert_eq!(snap[0].goodput_output_tokens, 120);
        assert!((snap[0].sse_chunk_gap_p99_secs.unwrap() - 0.80).abs() < 1e-5);
        assert!((snap[0].sse_chunk_gap_max_secs.unwrap() - 0.80).abs() < 1e-5);

        let rendered = render_metrics(&m);
        assert!(
            rendered.contains("nebula_gateway_sse_chunk_gap_seconds_count{model_uid=\"qwen\"} 100")
        );
        assert!(rendered
            .contains("nebula_gateway_sse_chunk_gap_p99_seconds{model_uid=\"qwen\"} 0.800000"));
        assert!(rendered
            .contains("nebula_gateway_sse_chunk_gap_max_seconds{model_uid=\"qwen\"} 0.800000"));
        assert!(rendered.contains(
            "nebula_gateway_goodput_requests_total{model_uid=\"qwen\",outcome=\"met\"} 1"
        ));
        assert!(rendered.contains(
            "nebula_gateway_goodput_requests_total{model_uid=\"qwen\",outcome=\"missed_sse_gap\"} 1"
        ));
        assert!(rendered.contains(
            "nebula_gateway_goodput_requests_total{model_uid=\"qwen\",outcome=\"insufficient_evidence\"} 1"
        ));
        assert!(rendered.contains("nebula_gateway_goodput_ratio{model_uid=\"qwen\"} 0.200000"));
        assert!(
            rendered.contains("nebula_gateway_goodput_output_tokens_total{model_uid=\"qwen\"} 120")
        );
    }

    #[test]
    fn r22_case1_normal_101_frame_stream_golden_fixture_matches_evalith() {
        // Golden fixture: 101 content frames (1 first token + 100 inter-frame gaps).
        // Arrival gaps: 98 gaps of 20ms, 1 gap of 50ms, 1 single tail spike of 200ms.
        // Evalith linear-interpolated P99 on 100 sorted gaps [20*98, 50, 200]:
        //   rank = 0.99 * (100 - 1) = 98.01 -> lo=98 (50ms), hi=99 (200ms)
        //   sse_gap_p99_ms = 50 + (200 - 50) * 0.01 = 51.5 ms (0.0515 s)
        //   max_sse_chunk_gap_ms = 200.0 ms (0.200 s)
        let mut tracker = router::SseDecodeTracker::default();
        let t0 = std::time::Instant::now();
        let mut ts = t0 + std::time::Duration::from_millis(120); // TTFT = 120ms

        // First token
        assert!(tracker
            .feed_at(
                b"data: {\"choices\":[{\"delta\":{\"content\":\"tok0\"}}]}\n\n",
                ts
            )
            .is_none());

        // 98 gaps of 20ms, 1 gap of 50ms, 1 tail spike of 200ms (total 100 gaps)
        let mut gaps_ms = vec![20u64; 98];
        gaps_ms.push(50);
        gaps_ms.push(200);
        for (idx, gap_ms) in gaps_ms.iter().enumerate() {
            ts += std::time::Duration::from_millis(*gap_ms);
            let frame =
                format!("data: {{\"choices\":[{{\"delta\":{{\"content\":\"t{idx}\"}}}}]}}\n\n");
            let observed = tracker.feed_at(frame.as_bytes(), ts).unwrap();
            assert!((observed * 1000.0 - *gap_ms as f64).abs() < 1e-6);
        }
        // Trailing usage-only frame + [DONE]
        assert!(tracker
            .feed_at(
                b"data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":32,\"completion_tokens\":101}}\n\ndata: [DONE]\n\n",
                ts,
            )
            .is_none());

        let p99_ms = tracker.p99_sse_chunk_gap_secs().unwrap() * 1000.0;
        let max_ms = tracker.max_sse_chunk_gap_secs().unwrap() * 1000.0;
        let tpot_ms = tracker.finish_tpot_at(ts).unwrap() * 1000.0;
        let ttft_ms = 120.0;
        let e2el_ms = ts.saturating_duration_since(t0).as_secs_f64() * 1000.0;

        assert_eq!(tracker.content_chunk_count(), 101);
        assert_eq!(tracker.usage_only_chunk_count(), 1);
        assert!((p99_ms - 51.5).abs() < 1e-6, "p99_ms={p99_ms}");
        assert!((max_ms - 200.0).abs() < 1e-6, "max_ms={max_ms}");
        // Total decode time = 98*20 + 50 + 200 = 2210ms over 100 decode tokens => TPOT = 22.1ms.
        assert!((tpot_ms - 22.1).abs() < 1e-6, "tpot_ms={tpot_ms}");

        let obs = GoodputObservation::from_sse_tracker(
            &tracker,
            true,
            Some(ttft_ms / 1000.0),
            Some(tpot_ms / 1000.0),
            Some(e2el_ms / 1000.0),
        );
        assert_eq!(obs.mode, RequestTimingMode::Streaming);
        assert_eq!(obs.sse_chunk_count, 101);
        assert_eq!(obs.output_tokens, Some(101));

        // sse_gap_p99_ms = 80ms: p99=51.5ms <= 80ms => Met (even though max=200ms).
        let slo_pass = GoodputSloConfig {
            ttft_slo_secs: Some(0.500),
            tpot_slo_secs: Some(0.025),
            e2el_slo_secs: Some(3.000),
            max_sse_gap_p99_secs: Some(0.080),
            max_sse_gap_secs: None,
        };
        assert_eq!(slo_pass.classify(&obs), GoodputOutcome::Met);

        // Tightening sse_gap_p99_ms to 50ms => 51.5ms > 50ms => MissedSseGap.
        let slo_fail_p99 = GoodputSloConfig {
            max_sse_gap_p99_secs: Some(0.050),
            ..slo_pass
        };
        assert_eq!(slo_fail_p99.classify(&obs), GoodputOutcome::MissedSseGap);

        // Explicit max_sse_gap_secs = 150ms => max=200ms > 150ms => MissedSseGap.
        let slo_fail_max = GoodputSloConfig {
            max_sse_gap_secs: Some(0.150),
            ..slo_pass
        };
        assert_eq!(slo_fail_max.classify(&obs), GoodputOutcome::MissedSseGap);
    }

    #[test]
    fn r22_case2_single_token_single_frame_stream_na_vs_insufficient_evidence() {
        let mut tracker = router::SseDecodeTracker::default();
        let t0 = std::time::Instant::now();
        let ts = t0 + std::time::Duration::from_millis(200);
        tracker.feed_at(
            b"data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":1}}\n\ndata: [DONE]\n\n",
            ts,
        );

        let obs = GoodputObservation::from_sse_tracker(
            &tracker,
            true,
            Some(0.200),
            tracker.finish_tpot_at(ts),
            Some(0.200),
        );
        assert_eq!(obs.mode, RequestTimingMode::SingleToken);
        assert_eq!(obs.sse_chunk_count, 1);
        assert_eq!(obs.output_tokens, Some(1));
        assert!(obs.tpot_secs.is_none());
        assert!(obs.p99_sse_gap_secs.is_none());
        assert!(obs.max_sse_gap_secs.is_none());

        // SSE-only SLO (0 applicable SLOs evaluated) => InsufficientEvidence!
        let sse_only = GoodputSloConfig {
            ttft_slo_secs: None,
            tpot_slo_secs: None,
            e2el_slo_secs: None,
            max_sse_gap_p99_secs: Some(0.100),
            max_sse_gap_secs: None,
        };
        assert_eq!(
            sse_only.classify(&obs),
            GoodputOutcome::InsufficientEvidence
        );

        // TPOT+SSE-only SLO (0 applicable SLOs evaluated) => InsufficientEvidence!
        let decode_only = GoodputSloConfig {
            ttft_slo_secs: None,
            tpot_slo_secs: Some(0.050),
            e2el_slo_secs: None,
            max_sse_gap_p99_secs: Some(0.100),
            max_sse_gap_secs: Some(0.200),
        };
        assert_eq!(
            decode_only.classify(&obs),
            GoodputOutcome::InsufficientEvidence
        );

        // TTFT + TPOT + SSE SLO: TPOT & SSE are N/A, TTFT=200ms <= 500ms => Met!
        let ttft_and_sse = GoodputSloConfig {
            ttft_slo_secs: Some(0.500),
            tpot_slo_secs: Some(0.050),
            e2el_slo_secs: None,
            max_sse_gap_p99_secs: Some(0.100),
            max_sse_gap_secs: Some(0.200),
        };
        assert_eq!(ttft_and_sse.classify(&obs), GoodputOutcome::Met);

        // TTFT + SSE SLO with slow TTFT=800ms > 500ms => MissedTtft!
        let slow_obs = GoodputObservation {
            ttft_secs: Some(0.800),
            e2el_secs: Some(0.800),
            ..obs
        };
        assert_eq!(ttft_and_sse.classify(&slow_obs), GoodputOutcome::MissedTtft);
    }

    #[test]
    fn r22_case3_multi_token_single_sse_chunk_returns_insufficient_evidence() {
        let mut tracker = router::SseDecodeTracker::default();
        let t0 = std::time::Instant::now();
        let ts = t0 + std::time::Duration::from_millis(150);
        tracker.feed_at(
            b"data: {\"choices\":[{\"delta\":{\"content\":\"one two three four five six seven eight nine ten\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":16,\"completion_tokens\":10}}\n\ndata: [DONE]\n\n",
            ts,
        );

        let obs = GoodputObservation::from_sse_tracker(
            &tracker,
            true,
            Some(0.150),
            tracker.finish_tpot_at(ts),
            Some(0.150),
        );
        assert_eq!(obs.mode, RequestTimingMode::Streaming);
        assert_eq!(obs.sse_chunk_count, 1);
        assert_eq!(obs.output_tokens, Some(10));
        assert!(obs.p99_sse_gap_secs.is_none());
        assert!(obs.max_sse_gap_secs.is_none());

        // Even with TTFT + E2EL configured and passing, SSE smoothness is unobservable for a
        // multi-token single-chunk stream => InsufficientEvidence!
        let ttft_e2el_sse_p99 = GoodputSloConfig {
            ttft_slo_secs: Some(0.500),
            tpot_slo_secs: None,
            e2el_slo_secs: Some(2.000),
            max_sse_gap_p99_secs: Some(0.100),
            max_sse_gap_secs: None,
        };
        assert_eq!(
            ttft_e2el_sse_p99.classify(&obs),
            GoodputOutcome::InsufficientEvidence
        );

        // Same when max_sse_gap_secs is configured instead of max_sse_gap_p99_secs.
        let ttft_e2el_sse_max = GoodputSloConfig {
            ttft_slo_secs: Some(0.500),
            tpot_slo_secs: None,
            e2el_slo_secs: Some(2.000),
            max_sse_gap_p99_secs: None,
            max_sse_gap_secs: Some(0.200),
        };
        assert_eq!(
            ttft_e2el_sse_max.classify(&obs),
            GoodputOutcome::InsufficientEvidence
        );
    }

    #[test]
    fn r22_case4_non_streaming_evaluates_e2el_only_and_rejects_streaming_slos() {
        let obs_fast = GoodputObservation {
            completed_ok: true,
            mode: RequestTimingMode::NonStreaming,
            ttft_secs: None,
            tpot_secs: None,
            e2el_secs: Some(1.5),
            p99_sse_gap_secs: None,
            max_sse_gap_secs: None,
            sse_chunk_count: 0,
            output_tokens: Some(12),
        };
        let obs_slow = GoodputObservation {
            e2el_secs: Some(2.5),
            ..obs_fast
        };

        // E2EL-only SLO => evaluated normally.
        let e2el_only = GoodputSloConfig {
            ttft_slo_secs: None,
            tpot_slo_secs: None,
            e2el_slo_secs: Some(2.0),
            max_sse_gap_p99_secs: None,
            max_sse_gap_secs: None,
        };
        assert_eq!(e2el_only.classify(&obs_fast), GoodputOutcome::Met);
        assert_eq!(e2el_only.classify(&obs_slow), GoodputOutcome::MissedE2el);

        // Any streaming-only SLO configured (with or without E2EL) => InsufficientEvidence!
        let with_ttft = GoodputSloConfig {
            ttft_slo_secs: Some(0.5),
            ..e2el_only
        };
        assert_eq!(
            with_ttft.classify(&obs_fast),
            GoodputOutcome::InsufficientEvidence
        );

        let with_tpot = GoodputSloConfig {
            tpot_slo_secs: Some(0.05),
            ..e2el_only
        };
        assert_eq!(
            with_tpot.classify(&obs_fast),
            GoodputOutcome::InsufficientEvidence
        );

        let with_sse_p99 = GoodputSloConfig {
            max_sse_gap_p99_secs: Some(0.1),
            ..e2el_only
        };
        assert_eq!(
            with_sse_p99.classify(&obs_fast),
            GoodputOutcome::InsufficientEvidence
        );

        let with_sse_max = GoodputSloConfig {
            max_sse_gap_secs: Some(0.2),
            ..e2el_only
        };
        assert_eq!(
            with_sse_max.classify(&obs_fast),
            GoodputOutcome::InsufficientEvidence
        );
    }

    #[test]
    fn r22_case5_usage_only_sse_frame_returns_insufficient_evidence() {
        let mut tracker = router::SseDecodeTracker::default();
        let t0 = std::time::Instant::now();
        let ts = t0 + std::time::Duration::from_millis(60);
        tracker.feed_at(
            b"data: {\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5}}\n\ndata: [DONE]\n\n",
            ts,
        );
        assert_eq!(tracker.content_chunk_count(), 0);
        assert!(!tracker.has_content_chunks());
        assert_eq!(tracker.usage_only_chunk_count(), 1);
        assert!(!tracker.missing_usage());
        assert!(tracker.stream_completed());

        let obs = GoodputObservation::from_sse_tracker(
            &tracker,
            true,
            Some(0.060),
            tracker.finish_tpot_at(ts),
            Some(0.060),
        );
        assert!(obs.completed_ok);
        assert_eq!(obs.sse_chunk_count, 0);
        assert!(obs.ttft_secs.is_none());

        let slo = GoodputSloConfig {
            ttft_slo_secs: Some(0.5),
            tpot_slo_secs: Some(0.05),
            e2el_slo_secs: Some(2.0),
            max_sse_gap_p99_secs: Some(0.1),
            max_sse_gap_secs: None,
        };
        assert_eq!(slo.classify(&obs), GoodputOutcome::InsufficientEvidence);
    }

    #[test]
    fn r22_case6_missing_usage_returns_insufficient_evidence() {
        let mut tracker = router::SseDecodeTracker::default();
        let t0 = std::time::Instant::now();
        let t1 = t0 + std::time::Duration::from_millis(100);
        let t2 = t1 + std::time::Duration::from_millis(25);
        tracker.feed_at(
            b"data: {\"choices\":[{\"delta\":{\"content\":\"hello\"}}]}\n\n",
            t1,
        );
        tracker.feed_at(
            b"data: {\"choices\":[{\"delta\":{\"content\":\" world\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
            t2,
        );
        assert_eq!(tracker.content_chunk_count(), 2);
        assert!(tracker.missing_usage());
        assert_eq!(tracker.reported_output_tokens(), None);

        let obs = GoodputObservation::from_sse_tracker(
            &tracker,
            true,
            Some(0.100),
            tracker.finish_tpot_at(t2),
            Some(0.125),
        );
        assert!(obs.completed_ok);
        assert_eq!(obs.output_tokens, None);

        let slo = GoodputSloConfig {
            ttft_slo_secs: Some(0.5),
            tpot_slo_secs: Some(0.05),
            e2el_slo_secs: Some(2.0),
            max_sse_gap_p99_secs: Some(0.1),
            max_sse_gap_secs: None,
        };
        assert_eq!(slo.classify(&obs), GoodputOutcome::InsufficientEvidence);
    }

    #[test]
    fn r22_case7_aborted_or_incomplete_stream_always_returns_failed() {
        let slo = GoodputSloConfig {
            ttft_slo_secs: Some(0.5),
            tpot_slo_secs: Some(0.05),
            e2el_slo_secs: Some(2.0),
            max_sse_gap_p99_secs: Some(0.1),
            max_sse_gap_secs: Some(0.2),
        };

        // 7a. Stream terminated prematurely without [DONE] or finish_reason (transport EOF).
        let mut incomplete_tracker = router::SseDecodeTracker::default();
        let t0 = std::time::Instant::now();
        let t1 = t0 + std::time::Duration::from_millis(80);
        let t2 = t1 + std::time::Duration::from_millis(20);
        incomplete_tracker.feed_at(
            b"data: {\"choices\":[{\"delta\":{\"content\":\"part1\"}}]}\n\n",
            t1,
        );
        incomplete_tracker.feed_at(
            b"data: {\"choices\":[{\"delta\":{\"content\":\"part2\"}}]}\n\n",
            t2,
        );
        assert!(!incomplete_tracker.stream_completed());
        let incomplete_obs = GoodputObservation::from_sse_tracker(
            &incomplete_tracker,
            true,
            Some(0.080),
            incomplete_tracker.finish_tpot_at(t2),
            Some(0.100),
        );
        assert!(!incomplete_obs.completed_ok);
        assert_eq!(slo.classify(&incomplete_obs), GoodputOutcome::Failed);

        // 7b. Transport/client abort (`transport_ok = false`), even if [DONE] or tokens arrived.
        let mut aborted_tracker = router::SseDecodeTracker::default();
        aborted_tracker.feed_at(
            b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":1}}\n\ndata: [DONE]\n\n",
            t1,
        );
        let aborted_obs = GoodputObservation::from_sse_tracker(
            &aborted_tracker,
            false,
            Some(0.080),
            None,
            Some(0.080),
        );
        assert!(!aborted_obs.completed_ok);
        assert_eq!(slo.classify(&aborted_obs), GoodputOutcome::Failed);

        // 7c. Failed non-streaming request.
        let failed_non_stream = GoodputObservation {
            completed_ok: false,
            mode: RequestTimingMode::NonStreaming,
            ttft_secs: None,
            tpot_secs: None,
            e2el_secs: Some(0.1),
            p99_sse_gap_secs: None,
            max_sse_gap_secs: None,
            sse_chunk_count: 0,
            output_tokens: None,
        };
        assert_eq!(slo.classify(&failed_non_stream), GoodputOutcome::Failed);
    }

    #[test]
    fn r29_aborted_sse_and_missing_done_classified_as_failed_matching_evalith() {
        let slo = GoodputSloConfig {
            ttft_slo_secs: Some(1.0),
            tpot_slo_secs: None,
            e2el_slo_secs: None,
            max_sse_gap_p99_secs: None,
            max_sse_gap_secs: None,
        };
        let t0 = std::time::Instant::now();
        let ts = t0 + std::time::Duration::from_millis(100);

        let eval = |sse_bytes: &[u8]| -> (bool, bool, GoodputOutcome) {
            let mut tracker = router::SseDecodeTracker::default();
            tracker.feed_at(sse_bytes, ts);
            let obs = GoodputObservation::from_sse_tracker(
                &tracker,
                true,
                Some(0.100),
                tracker.finish_tpot_at(ts),
                Some(0.100),
            );
            (
                tracker.stream_aborted(),
                tracker.stream_completed(),
                slo.classify_observation(&obs),
            )
        };

        // Exact Evalith-shared HTTP 200 SSE byte payloads (1 content frame, completion_tokens=1, TTFT SLO=1000ms):
        // 1. finish_reason="stop" + data: [DONE] -> Met
        let (aborted, completed, outcome) = eval(
            b"data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":1}}\n\ndata: [DONE]\n\n",
        );
        assert!(!aborted);
        assert!(completed);
        assert_eq!(outcome, GoodputOutcome::Met);

        // 2. finish_reason="abort" + data: [DONE] -> Failed (even with [DONE]!)
        let (aborted, completed, outcome) = eval(
            b"data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"abort\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":1}}\n\ndata: [DONE]\n\n",
        );
        assert!(aborted);
        assert!(!completed);
        assert_eq!(outcome, GoodputOutcome::Failed);

        // 3. finish_reason="error" / "cancelled" / "canceled" / "aborted" / "failed" / "timeout" + [DONE] -> Failed
        for reason in [
            "error",
            "cancelled",
            "canceled",
            "aborted",
            "failed",
            "timeout",
        ] {
            let bytes = format!(
                "data: {{\"choices\":[{{\"delta\":{{\"content\":\"ok\"}},\"finish_reason\":\"{reason}\"}}],\"usage\":{{\"prompt_tokens\":10,\"completion_tokens\":1}}}}\n\ndata: [DONE]\n\n"
            );
            let (aborted, completed, outcome) = eval(bytes.as_bytes());
            assert!(aborted, "reason={reason}");
            assert!(!completed, "reason={reason}");
            assert_eq!(outcome, GoodputOutcome::Failed, "reason={reason}");
        }

        // 4. finish_reason="stop" + NO data: [DONE] -> Failed (matching Evalith 1:1!)
        let (aborted, completed, outcome) = eval(
            b"data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":1}}\n\n",
        );
        assert!(!aborted);
        assert!(!completed);
        assert_eq!(outcome, GoodputOutcome::Failed);

        // 5. Top-level SSE JSON error event + data: [DONE] -> Failed
        let (aborted, completed, outcome) = eval(
            b"data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":1}}\n\ndata: {\"error\":{\"message\":\"upstream abort\",\"type\":\"upstream_error\"}}\n\ndata: [DONE]\n\n",
        );
        assert!(aborted);
        assert!(!completed);
        assert_eq!(outcome, GoodputOutcome::Failed);
    }
}
