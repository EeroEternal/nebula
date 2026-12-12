//! Statistical-significance online Prefill/Decode split planner (Phase 3).
//!
//! Evaluates candidate `(P, D)` splits across `m` recent Roofline throughput slices
//! (`Theta_i(P, D) = min(P * mu_P_i / demand_P_i, D * mu_D_i / demand_D_i)`), and
//! emits a CAS role switch ONLY when the mean relative gain exceeds `z * sigma_g / sqrt(m)`
//! (default `z = 2.0`, `m = 10`) AND the cooldown period (`120s`) has elapsed.

use serde::{Deserialize, Serialize};

/// Default number of 60-second time slices in the significance evaluation window.
pub const DEFAULT_PD_PLANNER_WINDOW_SLICES: usize = 10;
/// Default z-score threshold (`mean_gain > 2 * std_err`, ~95% one-sided confidence).
pub const DEFAULT_PD_PLANNER_Z_THRESHOLD: f64 = 2.0;
/// Default minimum cooldown between consecutive P/D role switches (120 seconds).
pub const DEFAULT_PD_PLANNER_COOLDOWN_MS: u64 = 120_000;

/// One aggregated observation slice (e.g. 60 s) produced from Roofline NNLS capacity
/// estimates and observed cluster prefill/decode token demand.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct PdThroughputSlice {
    /// Per-Prefill-worker effective prefill capacity (tokens/sec).
    pub prefill_cap_tok_s: f64,
    /// Per-Decode-worker effective decode capacity (tokens/sec).
    pub decode_cap_tok_s: f64,
    /// Observed cluster prefill demand (tokens/sec).
    pub prefill_demand_tok_s: f64,
    /// Observed cluster decode demand (tokens/sec).
    pub decode_demand_tok_s: f64,
}

impl PdThroughputSlice {
    /// Effective normalized throughput $\Theta(P, D) = \min(\frac{P \mu_P}{D_P}, \frac{D \mu_D}{D_D})$
    /// (requests-equivalent scaling factor supported by `(p_workers, d_workers)`).
    pub fn effective_throughput(&self, p_workers: usize, d_workers: usize) -> f64 {
        let p_ratio = if self.prefill_demand_tok_s > 1e-6 {
            (p_workers as f64 * self.prefill_cap_tok_s.max(0.0)) / self.prefill_demand_tok_s
        } else {
            f64::INFINITY
        };
        let d_ratio = if self.decode_demand_tok_s > 1e-6 {
            (d_workers as f64 * self.decode_cap_tok_s.max(0.0)) / self.decode_demand_tok_s
        } else {
            f64::INFINITY
        };
        let out = p_ratio.min(d_ratio);
        if out.is_finite() {
            out.max(0.0)
        } else {
            0.0
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct OnlinePdPlannerConfig {
    pub window_slices: usize,
    pub z_threshold: f64,
    pub cooldown_ms: u64,
    pub min_prefill: usize,
    pub min_decode: usize,
    /// Minimum absolute mean relative gain (e.g. `0.03` = 3%) to avoid churning on tiny diffs.
    pub min_mean_gain: f64,
}

impl Default for OnlinePdPlannerConfig {
    fn default() -> Self {
        Self {
            window_slices: DEFAULT_PD_PLANNER_WINDOW_SLICES,
            z_threshold: DEFAULT_PD_PLANNER_Z_THRESHOLD,
            cooldown_ms: DEFAULT_PD_PLANNER_COOLDOWN_MS,
            min_prefill: 1,
            min_decode: 1,
            min_mean_gain: 0.03,
        }
    }
}

/// Statistically verified P/D role split recommendation ready for CAS commit.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PdSplitDecision {
    pub from_prefill: usize,
    pub from_decode: usize,
    pub to_prefill: usize,
    pub to_decode: usize,
    pub mean_relative_gain: f64,
    pub std_error: f64,
    pub z_score: f64,
}

/// Stateful online P/D planner enforcing cooldown and statistical significance gating.
#[derive(Debug, Clone)]
pub struct OnlinePdPlanner {
    config: OnlinePdPlannerConfig,
    last_switch_ms: Option<u64>,
}

impl OnlinePdPlanner {
    pub fn new(config: OnlinePdPlannerConfig) -> Self {
        Self {
            config,
            last_switch_ms: None,
        }
    }

    pub fn last_switch_ms(&self) -> Option<u64> {
        self.last_switch_ms
    }

    /// Record a committed CAS role switch timestamp so cooldown starts only after durable commit.
    pub fn record_switch(&mut self, now_ms: u64) {
        self.last_switch_ms = Some(now_ms);
    }

    /// Evaluate candidate `(P, D)` splits on the latest `slices` and return `Some(decision)`
    /// ONLY when a candidate passes both cooldown and $\bar{g} > z \cdot \sigma_g / \sqrt{m}$.
    pub fn evaluate_and_record(
        &mut self,
        total_workers: usize,
        current_p: usize,
        slices: &[PdThroughputSlice],
        now_ms: u64,
    ) -> Option<PdSplitDecision> {
        let decision = self.evaluate(total_workers, current_p, slices, now_ms)?;
        self.last_switch_ms = Some(now_ms);
        Some(decision)
    }

    pub fn evaluate(
        &self,
        total_workers: usize,
        current_p: usize,
        slices: &[PdThroughputSlice],
        now_ms: u64,
    ) -> Option<PdSplitDecision> {
        if slices.len() < self.config.window_slices.max(2) {
            return None;
        }
        if total_workers < self.config.min_prefill + self.config.min_decode {
            return None;
        }
        if let Some(last) = self.last_switch_ms {
            if now_ms.saturating_sub(last) < self.config.cooldown_ms {
                return None;
            }
        }
        let current_d = total_workers.checked_sub(current_p)?;
        if current_p < self.config.min_prefill || current_d < self.config.min_decode {
            return None;
        }

        let window = &slices[slices.len() - self.config.window_slices..];
        let m = window.len() as f64;
        let max_p = total_workers - self.config.min_decode;

        let mut best: Option<PdSplitDecision> = None;
        for cand_p in self.config.min_prefill..=max_p {
            if cand_p == current_p {
                continue;
            }
            let cand_d = total_workers - cand_p;
            let mut gains = Vec::with_capacity(window.len());
            for s in window {
                let base = s.effective_throughput(current_p, current_d);
                let cand = s.effective_throughput(cand_p, cand_d);
                if base <= 1e-9 {
                    continue;
                }
                gains.push((cand - base) / base);
            }
            if gains.len() < self.config.window_slices {
                continue;
            }
            let mean = gains.iter().sum::<f64>() / m;
            if mean < self.config.min_mean_gain {
                continue;
            }
            let var = gains
                .iter()
                .map(|g| {
                    let d = g - mean;
                    d * d
                })
                .sum::<f64>()
                / (m - 1.0);
            let std_err = var.max(0.0).sqrt() / m.sqrt();
            // Require strictly positive mean above z * standard_error (when std_err == 0,
            // every slice had identical positive gain >= min_mean_gain -> passes).
            let passes = if std_err <= 1e-12 {
                mean >= self.config.min_mean_gain
            } else {
                mean > self.config.z_threshold * std_err
            };
            if !passes {
                continue;
            }
            let z_score = if std_err <= 1e-12 {
                f64::INFINITY
            } else {
                mean / std_err
            };
            let candidate = PdSplitDecision {
                from_prefill: current_p,
                from_decode: current_d,
                to_prefill: cand_p,
                to_decode: cand_d,
                mean_relative_gain: mean,
                std_error: std_err,
                z_score,
            };
            if best.is_none_or(|b| candidate.mean_relative_gain > b.mean_relative_gain) {
                best = Some(candidate);
            }
        }
        best
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sustained_prefill_bottleneck_passes_significance_and_respects_cooldown() {
        let mut planner = OnlinePdPlanner::new(OnlinePdPlannerConfig::default());
        // 8 workers currently split (2P, 6D), but prefill demand is heavy so (4P, 4D) doubles throughput.
        let slices: Vec<PdThroughputSlice> = (0..10)
            .map(|i| PdThroughputSlice {
                prefill_cap_tok_s: 20_000.0,
                decode_cap_tok_s: 10_000.0,
                prefill_demand_tok_s: 75_000.0 + (i as f64) * 500.0,
                decode_demand_tok_s: 35_000.0,
            })
            .collect();

        let dec = planner
            .evaluate_and_record(8, 2, &slices, 1_000_000)
            .expect("sustained imbalance must trigger switch");
        assert_eq!((dec.to_prefill, dec.to_decode), (4, 4));
        assert!(dec.mean_relative_gain > 0.5);
        assert!(dec.z_score > 2.0);

        // Inside 120s cooldown -> suppressed!
        assert!(planner.evaluate(8, 2, &slices, 1_060_000).is_none());
        // After 120s cooldown -> allowed again.
        assert!(planner.evaluate(8, 2, &slices, 1_125_000).is_some());
    }

    #[test]
    fn transient_noisy_spike_fails_significance_gate_and_avoids_thrashing() {
        let planner = OnlinePdPlanner::new(OnlinePdPlannerConfig::default());
        // 8 balanced slices + 2 extreme opposite spikes -> high variance, fails bar_g > 2 * SE.
        let mut slices = Vec::new();
        for i in 0..10 {
            let (p_dem, d_dem) = match i {
                8 => (90_000.0, 20_000.0), // brief prefill spike
                9 => (15_000.0, 60_000.0), // brief decode spike
                _ => (40_000.0, 40_000.0), // balanced around (4P, 4D)
            };
            slices.push(PdThroughputSlice {
                prefill_cap_tok_s: 10_000.0,
                decode_cap_tok_s: 10_000.0,
                prefill_demand_tok_s: p_dem,
                decode_demand_tok_s: d_dem,
            });
        }
        assert!(
            planner.evaluate(8, 4, &slices, 500_000).is_none(),
            "transient spike with high variance must NOT trigger a P/D switch"
        );
    }
}
