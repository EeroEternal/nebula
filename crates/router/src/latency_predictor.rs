//! Lightweight online TTFT / TPOT predictor for homogeneous inference pools.
//!
//! Inspired by `llm-d`'s Latency Predictor: uses stratified bucketing over
//! `(kv_cache_usage, prefix_match_ratio)` so rare traffic regimes are retained,
//! trains per-model Ridge-regularized linear models online from observed
//! request latencies, and returns `None` until warmed (or on solver failure)
//! so the router falls back cleanly to heuristic scoring.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

const DEFAULT_MIN_SAMPLES: usize = 10;
const DEFAULT_BUCKET_CAP: usize = 64;
const DEFAULT_RETRAIN_INTERVAL: usize = 10;
const RIDGE_LAMBDA: f64 = 1e-2;

#[derive(Debug, Clone, Copy, Default)]
pub struct LatencyFeatures {
    pub input_tokens: f64,
    pub pending_requests: f64,
    pub running_requests: f64,
    pub kv_cache_usage: f64,
    pub prefix_match_ratio: f64,
}

impl LatencyFeatures {
    fn ttft_vec(&self) -> [f64; 5] {
        let uncached_ratio = (1.0 - self.prefix_match_ratio.clamp(0.0, 1.0)).max(0.0);
        [
            1.0,
            (self.input_tokens.max(0.0) / 1000.0) * uncached_ratio,
            self.pending_requests.max(0.0),
            self.kv_cache_usage.clamp(0.0, 1.0),
            self.running_requests.max(0.0),
        ]
    }

    fn tpot_vec(&self) -> [f64; 4] {
        [
            1.0,
            self.running_requests.max(0.0),
            self.pending_requests.max(0.0),
            self.kv_cache_usage.clamp(0.0, 1.0),
        ]
    }

    fn bucket_key(&self) -> (u8, u8) {
        let kv_b = (self.kv_cache_usage.clamp(0.0, 0.999) * 10.0).floor() as u8;
        let pfx_b = (self.prefix_match_ratio.clamp(0.0, 0.999) * 4.0).floor() as u8;
        (kv_b, pfx_b)
    }
}

#[derive(Clone)]
struct Sample {
    features: LatencyFeatures,
    ttft_ms: Option<f64>,
    tpot_ms: Option<f64>,
}

#[derive(Debug, Clone, Copy)]
pub struct RooflinePrefillSample {
    /// Total uncached prefill tokens executed in the step ($\sum t_{\text{uc}}$).
    pub sum_t_uc: f64,
    /// Attention quadratic work term $\sum (t_{\text{uc}} t_c + t_{\text{uc}}(t_{\text{uc}}+1)/2)$.
    pub sum_quad: f64,
    /// Restored/L2-fetched tokens in the step ($\sum t_{\text{rst}}$).
    pub sum_t_rst: f64,
    /// Measured GPU step latency in milliseconds.
    pub step_ms: f64,
}

impl RooflinePrefillSample {
    pub fn from_single_seq(t_uc: f64, t_c: f64, t_rst: f64, step_ms: f64) -> Self {
        let quad = t_uc * t_c + 0.5 * t_uc * (t_uc + 1.0);
        Self {
            sum_t_uc: t_uc,
            sum_quad: quad,
            sum_t_rst: t_rst,
            step_ms,
        }
    }

    fn feature_vec(&self) -> [f64; 4] {
        [
            1.0,
            self.sum_t_uc.max(0.0) / 1_000.0,
            self.sum_quad.max(0.0) / 1_000_000.0,
            self.sum_t_rst.max(0.0) / 1_000.0,
        ]
    }
}

/// MoE + speculative decode step observation for physics-based Roofline NNLS:
/// $T_D^{\text{iter}}(B) = d_0 + d_1 [1 - (1 - k/E)^{t_{\text{fwd}} B}] + d_2 B$.
#[derive(Debug, Clone, Copy)]
pub struct RooflineDecodeSample {
    pub batch_size: f64,
    /// Active experts per token divided by total routed experts (`k / E`, e.g. `8/256`).
    pub expert_activation_ratio: f64,
    /// Forward tokens per sequence per step (`1.0` standard decode, `1 + K` speculative verify).
    pub tokens_per_seq: f64,
    pub step_ms: f64,
}

impl RooflineDecodeSample {
    fn feature_vec(&self) -> [f64; 3] {
        let b = self.batch_size.max(0.0);
        let p = self.expert_activation_ratio.clamp(0.0, 1.0);
        let t_fwd = self.tokens_per_seq.max(1.0);
        let moe_occ = if p <= 0.0 || b <= 0.0 {
            0.0
        } else {
            1.0 - (1.0 - p).powf(t_fwd * b)
        };
        [1.0, moe_occ, b]
    }
}

/// Online Roofline-calibrated bandwidth and prefill compute rates derived from fitted NNLS weights.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RooflineCalibration {
    pub prefill_rate_tok_s: f64,
    pub l2_fetch_rate_tok_s: Option<f64>,
}

#[derive(Default)]
struct ModelPredictorState {
    buckets: HashMap<(u8, u8), VecDeque<Sample>>,
    ttft_weights: Option<[f64; 5]>,
    tpot_weights: Option<[f64; 4]>,
    roofline_prefill_samples: VecDeque<RooflinePrefillSample>,
    roofline_decode_samples: VecDeque<RooflineDecodeSample>,
    roofline_prefill_weights: Option<[f64; 4]>,
    roofline_decode_weights: Option<[f64; 3]>,
    samples_since_retrain: usize,
    total_samples: usize,
}

pub struct OnlineLatencyPredictor {
    enabled: AtomicBool,
    min_samples: usize,
    bucket_cap: usize,
    retrain_interval: usize,
    models: Mutex<HashMap<String, ModelPredictorState>>,
}

impl Default for OnlineLatencyPredictor {
    fn default() -> Self {
        let enabled = std::env::var("NEBULA_LATENCY_PREDICTOR")
            .ok()
            .map(|v| {
                let s = v.trim().to_ascii_lowercase();
                s == "1" || s == "true" || s == "yes"
            })
            .unwrap_or(false);
        Self::new(enabled)
    }
}

impl OnlineLatencyPredictor {
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled: AtomicBool::new(enabled),
            min_samples: DEFAULT_MIN_SAMPLES,
            bucket_cap: DEFAULT_BUCKET_CAP,
            retrain_interval: DEFAULT_RETRAIN_INTERVAL,
            models: Mutex::new(HashMap::new()),
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Relaxed);
    }

    pub fn record_sample(
        &self,
        model_uid: &str,
        features: LatencyFeatures,
        ttft_ms: Option<f64>,
        tpot_ms: Option<f64>,
    ) {
        if !self.is_enabled() {
            return;
        }
        let valid_ttft = ttft_ms.filter(|v| v.is_finite() && *v >= 0.0);
        let valid_tpot = tpot_ms.filter(|v| v.is_finite() && *v >= 0.0);
        if valid_ttft.is_none() && valid_tpot.is_none() {
            return;
        }

        let mut map = self.models.lock().unwrap_or_else(|e| e.into_inner());
        let st = map.entry(model_uid.to_string()).or_default();
        let bkey = features.bucket_key();
        let bucket = st.buckets.entry(bkey).or_default();
        if bucket.len() >= self.bucket_cap {
            bucket.pop_front();
        }
        bucket.push_back(Sample {
            features,
            ttft_ms: valid_ttft,
            tpot_ms: valid_tpot,
        });
        st.total_samples += 1;
        st.samples_since_retrain += 1;

        let should_retrain = (st.ttft_weights.is_none() && st.total_samples >= self.min_samples)
            || st.samples_since_retrain >= self.retrain_interval;
        if should_retrain && st.total_samples >= self.min_samples {
            st.samples_since_retrain = 0;
            let ttft_rows: Vec<([f64; 5], f64)> = st
                .buckets
                .values()
                .flat_map(|q| q.iter())
                .filter_map(|s| s.ttft_ms.map(|y| (s.features.ttft_vec(), y)))
                .collect();
            if ttft_rows.len() >= self.min_samples {
                st.ttft_weights = fit_ridge::<5>(&ttft_rows, RIDGE_LAMBDA);
            }
            let tpot_rows: Vec<([f64; 4], f64)> = st
                .buckets
                .values()
                .flat_map(|q| q.iter())
                .filter_map(|s| s.tpot_ms.map(|y| (s.features.tpot_vec(), y)))
                .collect();
            if tpot_rows.len() >= self.min_samples {
                st.tpot_weights = fit_ridge::<4>(&tpot_rows, RIDGE_LAMBDA);
            }
        }
    }

    pub fn predict_ttft_ms(&self, model_uid: &str, features: &LatencyFeatures) -> Option<f64> {
        if !self.is_enabled() {
            return None;
        }
        let map = self.models.lock().unwrap_or_else(|e| e.into_inner());
        let w = map.get(model_uid)?.ttft_weights?;
        let x = features.ttft_vec();
        let pred: f64 = w.iter().zip(x.iter()).map(|(wi, xi)| wi * xi).sum();
        if pred.is_finite() {
            Some(pred.max(0.0))
        } else {
            None
        }
    }

    pub fn predict_tpot_ms(&self, model_uid: &str, features: &LatencyFeatures) -> Option<f64> {
        if !self.is_enabled() {
            return None;
        }
        let map = self.models.lock().unwrap_or_else(|e| e.into_inner());
        let w = map.get(model_uid)?.tpot_weights?;
        let x = features.tpot_vec();
        let pred: f64 = w.iter().zip(x.iter()).map(|(wi, xi)| wi * xi).sum();
        if pred.is_finite() {
            Some(pred.max(0.0))
        } else {
            None
        }
    }

    pub fn bucket_count(&self, model_uid: &str) -> usize {
        self.models
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(model_uid)
            .map(|s| s.buckets.len())
            .unwrap_or(0)
    }

    /// Record a physics-based Prefill step observation and refit non-negative Roofline NNLS
    /// coefficients (`c0, c1, c2, c3 >= 0`).
    pub fn record_roofline_prefill_step(&self, model_uid: &str, sample: RooflinePrefillSample) {
        if !self.is_enabled() || !sample.step_ms.is_finite() || sample.step_ms < 0.0 {
            return;
        }
        let mut map = self.models.lock().unwrap_or_else(|e| e.into_inner());
        let st = map.entry(model_uid.to_string()).or_default();
        if st.roofline_prefill_samples.len() >= DEFAULT_BUCKET_CAP * 4 {
            st.roofline_prefill_samples.pop_front();
        }
        st.roofline_prefill_samples.push_back(sample);
        if st.roofline_prefill_samples.len() >= self.min_samples {
            let rows: Vec<([f64; 4], f64)> = st
                .roofline_prefill_samples
                .iter()
                .map(|s| (s.feature_vec(), s.step_ms))
                .collect();
            st.roofline_prefill_weights = fit_nnls::<4>(&rows, 1e-4, 200);
        }
    }

    /// Record a physics-based MoE Decode step observation and refit non-negative Roofline NNLS
    /// coefficients (`d0, d1, d2 >= 0`).
    pub fn record_roofline_decode_step(&self, model_uid: &str, sample: RooflineDecodeSample) {
        if !self.is_enabled() || !sample.step_ms.is_finite() || sample.step_ms < 0.0 {
            return;
        }
        let mut map = self.models.lock().unwrap_or_else(|e| e.into_inner());
        let st = map.entry(model_uid.to_string()).or_default();
        if st.roofline_decode_samples.len() >= DEFAULT_BUCKET_CAP * 4 {
            st.roofline_decode_samples.pop_front();
        }
        st.roofline_decode_samples.push_back(sample);
        if st.roofline_decode_samples.len() >= self.min_samples {
            let rows: Vec<([f64; 3], f64)> = st
                .roofline_decode_samples
                .iter()
                .map(|s| (s.feature_vec(), s.step_ms))
                .collect();
            st.roofline_decode_weights = fit_nnls::<3>(&rows, 1e-4, 200);
        }
    }

    pub fn predict_roofline_prefill_ms(
        &self,
        model_uid: &str,
        sample: &RooflinePrefillSample,
    ) -> Option<f64> {
        if !self.is_enabled() {
            return None;
        }
        let map = self.models.lock().unwrap_or_else(|e| e.into_inner());
        let w = map.get(model_uid)?.roofline_prefill_weights?;
        let x = sample.feature_vec();
        let pred: f64 = w.iter().zip(x.iter()).map(|(wi, xi)| wi * xi).sum();
        pred.is_finite().then(|| pred.max(0.0))
    }

    pub fn predict_roofline_decode_ms(
        &self,
        model_uid: &str,
        sample: &RooflineDecodeSample,
    ) -> Option<f64> {
        if !self.is_enabled() {
            return None;
        }
        let map = self.models.lock().unwrap_or_else(|e| e.into_inner());
        let w = map.get(model_uid)?.roofline_decode_weights?;
        let x = sample.feature_vec();
        let pred: f64 = w.iter().zip(x.iter()).map(|(wi, xi)| wi * xi).sum();
        pred.is_finite().then(|| pred.max(0.0))
    }

    pub fn roofline_prefill_weights(&self, model_uid: &str) -> Option<[f64; 4]> {
        self.models
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(model_uid)?
            .roofline_prefill_weights
    }

    pub fn roofline_decode_weights(&self, model_uid: &str) -> Option<[f64; 3]> {
        self.models
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(model_uid)?
            .roofline_decode_weights
    }

    /// Derive hardware-calibrated prefill compute rate and L2 restore bandwidth (tokens/sec)
    /// from the fitted Roofline NNLS prefill weights `[c0, c1 (ms/1K uncached), c2, c3 (ms/1K restored)]`.
    pub fn roofline_calibration(&self, model_uid: &str) -> Option<RooflineCalibration> {
        let w = self.roofline_prefill_weights(model_uid)?;
        if !w[1].is_finite() || w[1] <= 1e-3 {
            return None;
        }
        // w[1] is ms per 1,000 uncached tokens -> tok/s = 1_000_000 / w[1].
        let prefill_rate_tok_s = (1_000_000.0 / w[1]).clamp(1_000.0, 500_000.0);
        let l2_fetch_rate_tok_s = (w[3].is_finite() && w[3] > 1e-3)
            .then(|| (1_000_000.0 / w[3]).clamp(5_000.0, 500_000.0));
        Some(RooflineCalibration {
            prefill_rate_tok_s,
            l2_fetch_rate_tok_s,
        })
    }
}

/// Non-Negative Least Squares (`min_{w >= 0} ||X w - y||^2 + lambda ||w||^2`) via
/// cyclic projected Gauss-Seidel coordinate descent. Always returns strictly non-negative,
/// finite physical Roofline coefficients (`w[i] >= 0.0`).
#[allow(clippy::needless_range_loop)]
fn fit_nnls<const D: usize>(
    rows: &[([f64; D], f64)],
    lambda: f64,
    max_iters: usize,
) -> Option<[f64; D]> {
    if rows.is_empty() {
        return None;
    }
    let mut g = [[0.0_f64; D]; D];
    let mut b = [0.0_f64; D];
    for (x, y) in rows {
        for i in 0..D {
            b[i] += x[i] * y;
            for j in 0..D {
                g[i][j] += x[i] * x[j];
            }
        }
    }
    for i in 0..D {
        g[i][i] += if i == 0 { 1e-8 } else { lambda };
    }
    let mut w = [0.0_f64; D];
    for _ in 0..max_iters {
        let mut max_delta = 0.0_f64;
        for i in 0..D {
            let diag = g[i][i];
            if diag <= 1e-12 {
                continue;
            }
            let mut dot = 0.0_f64;
            for j in 0..D {
                if j != i {
                    dot += g[i][j] * w[j];
                }
            }
            let updated = ((b[i] - dot) / diag).max(0.0);
            let delta = (updated - w[i]).abs();
            if delta > max_delta {
                max_delta = delta;
            }
            w[i] = updated;
        }
        if max_delta < 1e-9 {
            break;
        }
    }
    if w.iter().all(|v| v.is_finite() && *v >= 0.0) {
        Some(w)
    } else {
        None
    }
}

/// Solve `(X^T X + lambda * I) w = X^T y` using Gaussian elimination with
/// partial pivoting. Returns `None` if the system is singular.
#[allow(clippy::needless_range_loop)]
fn fit_ridge<const D: usize>(rows: &[([f64; D], f64)], lambda: f64) -> Option<[f64; D]> {
    let mut a = [[0.0_f64; D]; D];
    let mut b = [0.0_f64; D];
    for (x, y) in rows {
        for i in 0..D {
            b[i] += x[i] * y;
            for j in 0..D {
                a[i][j] += x[i] * x[j];
            }
        }
    }
    for i in 0..D {
        // Do not penalize the intercept (index 0)
        if i > 0 {
            a[i][i] += lambda;
        } else {
            a[i][i] += 1e-6;
        }
    }

    // Gaussian elimination with partial pivoting
    for col in 0..D {
        let mut pivot_row = col;
        let mut max_val = a[col][col].abs();
        for row in (col + 1)..D {
            let v = a[row][col].abs();
            if v > max_val {
                max_val = v;
                pivot_row = row;
            }
        }
        if max_val < 1e-12 {
            return None;
        }
        if pivot_row != col {
            a.swap(col, pivot_row);
            b.swap(col, pivot_row);
        }
        let pivot = a[col][col];
        for row in (col + 1)..D {
            let factor = a[row][col] / pivot;
            for j in col..D {
                a[row][j] -= factor * a[col][j];
            }
            b[row] -= factor * b[col];
        }
    }

    let mut w = [0.0_f64; D];
    for i in (0..D).rev() {
        let mut sum = b[i];
        for j in (i + 1)..D {
            sum -= a[i][j] * w[j];
        }
        w[i] = sum / a[i][i];
        if !w[i].is_finite() {
            return None;
        }
    }
    Some(w)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cold_predictor_returns_none_for_heuristic_fallback() {
        let pred = OnlineLatencyPredictor::new(true);
        let f = LatencyFeatures {
            input_tokens: 1000.0,
            pending_requests: 2.0,
            running_requests: 1.0,
            kv_cache_usage: 0.3,
            prefix_match_ratio: 0.0,
        };
        assert!(pred.predict_ttft_ms("m1", &f).is_none());
        assert!(pred.predict_tpot_ms("m1", &f).is_none());
    }

    #[test]
    fn online_predictor_learns_ttft_and_tpot_linearly() {
        let pred = OnlineLatencyPredictor::new(true);
        for i in 0..20 {
            let input_tokens = 500.0 + (i as f64) * 200.0;
            let pending = (i % 5) as f64;
            let running = ((i + 1) % 4) as f64;
            let kv = 0.1 + ((i % 4) as f64) * 0.2;
            let prefix_hit = if i % 2 == 0 { 0.0 } else { 0.5 };
            let f = LatencyFeatures {
                input_tokens,
                pending_requests: pending,
                running_requests: running,
                kv_cache_usage: kv,
                prefix_match_ratio: prefix_hit,
            };
            let uncached_k = (input_tokens / 1000.0) * (1.0 - prefix_hit);
            let true_ttft = 20.0 + 15.0 * uncached_k + 30.0 * pending;
            let true_tpot = 10.0 + 4.0 * running + 2.0 * pending;
            pred.record_sample("m1", f, Some(true_ttft), Some(true_tpot));
        }

        let probe = LatencyFeatures {
            input_tokens: 2000.0,
            pending_requests: 3.0,
            running_requests: 2.0,
            kv_cache_usage: 0.4,
            prefix_match_ratio: 0.5,
        };
        let p_ttft = pred.predict_ttft_ms("m1", &probe).expect("trained ttft");
        let p_tpot = pred.predict_tpot_ms("m1", &probe).expect("trained tpot");
        // Expected: ttft = 20 + 15*(2*0.5) + 30*3 = 125.0; tpot = 10 + 4*2 + 2*3 = 24.0
        assert!((p_ttft - 125.0).abs() < 2.0, "p_ttft={p_ttft}");
        assert!((p_tpot - 24.0).abs() < 1.0, "p_tpot={p_tpot}");
    }

    #[test]
    fn stratified_bucketing_retains_rare_cold_regimes() {
        let pred = OnlineLatencyPredictor::new(true);
        // Record 10 rare cold samples
        for i in 0..10 {
            pred.record_sample(
                "m1",
                LatencyFeatures {
                    input_tokens: 1000.0 + (i as f64) * 100.0,
                    pending_requests: 0.0,
                    running_requests: 1.0,
                    kv_cache_usage: 0.05,
                    prefix_match_ratio: 0.0,
                },
                Some(50.0),
                None,
            );
        }
        // Flood with 200 warm high-kv samples in a different bucket
        for _ in 0..200 {
            pred.record_sample(
                "m1",
                LatencyFeatures {
                    input_tokens: 1000.0,
                    pending_requests: 5.0,
                    running_requests: 4.0,
                    kv_cache_usage: 0.85,
                    prefix_match_ratio: 0.9,
                },
                Some(120.0),
                None,
            );
        }
        assert_eq!(pred.bucket_count("m1"), 2);
    }

    #[test]
    fn roofline_nnls_fits_prefill_and_moe_decode_within_five_percent_and_non_negative() {
        let pred = OnlineLatencyPredictor::new(true);
        // True Prefill Roofline: T_P = 3.5 + 12.0*(t_uc/1e3) + 0.45*(quad/1e6) + 1.8*(t_rst/1e3)
        for i in 0..24 {
            let t_uc = 512.0 + (i as f64) * 256.0;
            let t_c = ((i % 6) as f64) * 2048.0;
            let t_rst = ((i % 4) as f64) * 512.0;
            let quad = t_uc * t_c + 0.5 * t_uc * (t_uc + 1.0);
            let true_ms = 3.5
                + 12.0 * (t_uc / 1_000.0)
                + 0.45 * (quad / 1_000_000.0)
                + 1.8 * (t_rst / 1_000.0);
            pred.record_roofline_prefill_step(
                "dsv41",
                RooflinePrefillSample {
                    sum_t_uc: t_uc,
                    sum_quad: quad,
                    sum_t_rst: t_rst,
                    step_ms: true_ms,
                },
            );
        }
        let pw = pred
            .roofline_prefill_weights("dsv41")
            .expect("prefill nnls");
        assert!(
            pw.iter().all(|&c| c >= 0.0),
            "all weights must be >= 0: {pw:?}"
        );
        let cal = pred.roofline_calibration("dsv41").expect("calibration");
        // True c1 = 12.0 ms/1K tok -> ~83,333 tok/s; c3 = 1.8 ms/1K tok -> ~555K clamped to 500K.
        assert!(
            (cal.prefill_rate_tok_s - 83_333.3).abs() / 83_333.3 < 0.15,
            "unexpected calibrated prefill_rate_tok_s={}",
            cal.prefill_rate_tok_s
        );
        assert!(cal.l2_fetch_rate_tok_s.is_some());
        let probe_p = RooflinePrefillSample::from_single_seq(4096.0, 8192.0, 1024.0, 0.0);
        let expected_p = 3.5
            + 12.0 * (probe_p.sum_t_uc / 1_000.0)
            + 0.45 * (probe_p.sum_quad / 1_000_000.0)
            + 1.8 * (probe_p.sum_t_rst / 1_000.0);
        let got_p = pred
            .predict_roofline_prefill_ms("dsv41", &probe_p)
            .expect("pred p");
        let rel_err_p = (got_p - expected_p).abs() / expected_p;
        assert!(
            rel_err_p < 0.05,
            "prefill roofline rel_err={rel_err_p:.4} (got={got_p:.3}, expected={expected_p:.3})"
        );

        // True MoE Decode Roofline: T_D(B) = 1.2 + 8.5 * [1 - (1 - 8/256)^(4*B)] + 0.18 * B
        for i in 1..=20 {
            let b = (i * 2) as f64;
            let occ = 1.0 - (1.0 - 8.0 / 256.0_f64).powf(4.0 * b);
            let true_ms = 1.2 + 8.5 * occ + 0.18 * b;
            pred.record_roofline_decode_step(
                "dsv41",
                RooflineDecodeSample {
                    batch_size: b,
                    expert_activation_ratio: 8.0 / 256.0,
                    tokens_per_seq: 4.0,
                    step_ms: true_ms,
                },
            );
        }
        let dw = pred.roofline_decode_weights("dsv41").expect("decode nnls");
        assert!(
            dw.iter().all(|&d| d >= 0.0),
            "all decode weights >= 0: {dw:?}"
        );
        let probe_d = RooflineDecodeSample {
            batch_size: 16.0,
            expert_activation_ratio: 8.0 / 256.0,
            tokens_per_seq: 4.0,
            step_ms: 0.0,
        };
        let expected_d = 1.2 + 8.5 * (1.0 - (1.0 - 8.0 / 256.0_f64).powf(64.0)) + 0.18 * 16.0;
        let got_d = pred
            .predict_roofline_decode_ms("dsv41", &probe_d)
            .expect("pred d");
        let rel_err_d = (got_d - expected_d).abs() / expected_d;
        assert!(
            rel_err_d < 0.05,
            "decode roofline rel_err={rel_err_d:.4} (got={got_d:.3}, expected={expected_d:.3})"
        );
    }
}
