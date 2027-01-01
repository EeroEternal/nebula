use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

use common::{is_valid_render_fingerprint, EndpointInfo, EndpointStats, LoadObservation};

static P2C_COUNTER: AtomicU64 = AtomicU64::new(1);

/// A candidate endpoint paired with its freshest optional stats, resolved
/// load observation quality, and router-local in-flight count.
#[derive(Clone)]
pub struct Candidate<'a> {
    pub endpoint: &'a EndpointInfo,
    pub stats: Option<&'a EndpointStats>,
    pub observation: LoadObservation,
    pub local_inflight: u64,
}

impl<'a> Candidate<'a> {
    pub fn new(endpoint: &'a EndpointInfo, stats: Option<&'a EndpointStats>) -> Self {
        let observation = stats
            .map(|s| s.effective_observation(0, u64::MAX))
            .unwrap_or(LoadObservation::Unknown);
        Self {
            endpoint,
            stats,
            observation,
            local_inflight: 0,
        }
    }

    pub fn with_observation(
        endpoint: &'a EndpointInfo,
        stats: Option<&'a EndpointStats>,
        observation: LoadObservation,
        local_inflight: u64,
    ) -> Self {
        Self {
            endpoint,
            stats,
            observation,
            local_inflight,
        }
    }

    /// True when the endpoint is in `Degraded` lifecycle state or reports active
    /// workload degradation signals (Triton recompilations / quarantined KV pages).
    #[inline]
    pub fn is_degraded(&self) -> bool {
        self.endpoint.is_degraded()
            || self
                .stats
                .and_then(|s| s.workload.as_ref())
                .is_some_and(|w| w.has_degradation_signal())
    }

    /// Observed remote pending request count when `observation` is trustworthy
    /// (`Fresh` or `Partial`). Returns `None` for `Stale` / `Unknown`.
    #[inline]
    pub fn observed_pending(&self) -> Option<u64> {
        if !self.observation.is_trustworthy() {
            return None;
        }
        self.stats.and_then(|s| s.observed_pending())
    }

    /// Canonical render fingerprint (`rf1:...`) advertised by this replica, if valid.
    #[inline]
    pub fn render_fingerprint(&self) -> Option<&str> {
        self.endpoint
            .render_fingerprint
            .as_deref()
            .filter(|fp| is_valid_render_fingerprint(fp))
            .or_else(|| {
                self.stats
                    .and_then(|s| s.workload.as_ref())
                    .and_then(|w| w.render_fingerprint.as_deref())
                    .filter(|fp| is_valid_render_fingerprint(fp))
            })
    }
}

/// Deterministic SplitMix64 Rendezvous (HRW) score for `(seed, replica_id)`.
#[inline]
pub fn rendezvous_score(seed: u64, replica_id: u32) -> u64 {
    let mut z = seed ^ ((replica_id as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15));
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// FNV-1a 64-bit hash over byte slices for deterministic Rendezvous routing.
pub fn seed_from_bytes(parts: &[&[u8]]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for part in parts {
        for &b in *part {
            h ^= b as u64;
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        h ^= 0xff;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// Routing strategy for selecting among healthy candidate replicas.
pub trait RoutingStrategy: Send + Sync {
    fn name(&self) -> &'static str;
    fn select<'a>(
        &self,
        candidates: &[Candidate<'a>],
        prefix_seed: Option<u64>,
    ) -> Option<&'a EndpointInfo>;
}

#[derive(Default)]
pub struct RoundRobin {
    cursor: AtomicUsize,
}

impl RoutingStrategy for RoundRobin {
    fn name(&self) -> &'static str {
        "round_robin"
    }

    fn select<'a>(
        &self,
        candidates: &[Candidate<'a>],
        _prefix_seed: Option<u64>,
    ) -> Option<&'a EndpointInfo> {
        if candidates.is_empty() {
            return None;
        }
        let idx = self.cursor.fetch_add(1, Ordering::Relaxed) % candidates.len();
        Some(candidates[idx].endpoint)
    }
}

/// Unified ranking key across `LeastPending`, `P2c`, and `PrefixAffinity` spillover:
/// 1. Non-degraded (`0`) ahead of `Degraded` (`1`)
/// 2. `LoadObservation` rank: `Fresh (0) < Partial (1) < Stale (2) < Unknown (3)`
/// 3. Effective pending load (`observed_pending + local_inflight`), never treating
///    `Stale`/`Unknown` as zero remote load
/// 4. HoL waiting count (`waiting_requests`)
/// 5. KV cache usage in basis points
#[inline]
pub(crate) fn load_score(c: &Candidate<'_>) -> (u8, u8, u64, u64, u64) {
    let degraded = u8::from(c.is_degraded());
    let obs_rank = c.observation.preference_rank();
    match (c.observed_pending(), c.stats) {
        (Some(pending), Some(s)) => {
            let eff_pending = pending.saturating_add(c.local_inflight);
            let waiting = s.waiting_requests.unwrap_or(0);
            let kv_bp = (s.kv_cache_usage.unwrap_or(0.0).clamp(0.0, 1.0) * 10_000.0) as u64;
            (degraded, obs_rank, eff_pending, waiting, kv_bp)
        }
        _ => {
            let kv_bp = c
                .stats
                .and_then(|s| s.kv_cache_usage)
                .map(|u| (u.clamp(0.0, 1.0) * 10_000.0) as u64)
                .unwrap_or(0);
            (degraded, obs_rank, c.local_inflight, u64::MAX, kv_bp)
        }
    }
}

/// Picks the candidate with lowest `(degraded, load_observation, pending, waiting, kv_cache_usage)`.
#[derive(Default)]
pub struct LeastPending;

impl RoutingStrategy for LeastPending {
    fn name(&self) -> &'static str {
        "least_pending"
    }

    fn select<'a>(
        &self,
        candidates: &[Candidate<'a>],
        _prefix_seed: Option<u64>,
    ) -> Option<&'a EndpointInfo> {
        candidates
            .iter()
            .min_by_key(|c| (load_score(c), c.endpoint.replica_id))
            .map(|c| c.endpoint)
    }
}

/// Power-of-Two Choices: sample 2 candidates and pick the less loaded one using
/// the same `LoadObservation`-aware ranking as `LeastPending`.
#[derive(Default)]
pub struct P2c;

impl RoutingStrategy for P2c {
    fn name(&self) -> &'static str {
        "p2c"
    }

    fn select<'a>(
        &self,
        candidates: &[Candidate<'a>],
        _prefix_seed: Option<u64>,
    ) -> Option<&'a EndpointInfo> {
        match candidates.len() {
            0 => None,
            1 => Some(candidates[0].endpoint),
            n => {
                let tick = P2C_COUNTER.fetch_add(1, Ordering::Relaxed);
                let i = (rendezvous_score(tick, 1) as usize) % n;
                let mut j = (rendezvous_score(tick, 2) as usize) % (n - 1);
                if j >= i {
                    j += 1;
                }
                if load_score(&candidates[i]) <= load_score(&candidates[j]) {
                    Some(candidates[i].endpoint)
                } else {
                    Some(candidates[j].endpoint)
                }
            }
        }
    }
}

/// Lightweight Rendezvous prefix affinity with observation-aware load-bounded spillover.
///
/// Maps each prompt prefix seed to a primary owner replica (highest Rendezvous score)
/// so XEngine's local APC stays hot, while spilling over to the best-ranked replica
/// whenever the owner is degraded, lacks trustworthy load observations (`Stale`/`Unknown`)
/// while healthy `Fresh`/`Partial` replicas exist, or exceeds the cluster minimum by
/// more than `owner_load_slack`.
pub struct PrefixAffinity {
    owner_load_slack: u64,
}

impl PrefixAffinity {
    pub fn with_slack(owner_load_slack: u64) -> Self {
        Self { owner_load_slack }
    }
}

impl Default for PrefixAffinity {
    fn default() -> Self {
        let slack = std::env::var("NEBULA_PREFIX_OWNER_SLACK")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(4);
        Self {
            owner_load_slack: slack,
        }
    }
}

impl RoutingStrategy for PrefixAffinity {
    fn name(&self) -> &'static str {
        "prefix_affinity"
    }

    fn select<'a>(
        &self,
        candidates: &[Candidate<'a>],
        prefix_seed: Option<u64>,
    ) -> Option<&'a EndpointInfo> {
        if candidates.is_empty() {
            return None;
        }
        let Some(seed) = prefix_seed else {
            return LeastPending.select(candidates, None);
        };
        let owner = candidates
            .iter()
            .max_by_key(|c| rendezvous_score(seed, c.endpoint.replica_id))?;

        let has_non_degraded = candidates.iter().any(|c| !c.is_degraded());
        if owner.is_degraded() && has_non_degraded {
            return LeastPending.select(candidates, None);
        }

        // Spill over when owner has Stale/Unknown observation and any healthy
        // replica has a better observation (Fresh or Partial).
        if !owner.observation.is_trustworthy() {
            let better_healthy_exists = candidates.iter().any(|c| {
                !c.is_degraded()
                    && c.observation.preference_rank() < owner.observation.preference_rank()
            });
            if better_healthy_exists {
                return LeastPending.select(candidates, None);
            }
            // All healthy candidates are equally Stale/Unknown: bound by local_inflight.
            let min_inflight = candidates
                .iter()
                .filter(|c| !has_non_degraded || !c.is_degraded())
                .map(|c| c.local_inflight)
                .min()
                .unwrap_or(0);
            if owner.local_inflight <= min_inflight.saturating_add(self.owner_load_slack) {
                return Some(owner.endpoint);
            }
            return LeastPending.select(candidates, None);
        }

        // Owner is Fresh or Partial: prefer Fresh over Partial if a healthy Fresh replica
        // exists and owner is only Partial? Keep consistent Fresh > Partial ranking when
        // healthy Fresh replicas exist and owner observation is weaker.
        let owner_pending = match owner.observed_pending() {
            Some(p) => p.saturating_add(owner.local_inflight),
            None => return LeastPending.select(candidates, None),
        };
        let min_pending = candidates
            .iter()
            .filter(|c| !has_non_degraded || !c.is_degraded())
            .filter_map(|c| {
                c.observed_pending()
                    .map(|p| p.saturating_add(c.local_inflight))
            })
            .min()
            .unwrap_or(owner_pending);

        if owner_pending <= min_pending.saturating_add(self.owner_load_slack) {
            Some(owner.endpoint)
        } else {
            LeastPending.select(candidates, None)
        }
    }
}

/// Policy governing `render_fingerprint (rf1)` enforcement during routing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RenderFingerprintPolicy {
    /// Require an exact `render_fingerprint` match when an expected `rf1` is configured.
    /// If zero candidates match (all carry a different `rf1` or lack `rf1`), `select()`
    /// returns `None` rather than silently routing to an incompatible replica.
    #[default]
    Strict,
    /// Prefer matching replicas and fall back to non-matching replicas only when zero
    /// matching replicas exist (with explicit metric and warning log).
    Prefer,
}

impl RenderFingerprintPolicy {
    pub fn from_env() -> Self {
        match std::env::var("NEBULA_RENDER_FINGERPRINT_POLICY")
            .ok()
            .map(|v| v.trim().to_ascii_lowercase())
            .as_deref()
        {
            Some("prefer") => Self::Prefer,
            _ => Self::Strict,
        }
    }
}

/// Tuning weights for `WorkloadAware` relative predicted TTFT cost routing.
#[derive(Debug, Clone)]
pub struct WorkloadCostConfig {
    /// Relative cost per queued prefill token.
    pub prefill_token_weight: f64,
    /// Relative cost per scheduled/queued decode KV token.
    pub decode_kv_token_weight: f64,
    /// Fallback cost per request when token-level gauges are absent.
    pub pending_request_weight: f64,
    /// Cost per router-local in-flight request (anti-herd protection between scrapes).
    pub local_inflight_weight: f64,
    /// Cost multiplier for KV cache occupancy pressure.
    pub kv_usage_weight: f64,
    /// Rendezvous prefix owner slack (in units of `pending_request_weight`).
    pub owner_load_slack: u64,
    /// Optional expected `render_fingerprint (rf1)` enforced on candidate replicas.
    pub expected_render_fingerprint: Option<String>,
    /// Enforcement mode when an expected `render_fingerprint` is active (default: `Strict`).
    pub render_fingerprint_policy: RenderFingerprintPolicy,
}

impl Default for WorkloadCostConfig {
    fn default() -> Self {
        let slack = std::env::var("NEBULA_PREFIX_OWNER_SLACK")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(4);
        let expected_render_fingerprint = std::env::var("NEBULA_EXPECTED_RENDER_FINGERPRINT")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());
        Self {
            prefill_token_weight: 1.0,
            decode_kv_token_weight: 0.05,
            pending_request_weight: 512.0,
            local_inflight_weight: 384.0,
            kv_usage_weight: 2048.0,
            owner_load_slack: slack,
            expected_render_fingerprint,
            render_fingerprint_policy: RenderFingerprintPolicy::from_env(),
        }
    }
}

/// Per-candidate TTFT cost estimate produced by `WorkloadAware`.
#[derive(Debug, Clone, PartialEq)]
pub struct CandidateCostEstimate {
    pub replica_id: u32,
    pub observation: LoadObservation,
    pub degraded: bool,
    pub predicted_ttft_cost: f64,
    pub render_fingerprint: Option<String>,
    pub fingerprint_compatible: bool,
}

/// Shadow-mode comparison between the primary routing decision and `WorkloadAware`.
#[derive(Debug, Clone, PartialEq)]
pub struct WorkloadShadowDecision {
    pub primary_replica_id: u32,
    pub shadow_replica_id: u32,
    pub diverged: bool,
    pub primary_cost: f64,
    pub shadow_cost: f64,
    pub expected_fingerprint: Option<String>,
    pub fingerprint_mismatch_detected: bool,
    pub candidates: Vec<CandidateCostEstimate>,
}

/// Workload-aware TTFT cost routing strategy (`workload_aware` / `ttft_cost`).
///
/// Estimates relative predicted TTFT cost from XEngine's token-level queue signals
/// (`queued_prefill_tokens`, `scheduled_decode_kv_tokens`, `queued_decode_kv_tokens`),
/// `kv_cache_usage`, router-local in-flight count, and Rendezvous prefix affinity slack,
/// while enforcing `render_fingerprint (rf1)` compatibility when present.
#[derive(Debug, Clone, Default)]
pub struct WorkloadAware {
    pub config: WorkloadCostConfig,
    render_fingerprint_mismatch_total: Arc<AtomicU64>,
}

impl WorkloadAware {
    pub fn with_config(config: WorkloadCostConfig) -> Self {
        Self {
            config,
            render_fingerprint_mismatch_total: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn render_fingerprint_mismatch_total(&self) -> u64 {
        self.render_fingerprint_mismatch_total
            .load(Ordering::Relaxed)
    }

    /// Estimate relative predicted TTFT cost for a single candidate (lower is faster).
    pub fn predicted_ttft_cost(&self, c: &Candidate<'_>) -> f64 {
        let cfg = &self.config;
        let inflight_cost = c.local_inflight as f64 * cfg.local_inflight_weight;
        let Some(stats) = c.stats else {
            return inflight_cost;
        };
        let wl = stats.workload.as_ref();

        if wl.and_then(|w| w.engine_idle) == Some(true)
            && c.local_inflight == 0
            && c.observed_pending() == Some(0)
        {
            return 0.0;
        }

        let prefill_cost = if let Some(toks) = wl.and_then(|w| w.queued_prefill_tokens) {
            toks as f64 * cfg.prefill_token_weight
        } else if let Some(waiting) = stats.waiting_requests {
            waiting as f64 * cfg.pending_request_weight
        } else if let Some(pending) = c.observed_pending() {
            pending as f64 * cfg.pending_request_weight * 0.5
        } else {
            0.0
        };

        let decode_cost = if wl.is_some_and(|w| {
            w.scheduled_decode_kv_tokens.is_some() || w.queued_decode_kv_tokens.is_some()
        }) {
            let sched = wl.and_then(|w| w.scheduled_decode_kv_tokens).unwrap_or(0) as f64;
            let queued = wl.and_then(|w| w.queued_decode_kv_tokens).unwrap_or(0) as f64;
            sched * cfg.decode_kv_token_weight + queued * cfg.decode_kv_token_weight * 1.5
        } else {
            stats.running_requests.unwrap_or(0) as f64 * (cfg.pending_request_weight * 0.25)
        };

        let kv = stats.kv_cache_usage.unwrap_or(0.0).clamp(0.0, 1.0);
        let kv_tail = if kv > 0.75 {
            let excess = (kv - 0.75) * 4.0;
            excess * excess * cfg.kv_usage_weight
        } else {
            0.0
        };
        let kv_cost = kv * cfg.kv_usage_weight + kv_tail;

        // Multi-pool capacity bottleneck penalty: a replica with zero free sequence slots or
        // zero allocatable cold tokens cannot immediately admit a new sequence even if its
        // aggregate KV usage percentage looks low.
        let capacity_penalty = match wl {
            Some(w) if w.is_slot_exhausted() => cfg.kv_usage_weight * 8.0,
            Some(w) if w.kv_allocatable_tokens == Some(0) => cfg.kv_usage_weight * 4.0,
            _ => 0.0,
        };

        prefill_cost + decode_cost + kv_cost + inflight_cost + capacity_penalty
    }

    /// Resolve canonical `render_fingerprint` and whether a mismatch exists across candidates.
    ///
    /// Returns `(expected_fp, explicit_requirement, mismatch_detected)`.
    fn resolve_fingerprint<'a>(
        &self,
        candidates: &[Candidate<'a>],
        expected_fingerprint: Option<&str>,
    ) -> (Option<String>, bool, bool) {
        let explicit = expected_fingerprint.filter(|s| !s.is_empty()).or_else(|| {
            self.config
                .expected_render_fingerprint
                .as_deref()
                .filter(|s| !s.is_empty())
        });
        if let Some(expected) = explicit {
            let has_exact_match = candidates
                .iter()
                .any(|c| c.render_fingerprint() == Some(expected));
            let any_different = candidates
                .iter()
                .any(|c| c.render_fingerprint().is_some_and(|fp| fp != expected));
            let mismatch = any_different || !has_exact_match;
            return (Some(expected.to_string()), true, mismatch);
        }

        // No explicit request fingerprint: inspect fingerprints advertised by candidates.
        // Prefer non-degraded candidates when choosing the canonical cohort.
        let has_non_degraded_fp = candidates
            .iter()
            .any(|c| !c.is_degraded() && c.render_fingerprint().is_some());
        let mut counts: HashMap<&str, (usize, u64, u32)> = HashMap::new();
        for c in candidates {
            if has_non_degraded_fp && c.is_degraded() {
                continue;
            }
            if let Some(fp) = c.render_fingerprint() {
                let entry = counts.entry(fp).or_insert((0, 0, c.endpoint.replica_id));
                entry.0 += 1;
                entry.1 = entry.1.max(c.endpoint.plan_version);
                entry.2 = entry.2.min(c.endpoint.replica_id);
            }
        }
        if counts.is_empty() {
            return (None, false, false);
        }
        let mismatch = counts.len() > 1
            || candidates
                .iter()
                .filter_map(|c| c.render_fingerprint())
                .any(|fp| !counts.contains_key(fp));
        // Majority count, then highest plan_version, then lowest replica_id.
        let canonical = counts
            .into_iter()
            .max_by(|(_, (cnt_a, pv_a, rid_a)), (_, (cnt_b, pv_b, rid_b))| {
                cnt_a
                    .cmp(cnt_b)
                    .then_with(|| pv_a.cmp(pv_b))
                    .then_with(|| rid_b.cmp(rid_a))
            })
            .map(|(fp, _)| fp.to_string());
        (canonical, false, mismatch)
    }

    /// Filter eligible candidate indices according to `RenderFingerprintPolicy`.
    ///
    /// - In `Strict` mode with an explicit expected `rf1`: ONLY exact matches are eligible;
    ///   returns an empty `Vec` if zero candidates match so `select()` returns `None`.
    /// - In `Strict` mode with an inferred cohort `rf1`: excludes explicit mismatches (tier 2).
    /// - In `Prefer` mode: keeps all candidates ranked by fingerprint compatibility tier,
    ///   logging an explicit warning if falling back when zero exact matches exist.
    fn filter_by_render_fingerprint(
        &self,
        estimates: &[CandidateCostEstimate],
        expected_fp: Option<&str>,
        explicit_requirement: bool,
    ) -> Vec<usize> {
        let Some(exp) = expected_fp else {
            return (0..estimates.len()).collect();
        };

        let exact_matches: Vec<usize> = estimates
            .iter()
            .enumerate()
            .filter(|(_, e)| e.render_fingerprint.as_deref() == Some(exp))
            .map(|(i, _)| i)
            .collect();

        match self.config.render_fingerprint_policy {
            RenderFingerprintPolicy::Strict => {
                if explicit_requirement {
                    exact_matches
                } else {
                    estimates
                        .iter()
                        .enumerate()
                        .filter(|(_, e)| {
                            e.render_fingerprint
                                .as_deref()
                                .is_none_or(|actual| actual == exp)
                        })
                        .map(|(i, _)| i)
                        .collect()
                }
            }
            RenderFingerprintPolicy::Prefer => {
                if exact_matches.is_empty() {
                    tracing::warn!(
                        expected_fingerprint = %exp,
                        candidate_count = estimates.len(),
                        "render_fingerprint_policy=prefer falling back to non-matching replicas"
                    );
                }
                (0..estimates.len()).collect()
            }
        }
    }

    /// Evaluate all candidates and return `(selected_idx, estimates, expected_fp, mismatch_detected)`.
    pub fn evaluate<'a>(
        &self,
        candidates: &[Candidate<'a>],
        prefix_seed: Option<u64>,
        expected_fingerprint: Option<&str>,
    ) -> Option<(usize, Vec<CandidateCostEstimate>, Option<String>, bool)> {
        if candidates.is_empty() {
            return None;
        }
        let (expected_fp, explicit_requirement, mismatch) =
            self.resolve_fingerprint(candidates, expected_fingerprint);

        if mismatch {
            self.render_fingerprint_mismatch_total
                .fetch_add(1, Ordering::Relaxed);
        }

        let estimates: Vec<CandidateCostEstimate> = candidates
            .iter()
            .map(|c| {
                let fp = c.render_fingerprint().map(str::to_string);
                let compatible = match (&expected_fp, fp.as_deref()) {
                    (Some(exp), Some(actual)) => actual == exp,
                    (Some(_), None) => !explicit_requirement,
                    (None, _) => true,
                };
                CandidateCostEstimate {
                    replica_id: c.endpoint.replica_id,
                    observation: c.observation,
                    degraded: c.is_degraded(),
                    predicted_ttft_cost: self.predicted_ttft_cost(c),
                    render_fingerprint: fp,
                    fingerprint_compatible: compatible,
                }
            })
            .collect();

        let eligible_indices = self.filter_by_render_fingerprint(
            &estimates,
            expected_fp.as_deref(),
            explicit_requirement,
        );
        if eligible_indices.is_empty() {
            return None;
        }

        // Fingerprint compatibility tier:
        // 0 = exact match with expected_fp (or no expected_fp)
        // 1 = unadvertised (None)
        // 2 = explicit mismatch (only reachable in Prefer fallback mode)
        let fp_tier = |idx: usize| -> u8 {
            match (&expected_fp, estimates[idx].render_fingerprint.as_deref()) {
                (Some(exp), Some(actual)) if actual == exp => 0,
                (Some(_), None) => 1,
                (None, _) => 0,
                (Some(_), Some(_)) => 2,
            }
        };

        let rank_key = |idx: usize| -> (u8, u8, u8, u64, u32) {
            let e = &estimates[idx];
            // Quantize cost to 1/1000 units for total ordering without NaN panics.
            let cost_milli = (e.predicted_ttft_cost.max(0.0) * 1000.0) as u64;
            (
                fp_tier(idx),
                u8::from(e.degraded),
                e.observation.preference_rank(),
                cost_milli,
                e.replica_id,
            )
        };

        let best_idx = eligible_indices
            .iter()
            .copied()
            .min_by_key(|&i| rank_key(i))?;

        let selected_idx = if let Some(seed) = prefix_seed {
            let owner_idx = eligible_indices
                .iter()
                .copied()
                .max_by_key(|&i| rendezvous_score(seed, candidates[i].endpoint.replica_id))?;
            let best_key = rank_key(best_idx);
            let owner_key = rank_key(owner_idx);
            let same_fp_tier = owner_key.0 == best_key.0;
            let same_health_tier = owner_key.1 == best_key.1;
            let owner_obs_ok = candidates[owner_idx].observation.is_trustworthy()
                || !candidates[best_idx].observation.is_trustworthy();
            let slack_cost =
                self.config.owner_load_slack as f64 * self.config.pending_request_weight;

            if same_fp_tier
                && same_health_tier
                && owner_obs_ok
                && estimates[owner_idx].predicted_ttft_cost
                    <= estimates[best_idx].predicted_ttft_cost + slack_cost
            {
                owner_idx
            } else {
                best_idx
            }
        } else {
            best_idx
        };

        Some((selected_idx, estimates, expected_fp, mismatch))
    }

    /// Select a replica with an explicit expected `render_fingerprint` (if known).
    pub fn select_with_fingerprint<'a>(
        &self,
        candidates: &[Candidate<'a>],
        prefix_seed: Option<u64>,
        expected_fingerprint: Option<&str>,
    ) -> Option<(&'a EndpointInfo, bool)> {
        let (idx, _, _, mismatch) = self.evaluate(candidates, prefix_seed, expected_fingerprint)?;
        Some((candidates[idx].endpoint, mismatch))
    }

    /// Compute a shadow decision comparing `primary_replica_id` against what
    /// `WorkloadAware` would pick on the same candidate snapshot.
    pub fn shadow_decision(
        &self,
        candidates: &[Candidate<'_>],
        primary_replica_id: u32,
        prefix_seed: Option<u64>,
        expected_fingerprint: Option<&str>,
    ) -> Option<WorkloadShadowDecision> {
        let (shadow_idx, estimates, expected_fp, mismatch) =
            self.evaluate(candidates, prefix_seed, expected_fingerprint)?;
        let shadow_est = &estimates[shadow_idx];
        let primary_cost = estimates
            .iter()
            .find(|e| e.replica_id == primary_replica_id)
            .map(|e| e.predicted_ttft_cost)
            .unwrap_or(f64::INFINITY);
        Some(WorkloadShadowDecision {
            primary_replica_id,
            shadow_replica_id: shadow_est.replica_id,
            diverged: shadow_est.replica_id != primary_replica_id,
            primary_cost,
            shadow_cost: shadow_est.predicted_ttft_cost,
            expected_fingerprint: expected_fp,
            fingerprint_mismatch_detected: mismatch,
            candidates: estimates,
        })
    }
}

impl RoutingStrategy for WorkloadAware {
    fn name(&self) -> &'static str {
        "workload_aware"
    }

    fn select<'a>(
        &self,
        candidates: &[Candidate<'a>],
        prefix_seed: Option<u64>,
    ) -> Option<&'a EndpointInfo> {
        self.evaluate(candidates, prefix_seed, None)
            .map(|(idx, _, _, _)| candidates[idx].endpoint)
    }
}

pub fn parse_strategy(name: &str) -> Result<Box<dyn RoutingStrategy>, String> {
    match name.trim().to_ascii_lowercase().as_str() {
        "round_robin" | "rr" => Ok(Box::new(RoundRobin::default())),
        "least_pending" | "least_load" | "kv_cache_aware" | "session_affinity" => {
            Ok(Box::new(LeastPending))
        }
        "p2c" => Ok(Box::new(P2c)),
        "prefix_affinity" | "prefix" => Ok(Box::new(PrefixAffinity::default())),
        "workload_aware" | "ttft_cost" => Ok(Box::new(WorkloadAware::default())),
        other => Err(format!(
            "unknown routing strategy '{other}'; supported: round_robin, least_pending, p2c, prefix_affinity, workload_aware, ttft_cost"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use common::{
        EndpointKind, EndpointLifecycleState, EndpointStatus, ReplicaRole, WorkloadSnapshot,
    };

    fn make_ep(replica_id: u32) -> EndpointInfo {
        EndpointInfo {
            model_uid: "qwen".into(),
            replica_id,
            plan_version: 1,
            node_id: "node-1".into(),
            endpoint_kind: EndpointKind::NativeHttp,
            api_flavor: "openai".into(),
            status: EndpointStatus::Ready,
            last_heartbeat_ms: 1000,
            status_detail: None,
            grpc_target: None,
            base_url: Some(format!("http://127.0.0.1:{}", 8000 + replica_id)),
            engine_type: Some("xengine".into()),
            role: ReplicaRole::Mixed,
            lifecycle_state: Some(EndpointLifecycleState::Ready),
            render_fingerprint: None,
        }
    }

    fn fresh_stats(replica_id: u32, waiting: u64, running: u64, kv: f64) -> EndpointStats {
        EndpointStats {
            model_uid: "qwen".into(),
            replica_id,
            last_updated_ms: 1000,
            pending_requests: Some(waiting + running),
            load_observation: LoadObservation::Fresh,
            waiting_requests: Some(waiting),
            running_requests: Some(running),
            prefix_cache_hit_rate: None,
            prompt_cache_hit_rate: None,
            kv_cache_usage: Some(kv),
            prefix_cache_queries_total: None,
            num_preemptions_total: None,
            workload: None,
        }
    }

    #[test]
    fn least_pending_and_p2c_rank_fresh_ahead_of_partial_stale_unknown() {
        let ep0 = make_ep(0);
        let ep1 = make_ep(1);
        let ep2 = make_ep(2);
        let ep3 = make_ep(3);

        let st0 = fresh_stats(0, 5, 5, 0.5);
        let mut st1 = fresh_stats(1, 0, 0, 0.1);
        st1.load_observation = LoadObservation::Partial;
        st1.running_requests = None;
        let st2 = fresh_stats(2, 0, 0, 0.0);

        let cands = vec![
            Candidate::with_observation(&ep3, None, LoadObservation::Unknown, 0),
            Candidate::with_observation(&ep2, Some(&st2), LoadObservation::Stale, 0),
            Candidate::with_observation(&ep1, Some(&st1), LoadObservation::Partial, 0),
            Candidate::with_observation(&ep0, Some(&st0), LoadObservation::Fresh, 0),
        ];
        // Fresh (ep0) beats Partial/Stale/Unknown even when ep0 has pending=10.
        assert_eq!(LeastPending.select(&cands, None).unwrap().replica_id, 0);

        // Two-candidate P2C between Fresh and Unknown must always pick Fresh.
        let pair = vec![
            Candidate::with_observation(&ep3, None, LoadObservation::Unknown, 0),
            Candidate::with_observation(&ep0, Some(&st0), LoadObservation::Fresh, 0),
        ];
        for _ in 0..8 {
            assert_eq!(P2c.select(&pair, None).unwrap().replica_id, 0);
        }
    }

    #[test]
    fn prefix_affinity_spills_over_when_owner_is_unknown_or_stale() {
        let ep0 = make_ep(0);
        let ep1 = make_ep(1);
        let st0 = fresh_stats(0, 2, 1, 0.2);
        let st1 = fresh_stats(1, 0, 0, 0.0);

        // Find a seed whose Rendezvous owner is replica 1.
        let seed = (0u64..1000)
            .find(|&s| rendezvous_score(s, 1) > rendezvous_score(s, 0))
            .unwrap();

        // Owner (replica 1) has Unknown stats => must spill over to Fresh replica 0!
        let cands_unknown = vec![
            Candidate::with_observation(&ep0, Some(&st0), LoadObservation::Fresh, 0),
            Candidate::with_observation(&ep1, None, LoadObservation::Unknown, 0),
        ];
        assert_eq!(
            PrefixAffinity::with_slack(4)
                .select(&cands_unknown, Some(seed))
                .unwrap()
                .replica_id,
            0
        );

        // Owner (replica 1) has Stale stats (even claiming 0 pending) => must spill over to Fresh replica 0!
        let cands_stale = vec![
            Candidate::with_observation(&ep0, Some(&st0), LoadObservation::Fresh, 0),
            Candidate::with_observation(&ep1, Some(&st1), LoadObservation::Stale, 0),
        ];
        assert_eq!(
            PrefixAffinity::with_slack(4)
                .select(&cands_stale, Some(seed))
                .unwrap()
                .replica_id,
            0
        );
    }

    #[test]
    fn workload_aware_picks_lower_ttft_cost_and_supports_shadow_decision() {
        assert_eq!(
            parse_strategy("workload_aware").unwrap().name(),
            "workload_aware"
        );
        assert_eq!(
            parse_strategy("ttft_cost").unwrap().name(),
            "workload_aware"
        );

        let ep0 = make_ep(0);
        let ep1 = make_ep(1);

        // Both have 1 pending request, but replica 0 has 16k queued prefill tokens while replica 1 has 128.
        let mut st0 = fresh_stats(0, 1, 0, 0.2);
        st0.workload = Some(WorkloadSnapshot {
            queued_prefill_tokens: Some(16_384),
            scheduled_decode_kv_tokens: Some(8_192),
            ..Default::default()
        });
        let mut st1 = fresh_stats(1, 1, 0, 0.2);
        st1.workload = Some(WorkloadSnapshot {
            queued_prefill_tokens: Some(128),
            scheduled_decode_kv_tokens: Some(512),
            ..Default::default()
        });

        let cands = vec![
            Candidate::with_observation(&ep0, Some(&st0), LoadObservation::Fresh, 0),
            Candidate::with_observation(&ep1, Some(&st1), LoadObservation::Fresh, 0),
        ];

        let strat = WorkloadAware::default();
        assert_eq!(strat.select(&cands, None).unwrap().replica_id, 1);

        let shadow = strat.shadow_decision(&cands, 0, None, None).unwrap();
        assert_eq!(shadow.primary_replica_id, 0);
        assert_eq!(shadow.shadow_replica_id, 1);
        assert!(shadow.diverged);
        assert!(shadow.shadow_cost < shadow.primary_cost);
        assert!(!shadow.fingerprint_mismatch_detected);
    }

    #[test]
    fn workload_aware_enforces_render_fingerprint_compatibility() {
        let mut ep0 = make_ep(0);
        ep0.render_fingerprint = Some("rf1:aaaa".into());
        let mut ep1 = make_ep(1);
        ep1.render_fingerprint = Some("rf1:bbbb".into());

        // Replica 1 is completely idle, replica 0 has some load, but expected fingerprint is rf1:aaaa.
        let st0 = fresh_stats(0, 3, 2, 0.4);
        let st1 = fresh_stats(1, 0, 0, 0.05);
        let cands = vec![
            Candidate::with_observation(&ep0, Some(&st0), LoadObservation::Fresh, 0),
            Candidate::with_observation(&ep1, Some(&st1), LoadObservation::Fresh, 0),
        ];

        let strat = WorkloadAware::default();
        let (chosen, mismatch) = strat
            .select_with_fingerprint(&cands, None, Some("rf1:aaaa"))
            .unwrap();
        assert_eq!(chosen.replica_id, 0);
        assert!(mismatch);

        let shadow = strat
            .shadow_decision(&cands, 1, None, Some("rf1:aaaa"))
            .unwrap();
        assert!(shadow.diverged);
        assert!(shadow.fingerprint_mismatch_detected);
        assert_eq!(shadow.shadow_replica_id, 0);
        assert!(!shadow.candidates[1].fingerprint_compatible);

        // Implicit heterogeneous detection without explicit expected_fingerprint:
        // 2 replicas on rf1:aaaa vs 1 idle replica on rf1:bbbb => selects majority cohort rf1:aaaa.
        let mut ep2 = make_ep(2);
        ep2.render_fingerprint = Some("rf1:aaaa".into());
        let st2 = fresh_stats(2, 1, 1, 0.2);
        let cands3 = vec![
            Candidate::with_observation(&ep0, Some(&st0), LoadObservation::Fresh, 0),
            Candidate::with_observation(&ep1, Some(&st1), LoadObservation::Fresh, 0),
            Candidate::with_observation(&ep2, Some(&st2), LoadObservation::Fresh, 0),
        ];
        let (chosen_idx, _, exp_fp, mismatch_auto) = strat.evaluate(&cands3, None, None).unwrap();
        assert!(mismatch_auto);
        assert_eq!(exp_fp.as_deref(), Some("rf1:aaaa"));
        assert_eq!(cands3[chosen_idx].endpoint.replica_id, 2);
    }

    #[test]
    fn workload_aware_honors_prefix_owner_within_slack_and_spills_over_when_congested() {
        let ep0 = make_ep(0);
        let ep1 = make_ep(1);
        let seed = (0u64..1000)
            .find(|&s| rendezvous_score(s, 0) > rendezvous_score(s, 1))
            .unwrap();

        let strat = WorkloadAware::default();

        // Owner 0 slightly busier than replica 1 (within owner_load_slack) => stays on owner 0.
        let mut st0 = fresh_stats(0, 1, 1, 0.2);
        st0.workload = Some(WorkloadSnapshot {
            queued_prefill_tokens: Some(512),
            scheduled_decode_kv_tokens: Some(1024),
            ..Default::default()
        });
        let mut st1 = fresh_stats(1, 0, 1, 0.2);
        st1.workload = Some(WorkloadSnapshot {
            queued_prefill_tokens: Some(0),
            scheduled_decode_kv_tokens: Some(1024),
            ..Default::default()
        });
        let cands = vec![
            Candidate::with_observation(&ep0, Some(&st0), LoadObservation::Fresh, 0),
            Candidate::with_observation(&ep1, Some(&st1), LoadObservation::Fresh, 0),
        ];
        assert_eq!(strat.select(&cands, Some(seed)).unwrap().replica_id, 0);

        // Owner 0 heavily congested with 16k queued prefill tokens => spills over to replica 1.
        st0.workload.as_mut().unwrap().queued_prefill_tokens = Some(16_384);
        let cands_congested = vec![
            Candidate::with_observation(&ep0, Some(&st0), LoadObservation::Fresh, 0),
            Candidate::with_observation(&ep1, Some(&st1), LoadObservation::Fresh, 0),
        ];
        assert_eq!(
            strat
                .select(&cands_congested, Some(seed))
                .unwrap()
                .replica_id,
            1
        );
    }

    #[test]
    fn render_fingerprint_strict_and_prefer_policies_with_real_xengine_rf1() {
        let rf_a = "rf1:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef:xengine-rs/1.7.7;renderer=qwen4;tokenizer=tokenizers/0.21";
        let rf_b = "rf1:fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210:xengine-rs/1.7.7;renderer=qwen3;tokenizer=tokenizers/0.20";

        let mut ep0 = make_ep(0);
        ep0.render_fingerprint = Some(rf_b.into());
        let mut ep1 = make_ep(1);
        ep1.render_fingerprint = Some(rf_b.into());
        let st0 = fresh_stats(0, 0, 0, 0.1);
        let st1 = fresh_stats(1, 0, 0, 0.1);
        let all_mismatched = vec![
            Candidate::with_observation(&ep0, Some(&st0), LoadObservation::Fresh, 0),
            Candidate::with_observation(&ep1, Some(&st1), LoadObservation::Fresh, 0),
        ];

        // Strict mode (default) when ALL candidates carry a different rf1 => MUST return None
        // AND increment render_fingerprint_mismatch_total.
        let strict = WorkloadAware::with_config(WorkloadCostConfig {
            expected_render_fingerprint: Some(rf_a.into()),
            render_fingerprint_policy: RenderFingerprintPolicy::Strict,
            ..Default::default()
        });
        assert!(strict.select(&all_mismatched, None).is_none());
        assert_eq!(strict.render_fingerprint_mismatch_total(), 1);

        // Missing rf1 under Strict mode => MUST return None and increment mismatch counter.
        let ep_missing = make_ep(2);
        let st_missing = fresh_stats(2, 0, 0, 0.1);
        let missing_cands = vec![Candidate::with_observation(
            &ep_missing,
            Some(&st_missing),
            LoadObservation::Fresh,
            0,
        )];
        assert!(strict.select(&missing_cands, None).is_none());
        assert_eq!(strict.render_fingerprint_mismatch_total(), 2);

        // Malformed / control-char rf1 on candidate is rejected by Candidate::render_fingerprint()
        // and cannot match under Strict mode.
        let mut ep_bad = make_ep(3);
        ep_bad.render_fingerprint = Some("rf1:bad\ncontrol".into());
        let bad_cand = Candidate::with_observation(&ep_bad, Some(&st0), LoadObservation::Fresh, 0);
        assert!(bad_cand.render_fingerprint().is_none());
        assert!(strict.select(&[bad_cand], None).is_none());
        assert_eq!(strict.render_fingerprint_mismatch_total(), 3);

        // Exact XEngine rf1 with '/', ';', '=' matches cleanly under Strict mode.
        let mut ep_match = make_ep(4);
        ep_match.render_fingerprint = Some(rf_a.into());
        let st_match = fresh_stats(4, 2, 2, 0.3);
        let mixed = vec![
            Candidate::with_observation(&ep0, Some(&st0), LoadObservation::Fresh, 0),
            Candidate::with_observation(&ep_match, Some(&st_match), LoadObservation::Fresh, 0),
        ];
        assert_eq!(strict.select(&mixed, None).unwrap().replica_id, 4);

        // Prefer mode falls back to non-matching replica when zero match (with mismatch counted).
        let prefer = WorkloadAware::with_config(WorkloadCostConfig {
            expected_render_fingerprint: Some(rf_a.into()),
            render_fingerprint_policy: RenderFingerprintPolicy::Prefer,
            ..Default::default()
        });
        assert_eq!(prefer.select(&all_mismatched, None).unwrap().replica_id, 0);
        assert_eq!(prefer.render_fingerprint_mismatch_total(), 1);

        // Prefer mode still prefers exact match over idle non-matching replica.
        assert_eq!(prefer.select(&mixed, None).unwrap().replica_id, 4);
    }
}
