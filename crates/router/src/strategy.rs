use std::sync::atomic::{AtomicU64, Ordering};

use common::{EndpointInfo, EndpointStats};

/// Global lock-free counter for Power-of-Two Choices candidate sampling.
static P2C_COUNTER: AtomicU64 = AtomicU64::new(1);

/// A candidate endpoint with its optional stats, presented to the routing strategy.
pub struct Candidate<'a> {
    pub endpoint: &'a EndpointInfo,
    pub stats: Option<&'a EndpointStats>,
}

/// Tunable weights and aggregation bounds for [`PrefixAffinity`].
///
/// Defaults match the baseline constants (`waiting=96`, `running=64`, `kv=16`,
/// `preemption=32`, `max_owners=2`, `owner_slack=4`, `cold_fallback_p2c=false`)
/// so behaviour is backward compatible when `NEBULA_PREFIX_*` /
/// `NEBULA_COLD_FALLBACK_P2C` environment variables are unset.
#[derive(Debug, Clone, Copy)]
pub struct PrefixAffinityTuning {
    pub wait_cost_waiting: f64,
    pub wait_cost_running: f64,
    pub kv_usage_penalty: f64,
    pub preemption_penalty: f64,
    /// Target number of primary Rendezvous replicas to consolidate a shared prefix onto.
    /// `0` disables Rendezvous consolidation / cold-prefix packing.
    pub max_owners: usize,
    /// Maximum extra `pending_requests` above cluster `min_pending` tolerated on the
    /// `max_owners` Rendezvous subset before spilling cold traffic to other replicas.
    pub owner_load_slack: u64,
    /// When `true` (`NEBULA_COLD_FALLBACK_P2C=1`), cold/unmatched fallbacks use
    /// Power-of-Two Choices instead of global `LeastPending` to prevent herd
    /// behavior on large replica pools.
    pub cold_fallback_p2c: bool,
}

impl Default for PrefixAffinityTuning {
    fn default() -> Self {
        Self {
            wait_cost_waiting: QUEUE_WAIT_COST_PER_WAITING,
            wait_cost_running: QUEUE_WAIT_COST_PER_PENDING,
            kv_usage_penalty: KV_USAGE_PENALTY_WEIGHT,
            preemption_penalty: PREEMPTION_PENALTY_WEIGHT,
            max_owners: DEFAULT_PREFIX_MAX_OWNERS,
            owner_load_slack: DEFAULT_PREFIX_OWNER_SLACK,
            cold_fallback_p2c: false,
        }
    }
}

impl PrefixAffinityTuning {
    pub fn from_env() -> Self {
        let f = |key: &str, def: f64| -> f64 {
            std::env::var(key)
                .ok()
                .and_then(|v| v.trim().parse::<f64>().ok())
                .filter(|v| v.is_finite() && *v >= 0.0)
                .unwrap_or(def)
        };
        let mut out = Self::default();
        out.wait_cost_waiting = f("NEBULA_PREFIX_WAIT_COST_WAITING", out.wait_cost_waiting);
        out.wait_cost_running = f("NEBULA_PREFIX_WAIT_COST_RUNNING", out.wait_cost_running);
        out.kv_usage_penalty = f("NEBULA_PREFIX_KV_PENALTY", out.kv_usage_penalty);
        out.preemption_penalty = f("NEBULA_PREFIX_PREEMPTION_PENALTY", out.preemption_penalty);
        if let Some(k) = std::env::var("NEBULA_PREFIX_MAX_OWNERS")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
        {
            out.max_owners = k;
        }
        if let Some(slack) = std::env::var("NEBULA_PREFIX_OWNER_SLACK")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
        {
            out.owner_load_slack = slack;
        }
        if let Ok(raw) = std::env::var("NEBULA_COLD_FALLBACK_P2C") {
            let s = raw.trim().to_ascii_lowercase();
            out.cold_fallback_p2c = s == "1" || s == "true" || s == "yes";
        }
        out
    }
}

/// Deterministic SplitMix64 Rendezvous (Highest Random Weight) score for `(seed, replica_id)`.
#[inline]
pub fn rendezvous_score(seed: u64, replica_id: u32) -> u64 {
    let mut z = seed ^ ((replica_id as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15));
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Hash an arbitrary string key (e.g. `prefer_prefix_key` or `(tenant_id, session_id)`)
/// into a deterministic 64-bit Rendezvous seed (FNV-1a 64-bit).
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

/// Select a candidate from the top `max_owners` Rendezvous-ranked replicas for `seed`
/// whose `pending_requests <= min_cluster_pending + load_slack`, preferring lower queue
/// load within that bounded subset and breaking ties by Rendezvous rank.
/// Returns `None` when `candidates` is empty or `max_owners == 0`, or spills to overall
/// `LeastPending` when every top-K owner exceeds the load bound.
pub fn select_bounded_rendezvous(
    candidates: &[Candidate<'_>],
    seed: u64,
    max_owners: usize,
    load_slack: u64,
) -> Option<usize> {
    if candidates.is_empty() || max_owners == 0 {
        return None;
    }
    let k = max_owners.min(candidates.len());
    let mut ranked: Vec<(usize, u64)> = candidates
        .iter()
        .enumerate()
        .map(|(i, c)| (i, rendezvous_score(seed, c.endpoint.replica_id)))
        .collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    let min_pending = candidates
        .iter()
        .map(|c| c.stats.map(|s| s.pending_requests).unwrap_or(0))
        .min()
        .unwrap_or(0);
    let ceiling = min_pending.saturating_add(load_slack);

    let mut best_in_subset: Option<(usize, u64, u64, f64, usize)> = None;
    for (rank, &(idx, _hrw)) in ranked.iter().take(k).enumerate() {
        let c = &candidates[idx];
        let pending = c.stats.map(|s| s.pending_requests).unwrap_or(0);
        if pending > ceiling {
            continue;
        }
        let waiting = c.stats.and_then(|s| s.waiting_requests).unwrap_or(pending);
        let kv = c.stats.and_then(|s| s.kv_cache_usage).unwrap_or(0.0);
        let better = match best_in_subset {
            None => true,
            Some((_, bp, bw, bkv, brank)) => {
                if pending != bp {
                    pending < bp
                } else if waiting != bw {
                    waiting < bw
                } else if (kv - bkv).abs() > 1e-6 {
                    kv < bkv
                } else {
                    rank < brank
                }
            }
        };
        if better {
            best_in_subset = Some((idx, pending, waiting, kv, rank));
        }
    }

    if let Some((idx, _, _, _, _)) = best_in_subset {
        Some(idx)
    } else {
        LeastPending
            .select(&SelectionCtx::none(), candidates)
            .map(|s| s.index)
    }
}

/// Request-scoped routing context (P1c / Batch 5.2): the primary replica holding
/// the request's KV prefix chain, per-replica matched block counts across
/// all candidate owners, the model's prefix block granularity (`block_size`,
/// defaulting to 16 tokens when 0), optional Rendezvous seed for node aggregation,
/// optional sliding-window active preemption set, optional cold-start slow-start
/// penalties for newly-ready replicas, and tunable cost weights.
pub struct SelectionCtx<'a> {
    pub prefix_owner: Option<u32>,
    pub prefix_matches: Option<&'a std::collections::HashMap<u32, usize>>,
    /// Per-replica Host DRAM / Shared L2 matched prefix block counts (`medium = "L2"`).
    pub l2_matches: Option<&'a std::collections::HashMap<u32, usize>>,
    /// True when the model uses a cluster-wide Shared L2 KV pool (e.g. Mooncake RDMA) so any
    /// replica can pull L2 blocks published by peer replicas.
    pub shared_l2_enabled: bool,
    /// Optional online Roofline-calibrated prefill rate (tokens/sec); falls back to default when None.
    pub roofline_prefill_rate_tok_s: Option<f64>,
    /// Optional online Roofline-calibrated local L2 fetch rate (tokens/sec); falls back to default when None.
    pub roofline_l2_fetch_rate_tok_s: Option<f64>,
    /// Total tokenized prompt length in tokens (`0` when unknown).
    pub prompt_tokens: usize,
    pub block_size: usize,
    /// Optional 64-bit seed derived from the shared prefix root block (or session/hint)
    /// to pack cold bursts and reconverge fragmented multi-owners onto `max_owners` nodes.
    pub prefix_key_seed: Option<u64>,
    /// When `Some`, identifies replicas with sliding-window preemption increases (`delta > 0`),
    /// avoiding permanent penalties from monotonic `num_preemptions_total` counters.
    pub active_preemptions: Option<&'a std::collections::HashSet<u32>>,
    /// Optional per-replica decaying virtual pending penalty for newly-ready replicas
    /// (`NEBULA_ENDPOINT_WARMUP_SECS`), protecting cold joins from uncached prefill bursts.
    pub cold_start_penalties: Option<&'a std::collections::HashMap<u32, f64>>,
    pub tuning: PrefixAffinityTuning,
}

impl SelectionCtx<'_> {
    pub fn none() -> Self {
        Self {
            prefix_owner: None,
            prefix_matches: None,
            l2_matches: None,
            shared_l2_enabled: false,
            roofline_prefill_rate_tok_s: None,
            roofline_l2_fetch_rate_tok_s: None,
            prompt_tokens: 0,
            block_size: 16,
            prefix_key_seed: None,
            active_preemptions: None,
            cold_start_penalties: None,
            tuning: PrefixAffinityTuning::default(),
        }
    }

    pub fn tokens_per_block(&self) -> f64 {
        if self.block_size == 0 {
            TOKENS_PER_KV_BLOCK
        } else {
            self.block_size as f64
        }
    }

    #[inline]
    pub fn cold_start_penalty_for(&self, replica_id: u32) -> f64 {
        self.cold_start_penalties
            .and_then(|m| m.get(&replica_id).copied())
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or(0.0)
    }
}

/// Result of a strategy selection: the chosen candidate index plus the
/// reason when the primary signal was unusable and the strategy fell back to
/// `LeastPending` (`"no_signal"` / `"below_threshold"` /
/// `"owner_unavailable"` / `"owner_congested"`), so fallbacks are observable
/// instead of silent.
pub struct Selection {
    pub index: usize,
    pub fallback_reason: Option<&'static str>,
}

/// Trait for pluggable routing strategies.
/// The Router filters candidates (model_uid match, Ready status, plan_version),
/// then delegates selection to the strategy.
pub trait RoutingStrategy: Send + Sync {
    /// Select one candidate from the list.
    fn select(&self, ctx: &SelectionCtx<'_>, candidates: &[Candidate]) -> Option<Selection>;

    /// Human-readable name for logging / metrics.
    fn name(&self) -> &'static str;
}

#[inline]
fn candidate_is_lighter(ctx: &SelectionCtx<'_>, a: &Candidate<'_>, b: &Candidate<'_>) -> bool {
    let ap = a.stats.map(|s| s.pending_requests).unwrap_or(0) as f64
        + ctx.cold_start_penalty_for(a.endpoint.replica_id);
    let bp = b.stats.map(|s| s.pending_requests).unwrap_or(0) as f64
        + ctx.cold_start_penalty_for(b.endpoint.replica_id);
    if (ap - bp).abs() > 1e-9 {
        return ap < bp;
    }
    let aw = a
        .stats
        .and_then(|s| s.waiting_requests)
        .unwrap_or_else(|| a.stats.map(|s| s.pending_requests).unwrap_or(0));
    let bw = b
        .stats
        .and_then(|s| s.waiting_requests)
        .unwrap_or_else(|| b.stats.map(|s| s.pending_requests).unwrap_or(0));
    if aw != bw {
        return aw < bw;
    }
    let akv = a.stats.and_then(|s| s.kv_cache_usage).unwrap_or(f64::MAX);
    let bkv = b.stats.and_then(|s| s.kv_cache_usage).unwrap_or(f64::MAX);
    akv < bkv
}

// ---------------------------------------------------------------------------
// LeastPending — pick the endpoint with fewest pending requests (current default)
// ---------------------------------------------------------------------------

pub struct LeastPending;

impl RoutingStrategy for LeastPending {
    fn select(&self, ctx: &SelectionCtx<'_>, candidates: &[Candidate]) -> Option<Selection> {
        if candidates.is_empty() {
            return None;
        }
        let mut best_idx = 0usize;
        for i in 1..candidates.len() {
            if candidate_is_lighter(ctx, &candidates[i], &candidates[best_idx]) {
                best_idx = i;
            }
        }
        Some(Selection {
            index: best_idx,
            fallback_reason: None,
        })
    }

    fn name(&self) -> &'static str {
        "least_pending"
    }
}

// ---------------------------------------------------------------------------
// PowerOfTwoChoices (P2C) — sample two distinct replicas and pick the lighter
// one, preventing herd behavior on large pools when stats lag behind bursts.
// ---------------------------------------------------------------------------

pub struct PowerOfTwoChoices;

/// Deterministic Power-of-Two Choices helper using SplitMix64 mixing on `seed`.
pub fn select_p2c_with_seed(
    ctx: &SelectionCtx<'_>,
    candidates: &[Candidate],
    seed: u64,
) -> Option<Selection> {
    let n = candidates.len();
    if n == 0 {
        return None;
    }
    if n <= 2 {
        return LeastPending.select(ctx, candidates);
    }
    let h1 = rendezvous_score(seed, 0x517c_c1b7);
    let h2 = rendezvous_score(seed.wrapping_add(0x9E37_79B9_7F4A_7C15), 0x27d4_eb2d);
    let idx_a = (h1 as usize) % n;
    let mut idx_b = (h2 as usize) % (n - 1);
    if idx_b >= idx_a {
        idx_b += 1;
    }
    let chosen = if candidate_is_lighter(ctx, &candidates[idx_b], &candidates[idx_a]) {
        idx_b
    } else {
        idx_a
    };
    Some(Selection {
        index: chosen,
        fallback_reason: None,
    })
}

impl RoutingStrategy for PowerOfTwoChoices {
    fn select(&self, ctx: &SelectionCtx<'_>, candidates: &[Candidate]) -> Option<Selection> {
        let tick = P2C_COUNTER.fetch_add(1, Ordering::Relaxed);
        select_p2c_with_seed(ctx, candidates, tick)
    }

    fn name(&self) -> &'static str {
        "power_of_two"
    }
}

fn select_cold_fallback(ctx: &SelectionCtx<'_>, candidates: &[Candidate]) -> Option<Selection> {
    if ctx.tuning.cold_fallback_p2c {
        PowerOfTwoChoices.select(ctx, candidates)
    } else {
        LeastPending.select(ctx, candidates)
    }
}

// ---------------------------------------------------------------------------
// LeastKvCache — pick the endpoint with lowest KV cache usage (bytes)
// Falls back to LeastPending when no KV cache data is available.
// ---------------------------------------------------------------------------

pub struct LeastKvCache;

impl RoutingStrategy for LeastKvCache {
    fn select(&self, ctx: &SelectionCtx<'_>, candidates: &[Candidate]) -> Option<Selection> {
        let mut best_idx: Option<usize> = None;
        let mut best_kv = f64::MAX;
        let mut has_kv_data = false;

        for (i, c) in candidates.iter().enumerate() {
            if let Some(usage) = c.stats.and_then(|s| s.kv_cache_usage) {
                has_kv_data = true;
                if usage < best_kv {
                    best_kv = usage;
                    best_idx = Some(i);
                }
            }
        }

        if has_kv_data {
            return best_idx.map(|index| Selection {
                index,
                fallback_reason: None,
            });
        }

        // Fallback: least pending
        LeastPending.select(ctx, candidates).map(|mut s| {
            s.fallback_reason = Some("no_signal");
            s
        })
    }

    fn name(&self) -> &'static str {
        "least_kv_cache"
    }
}

// ---------------------------------------------------------------------------
// PrefixCacheAware — pick the endpoint with highest prefix cache hit rate.
// Falls back to LeastPending when hit rate is below threshold or unavailable.
// ---------------------------------------------------------------------------

const PREFIX_CACHE_THRESHOLD: f64 = 0.1;

pub struct PrefixCacheAware;

impl RoutingStrategy for PrefixCacheAware {
    fn select(&self, ctx: &SelectionCtx<'_>, candidates: &[Candidate]) -> Option<Selection> {
        let mut best_idx: Option<usize> = None;
        let mut best_hit_rate: f64 = -1.0;
        let mut has_cache_data = false;

        for (i, c) in candidates.iter().enumerate() {
            if let Some(hit_rate) = c.stats.and_then(|s| s.prefix_cache_hit_rate) {
                has_cache_data = true;
                if hit_rate > best_hit_rate {
                    best_hit_rate = hit_rate;
                    best_idx = Some(i);
                }
            }
        }

        if has_cache_data && best_hit_rate >= PREFIX_CACHE_THRESHOLD {
            return best_idx.map(|index| Selection {
                index,
                fallback_reason: None,
            });
        }

        // Fallback: least pending
        let reason: &'static str = if has_cache_data {
            "below_threshold"
        } else {
            "no_signal"
        };
        LeastPending.select(ctx, candidates).map(|mut s| {
            s.fallback_reason = Some(reason);
            s
        })
    }

    fn name(&self) -> &'static str {
        "prefix_cache_aware"
    }
}

// ---------------------------------------------------------------------------
// PrefixAffinity (P1c + Batch 5.2) — route by joint cost function:
//   Score(w) = SavedPrefillTokens(w) - QueueWaitCost(w) - KvUsagePenalty(w)
// across multi-owner prefix candidates, spilling over to an idle replica with
// `fallback_reason = Some("owner_congested")` when all prefix owners are
// queued deeper than the prefill savings justify.
// ---------------------------------------------------------------------------

const TOKENS_PER_KV_BLOCK: f64 = 16.0;
const QUEUE_WAIT_COST_PER_PENDING: f64 = 64.0;
/// Head-of-Line waiting requests (`num_requests_waiting`, blocked behind an
/// incomplete chunked prefill or KV admission) incur a steeper latency cost
/// than requests already running in the GPU batch (TokenSpeed `scheduler.md` §1.1).
const QUEUE_WAIT_COST_PER_WAITING: f64 = 96.0;
const KV_USAGE_PENALTY_WEIGHT: f64 = 16.0;
const PREEMPTION_PENALTY_WEIGHT: f64 = 32.0;
pub const DEFAULT_PREFIX_MAX_OWNERS: usize = 2;
pub const DEFAULT_PREFIX_OWNER_SLACK: u64 = 4;
const MAX_CONSOLIDATION_BONUS_TOKENS: f64 = 24.0;

pub struct PrefixAffinity;

impl RoutingStrategy for PrefixAffinity {
    fn select(&self, ctx: &SelectionCtx<'_>, candidates: &[Candidate]) -> Option<Selection> {
        if candidates.is_empty() {
            return None;
        }
        let has_any_signal = ctx.prefix_owner.is_some()
            || ctx.prefix_matches.map(|m| !m.is_empty()).unwrap_or(false);
        if !has_any_signal {
            // Cold prefix with a known root block hash: pack onto the deterministic
            // `max_owners` Rendezvous subset (within bounded load slack) instead of
            // spraying concurrent cold requests across every node in the cluster.
            if let Some(seed) = ctx.prefix_key_seed {
                if let Some(index) = select_bounded_rendezvous(
                    candidates,
                    seed,
                    ctx.tuning.max_owners,
                    ctx.tuning.owner_load_slack,
                ) {
                    return Some(Selection {
                        index,
                        fallback_reason: Some("no_signal"),
                    });
                }
            }
            return select_cold_fallback(ctx, candidates).map(|mut s| {
                s.fallback_reason = Some("no_signal");
                s
            });
        }

        let matched_blocks_for = |replica_id: u32| -> usize {
            if let Some(m) = ctx.prefix_matches {
                if let Some(&blocks) = m.get(&replica_id) {
                    return blocks;
                }
            }
            if ctx.prefix_owner == Some(replica_id) {
                1
            } else {
                0
            }
        };

        let any_owner_available = candidates
            .iter()
            .any(|c| matched_blocks_for(c.endpoint.replica_id) > 0);
        if !any_owner_available {
            // Owner was filtered out (draining / circuit / stale plan).
            if let Some(seed) = ctx.prefix_key_seed {
                if let Some(index) = select_bounded_rendezvous(
                    candidates,
                    seed,
                    ctx.tuning.max_owners,
                    ctx.tuning.owner_load_slack,
                ) {
                    return Some(Selection {
                        index,
                        fallback_reason: Some("owner_unavailable"),
                    });
                }
            }
            return select_cold_fallback(ctx, candidates).map(|mut s| {
                s.fallback_reason = Some("owner_unavailable");
                s
            });
        }

        // Compute Rendezvous rank per replica when `prefix_key_seed` and `max_owners`
        // are active so fragmented multi-owners reconverge onto the primary K nodes
        // once transient queue pressure subsides.
        let rendezvous_ranks: Option<std::collections::HashMap<u32, usize>> =
            ctx.prefix_key_seed.and_then(|seed| {
                if ctx.tuning.max_owners == 0 {
                    return None;
                }
                let mut order: Vec<(u32, u64)> = candidates
                    .iter()
                    .map(|c| {
                        (
                            c.endpoint.replica_id,
                            rendezvous_score(seed, c.endpoint.replica_id),
                        )
                    })
                    .collect();
                order.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                Some(
                    order
                        .into_iter()
                        .enumerate()
                        .map(|(rank, (rid, _))| (rid, rank))
                        .collect(),
                )
            });

        let mut best_idx = 0usize;
        let mut best_score = f64::NEG_INFINITY;
        let mut best_blocks = 0usize;

        let tokens_per_block = ctx.tokens_per_block();
        let tuning = &ctx.tuning;
        for (i, c) in candidates.iter().enumerate() {
            let rid = c.endpoint.replica_id;
            let blocks = matched_blocks_for(rid);
            let saved_tokens = (blocks as f64) * tokens_per_block;
            let consolidation_bonus = if blocks > 0 {
                rendezvous_ranks
                    .as_ref()
                    .and_then(|m| m.get(&rid).copied())
                    .filter(|&rank| rank < tuning.max_owners)
                    .map(|rank| {
                        let cap = (saved_tokens * 0.25).min(MAX_CONSOLIDATION_BONUS_TOKENS);
                        cap / ((rank + 1) as f64)
                    })
                    .unwrap_or(0.0)
            } else {
                0.0
            };
            let queue_cost = match c
                .stats
                .and_then(|s| Some((s.waiting_requests?, s.running_requests?)))
            {
                Some((waiting, running)) => {
                    tuning.wait_cost_waiting * (waiting as f64)
                        + tuning.wait_cost_running * (running as f64)
                }
                None => {
                    let pending = c.stats.map(|s| s.pending_requests).unwrap_or(0) as f64;
                    tuning.wait_cost_running * pending
                }
            };
            let kv_usage = c
                .stats
                .and_then(|s| s.kv_cache_usage)
                .unwrap_or(0.0)
                .clamp(0.0, 1.0);
            let is_preempting = match ctx.active_preemptions {
                Some(active) => active.contains(&rid),
                None => c.stats.and_then(|s| s.num_preemptions_total).unwrap_or(0) > 0,
            };
            let preemption_penalty = if is_preempting {
                tuning.preemption_penalty
            } else {
                0.0
            };
            let cold_start_cost = ctx.cold_start_penalty_for(rid) * tuning.wait_cost_running;
            let score = saved_tokens + consolidation_bonus
                - queue_cost
                - cold_start_cost
                - tuning.kv_usage_penalty * kv_usage
                - preemption_penalty;
            // Tie-break: higher score > deeper matched blocks > primary prefix_owner > lower index
            let is_better = if (score - best_score).abs() > 1e-9 {
                score > best_score
            } else if blocks != best_blocks {
                blocks > best_blocks
            } else {
                ctx.prefix_owner == Some(rid)
            };
            if is_better {
                best_score = score;
                best_blocks = blocks;
                best_idx = i;
            }
        }

        let fallback_reason = if best_blocks == 0 {
            Some("owner_congested")
        } else {
            None
        };
        Some(Selection {
            index: best_idx,
            fallback_reason,
        })
    }

    fn name(&self) -> &'static str {
        "prefix_affinity"
    }
}

// ---------------------------------------------------------------------------
// PredictedTtft (Phase 2) — EvolvingInfra tiered L1/L2 predicted-TTFT router:
//   cost(P) = backlog(P) + uncached(P)
//           + R * max(0, tau_fetch(fetched_P) - backlog(P) / R)
//           + lambda * fetched(P)
// Balances HBM L1 hits, Host/Shared L2 fetch latency (overlapping with backlog),
// and dynamic copy_price (capped at 32.0) to eliminate hot-replica TTFT spikes.
// ---------------------------------------------------------------------------

const DEFAULT_PREFILL_RATE_TOK_S: f64 = 16_000.0;
const DEFAULT_L2_FETCH_RATE_TOK_S: f64 = 120_000.0;
const DEFAULT_TOKENS_PER_WAITING_REQ: f64 = 2_048.0;
const DEFAULT_TOKENS_PER_RUNNING_REQ: f64 = 512.0;
const MAX_AUTO_COPY_PRICE: f64 = 32.0;

pub struct PredictedTtft;

const DEFAULT_REMOTE_L2_FETCH_RATE_TOK_S: f64 = 80_000.0;
const SHARED_L2_REMOTE_COPY_PRICE: f64 = 0.10;

impl RoutingStrategy for PredictedTtft {
    fn select(&self, ctx: &SelectionCtx<'_>, candidates: &[Candidate]) -> Option<Selection> {
        if candidates.is_empty() {
            return None;
        }
        let block_tokens = ctx.tokens_per_block();
        let max_gpu_toks = ctx
            .prefix_matches
            .and_then(|m| m.values().copied().max())
            .unwrap_or(0) as f64
            * block_tokens;
        let max_l2_toks = ctx
            .l2_matches
            .and_then(|m| m.values().copied().max())
            .unwrap_or(0) as f64
            * block_tokens;
        let prompt_tokens = (ctx.prompt_tokens as f64)
            .max(max_gpu_toks.max(max_l2_toks))
            .max(block_tokens);

        let any_signal = max_gpu_toks > 0.0 || max_l2_toks > 0.0;
        if !any_signal && candidates.len() > 1 {
            if let Some(sel) = PowerOfTwoChoices.select(ctx, candidates) {
                return Some(Selection {
                    index: sel.index,
                    fallback_reason: Some("no_signal"),
                });
            }
        }
        let total_pending: f64 = candidates
            .iter()
            .map(|c| c.stats.map(|s| s.pending_requests).unwrap_or(0) as f64)
            .sum();
        let avg_pending = total_pending / (candidates.len() as f64).max(1.0);
        // Adaptive copy_price (`lambda`): low under idle cluster to favor L2 locality,
        // rises with queue congestion (capped at 32.0) to shed load onto cooler replicas.
        let copy_price = (0.05 + 0.25 * avg_pending).min(MAX_AUTO_COPY_PRICE);

        let mut best_idx = 0usize;
        let mut best_cost = f64::INFINITY;
        let mut ties_seen = 0usize;

        for (i, c) in candidates.iter().enumerate() {
            let rid = c.endpoint.replica_id;
            let gpu_toks = ctx
                .prefix_matches
                .and_then(|m| m.get(&rid).copied())
                .unwrap_or(0) as f64
                * block_tokens;
            let raw_l2_toks = ctx
                .l2_matches
                .and_then(|m| m.get(&rid).copied())
                .unwrap_or(0) as f64
                * block_tokens;
            let remaining_after_gpu = (prompt_tokens - gpu_toks).max(0.0);
            // `l2_matches` is cumulative prefix depth from block 0 (inclusive of write-through GPU L1),
            // so subtract `gpu_toks` before counting additional local L2 tokens to fetch.
            let local_l2_toks = (raw_l2_toks - gpu_toks).max(0.0).min(remaining_after_gpu);
            let remote_l2_toks = if ctx.shared_l2_enabled {
                (max_l2_toks - gpu_toks - local_l2_toks)
                    .max(0.0)
                    .min((remaining_after_gpu - local_l2_toks).max(0.0))
            } else {
                0.0
            };
            let fetched_l2_toks = local_l2_toks + remote_l2_toks;
            let uncached_toks = (remaining_after_gpu - fetched_l2_toks).max(0.0);

            let pending = c.stats.map(|s| s.pending_requests).unwrap_or(0) as f64
                + ctx.cold_start_penalty_for(rid);
            let waiting = c
                .stats
                .and_then(|s| s.waiting_requests)
                .map(|w| w as f64)
                .unwrap_or(pending);
            let running = c
                .stats
                .and_then(|s| s.running_requests)
                .map(|r| r as f64)
                .unwrap_or((pending - waiting).max(0.0));

            let prefill_rate = ctx
                .roofline_prefill_rate_tok_s
                .filter(|r| r.is_finite() && *r > 0.0)
                .unwrap_or(DEFAULT_PREFILL_RATE_TOK_S);
            let local_l2_rate = ctx
                .roofline_l2_fetch_rate_tok_s
                .filter(|r| r.is_finite() && *r > 0.0)
                .unwrap_or(DEFAULT_L2_FETCH_RATE_TOK_S);
            let running_tok_weight =
                (prompt_tokens * 0.15).clamp(DEFAULT_TOKENS_PER_RUNNING_REQ, 3_072.0);
            let backlog_toks =
                waiting * DEFAULT_TOKENS_PER_WAITING_REQ + running * running_tok_weight;
            let tau_fetch_s =
                local_l2_toks / local_l2_rate + remote_l2_toks / DEFAULT_REMOTE_L2_FETCH_RATE_TOK_S;
            let backlog_s = backlog_toks / prefill_rate;
            let exposed_fetch_toks = prefill_rate * (tau_fetch_s - backlog_s).max(0.0);
            let kv_usage = c.stats.and_then(|s| s.kv_cache_usage).unwrap_or(0.0);
            let preempt_pen = if ctx.active_preemptions.is_some_and(|s| s.contains(&rid)) {
                DEFAULT_TOKENS_PER_WAITING_REQ * 2.0
            } else {
                0.0
            };

            let cost = backlog_toks
                + uncached_toks
                + exposed_fetch_toks
                + copy_price * local_l2_toks
                + SHARED_L2_REMOTE_COPY_PRICE * remote_l2_toks
                + kv_usage * 512.0
                + preempt_pen;

            if cost < best_cost - 1e-6 {
                best_cost = cost;
                best_idx = i;
                ties_seen = 1;
            } else if (cost - best_cost).abs() <= 1e-6 {
                if candidate_is_lighter(ctx, c, &candidates[best_idx]) {
                    best_cost = cost;
                    best_idx = i;
                    ties_seen = 1;
                } else if !candidate_is_lighter(ctx, &candidates[best_idx], c) {
                    ties_seen += 1;
                    let pick = (P2C_COUNTER.fetch_add(1, Ordering::Relaxed) as usize) % ties_seen;
                    if pick == 0 {
                        best_idx = i;
                    }
                }
            }
        }

        Some(Selection {
            index: best_idx,
            fallback_reason: (!any_signal).then_some("no_signal"),
        })
    }

    fn name(&self) -> &'static str {
        "predicted_ttft"
    }
}

/// Parse a strategy name string into a boxed strategy.
pub fn parse_strategy(name: &str) -> Result<Box<dyn RoutingStrategy>, String> {
    match name {
        "least_pending" => Ok(Box::new(LeastPending)),
        "power_of_two" | "p2c" => Ok(Box::new(PowerOfTwoChoices)),
        "least_kv_cache" => Ok(Box::new(LeastKvCache)),
        "prefix_cache_aware" => Ok(Box::new(PrefixCacheAware)),
        "prefix_affinity" => Ok(Box::new(PrefixAffinity)),
        "predicted_ttft" => Ok(Box::new(PredictedTtft)),
        other => Err(format!(
            "unknown routing strategy '{}', available: least_pending, power_of_two, p2c, least_kv_cache, prefix_cache_aware, prefix_affinity, predicted_ttft",
            other
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use common::{EndpointInfo, EndpointKind, EndpointStats, EndpointStatus};

    fn make_ep(model: &str, replica: u32) -> EndpointInfo {
        EndpointInfo {
            model_uid: model.to_string(),
            replica_id: replica,
            plan_version: 1,
            node_id: "n1".to_string(),
            endpoint_kind: EndpointKind::NativeHttp,
            api_flavor: "openai".to_string(),
            status: EndpointStatus::Ready,
            last_heartbeat_ms: 0,
            status_detail: None,
            grpc_target: None,
            base_url: Some("http://127.0.0.1:8000".to_string()),
            engine_type: None,
            role: Default::default(),
        }
    }

    fn make_stats(
        model: &str,
        replica: u32,
        pending: u64,
        kv_usage: Option<f64>,
        prefix_hit: Option<f64>,
    ) -> EndpointStats {
        EndpointStats {
            model_uid: model.to_string(),
            replica_id: replica,
            last_updated_ms: 0,
            pending_requests: pending,
            prefix_cache_hit_rate: prefix_hit,
            kv_cache_usage: kv_usage,
            ..Default::default()
        }
    }

    #[test]
    fn test_least_pending() {
        let ep0 = make_ep("m", 0);
        let ep1 = make_ep("m", 1);
        let s0 = make_stats("m", 0, 10, None, None);
        let s1 = make_stats("m", 1, 3, None, None);

        let candidates = vec![
            Candidate {
                endpoint: &ep0,
                stats: Some(&s0),
            },
            Candidate {
                endpoint: &ep1,
                stats: Some(&s1),
            },
        ];

        assert_eq!(
            LeastPending
                .select(&SelectionCtx::none(), &candidates)
                .map(|s| (s.index, s.fallback_reason)),
            Some((1, None))
        );
    }

    #[test]
    fn test_least_kv_cache() {
        let ep0 = make_ep("m", 0);
        let ep1 = make_ep("m", 1);
        let s0 = make_stats("m", 0, 1, Some(0.8), None);
        let s1 = make_stats("m", 1, 10, Some(0.2), None);

        let candidates = vec![
            Candidate {
                endpoint: &ep0,
                stats: Some(&s0),
            },
            Candidate {
                endpoint: &ep1,
                stats: Some(&s1),
            },
        ];

        assert_eq!(
            LeastKvCache
                .select(&SelectionCtx::none(), &candidates)
                .map(|s| (s.index, s.fallback_reason)),
            Some((1, None))
        );
    }

    #[test]
    fn test_least_kv_cache_fallback() {
        let ep0 = make_ep("m", 0);
        let ep1 = make_ep("m", 1);
        let s0 = make_stats("m", 0, 10, None, None);
        let s1 = make_stats("m", 1, 3, None, None);

        let candidates = vec![
            Candidate {
                endpoint: &ep0,
                stats: Some(&s0),
            },
            Candidate {
                endpoint: &ep1,
                stats: Some(&s1),
            },
        ];

        // No KV data → falls back to least pending
        assert_eq!(
            LeastKvCache
                .select(&SelectionCtx::none(), &candidates)
                .map(|s| (s.index, s.fallback_reason)),
            Some((1, Some("no_signal")))
        );
    }

    #[test]
    fn test_prefix_cache_aware() {
        let ep0 = make_ep("m", 0);
        let ep1 = make_ep("m", 1);
        let s0 = make_stats("m", 0, 1, None, Some(0.8));
        let s1 = make_stats("m", 1, 1, None, Some(0.3));

        let candidates = vec![
            Candidate {
                endpoint: &ep0,
                stats: Some(&s0),
            },
            Candidate {
                endpoint: &ep1,
                stats: Some(&s1),
            },
        ];

        assert_eq!(
            PrefixCacheAware
                .select(&SelectionCtx::none(), &candidates)
                .map(|s| (s.index, s.fallback_reason)),
            Some((0, None))
        );
    }

    #[test]
    fn test_prefix_cache_aware_fallback_low_hit_rate() {
        let ep0 = make_ep("m", 0);
        let ep1 = make_ep("m", 1);
        let s0 = make_stats("m", 0, 10, None, Some(0.01));
        let s1 = make_stats("m", 1, 3, None, Some(0.02));

        let candidates = vec![
            Candidate {
                endpoint: &ep0,
                stats: Some(&s0),
            },
            Candidate {
                endpoint: &ep1,
                stats: Some(&s1),
            },
        ];

        // All below threshold → falls back to least pending (index 1)
        assert_eq!(
            PrefixCacheAware
                .select(&SelectionCtx::none(), &candidates)
                .map(|s| (s.index, s.fallback_reason)),
            Some((1, Some("below_threshold")))
        );
    }

    #[test]
    fn test_prefix_cache_aware_fallback_no_signal() {
        let ep0 = make_ep("m", 0);
        let ep1 = make_ep("m", 1);
        // Stats present but prefix_cache_hit_rate None (e.g. broken metric
        // parsing) → no signal, must fall back with a visible reason.
        let s0 = make_stats("m", 0, 10, None, None);
        let s1 = make_stats("m", 1, 3, None, None);

        let candidates = vec![
            Candidate {
                endpoint: &ep0,
                stats: Some(&s0),
            },
            Candidate {
                endpoint: &ep1,
                stats: Some(&s1),
            },
        ];

        assert_eq!(
            PrefixCacheAware
                .select(&SelectionCtx::none(), &candidates)
                .map(|s| (s.index, s.fallback_reason)),
            Some((1, Some("no_signal")))
        );
    }

    #[test]
    fn test_prefix_affinity_joint_cost_spills_congested_short_owner_and_retains_deep_owner() {
        let ep0 = make_ep("m", 0);
        let ep1 = make_ep("m", 1);
        // Replica 0 owns 1 block (16 tokens) but has 3 pending requests (cost = 192);
        // Replica 1 is completely idle (0 pending).
        let s0 = make_stats("m", 0, 3, Some(0.4), None);
        let s1 = make_stats("m", 1, 0, Some(0.1), None);
        let candidates = vec![
            Candidate {
                endpoint: &ep0,
                stats: Some(&s0),
            },
            Candidate {
                endpoint: &ep1,
                stats: Some(&s1),
            },
        ];

        let mut short_matches = std::collections::HashMap::new();
        short_matches.insert(0u32, 1usize);
        let ctx_short = SelectionCtx {
            prefix_owner: Some(0),
            prefix_matches: Some(&short_matches),
            block_size: 16,
            ..SelectionCtx::none()
        };
        assert_eq!(
            PrefixAffinity
                .select(&ctx_short, &candidates)
                .map(|s| (s.index, s.fallback_reason)),
            Some((1, Some("owner_congested")))
        );

        // When Replica 0 holds a deep prefix (32 blocks = 512 tokens), saved prefill
        // (512) outweighs 3 pending requests (192), so it stays on Replica 0.
        let mut deep_matches = std::collections::HashMap::new();
        deep_matches.insert(0u32, 32usize);
        let ctx_deep = SelectionCtx {
            prefix_owner: Some(0),
            prefix_matches: Some(&deep_matches),
            block_size: 16,
            ..SelectionCtx::none()
        };
        assert_eq!(
            PrefixAffinity
                .select(&ctx_deep, &candidates)
                .map(|s| (s.index, s.fallback_reason)),
            Some((0, None))
        );

        // With 64-token blocks (e.g. MLA / TokenSpeed prefix_granularity = 64),
        // 4 matched blocks = 256 saved tokens > 3 pending requests (cost = 192),
        // whereas at 16-token blocks 4 blocks = 64 tokens < 192 would have spilled.
        let mut mla_matches = std::collections::HashMap::new();
        mla_matches.insert(0u32, 4usize);
        let ctx_mla = SelectionCtx {
            prefix_owner: Some(0),
            prefix_matches: Some(&mla_matches),
            block_size: 64,
            ..SelectionCtx::none()
        };
        assert_eq!(
            PrefixAffinity
                .select(&ctx_mla, &candidates)
                .map(|s| (s.index, s.fallback_reason)),
            Some((0, None))
        );
    }

    #[test]
    fn test_waiting_vs_running_and_preemption_penalties() {
        let ep0 = make_ep("m", 0);
        let ep1 = make_ep("m", 1);

        // Both replicas have pending_requests = 2, but Replica 0 has 2 waiting
        // (HoL blocked behind chunked prefill), while Replica 1 has 0 waiting
        // and 2 running in batch. LeastPending must prefer Replica 1.
        let mut s0 = make_stats("m", 0, 2, Some(0.3), None);
        s0.waiting_requests = Some(2);
        s0.running_requests = Some(0);

        let mut s1 = make_stats("m", 1, 2, Some(0.3), None);
        s1.waiting_requests = Some(0);
        s1.running_requests = Some(2);

        let candidates = vec![
            Candidate {
                endpoint: &ep0,
                stats: Some(&s0),
            },
            Candidate {
                endpoint: &ep1,
                stats: Some(&s1),
            },
        ];
        assert_eq!(
            LeastPending
                .select(&SelectionCtx::none(), &candidates)
                .map(|s| s.index),
            Some(1)
        );

        // Under PrefixAffinity, if both hold 4 blocks (64 tokens), Replica 1
        // (running batch, lower queue cost and 0 preemptions) beats Replica 0
        // (HoL waiting queue + active preemptions).
        s0.num_preemptions_total = Some(2);
        let candidates_aff = vec![
            Candidate {
                endpoint: &ep0,
                stats: Some(&s0),
            },
            Candidate {
                endpoint: &ep1,
                stats: Some(&s1),
            },
        ];
        let mut both_matches = std::collections::HashMap::new();
        both_matches.insert(0u32, 4usize);
        both_matches.insert(1u32, 4usize);
        let ctx_both = SelectionCtx {
            prefix_owner: Some(0),
            prefix_matches: Some(&both_matches),
            block_size: 16,
            ..SelectionCtx::none()
        };
        assert_eq!(
            PrefixAffinity
                .select(&ctx_both, &candidates_aff)
                .map(|s| (s.index, s.fallback_reason)),
            Some((1, None))
        );
    }

    #[test]
    fn test_bounded_rendezvous_packs_prefix_onto_k_nodes_and_reconverges() {
        let eps: Vec<EndpointInfo> = (0..6).map(|r| make_ep("m", r)).collect();
        let idle_stats: Vec<EndpointStats> = (0..6)
            .map(|r| make_stats("m", r, 0, Some(0.2), None))
            .collect();
        let idle_candidates: Vec<Candidate> = (0..6)
            .map(|i| Candidate {
                endpoint: &eps[i],
                stats: Some(&idle_stats[i]),
            })
            .collect();

        let seed_a = seed_from_bytes(&[b"shared-prefix-alpha"]);
        let seed_b = seed_from_bytes(&[b"shared-prefix-beta"]);

        // Cold burst for seed_a always picks its deterministic primary Rendezvous node.
        let primary_a = PrefixAffinity
            .select(
                &SelectionCtx {
                    prefix_key_seed: Some(seed_a),
                    ..SelectionCtx::none()
                },
                &idle_candidates,
            )
            .unwrap();
        assert_eq!(primary_a.fallback_reason, Some("no_signal"));

        // Even when all 6 replicas hold 32 blocks after an earlier spike, once queues
        // drain back to 0, PrefixAffinity reconverges onto the same primary Rendezvous owner.
        let all_six: std::collections::HashMap<u32, usize> =
            (0..6u32).map(|r| (r, 32usize)).collect();
        let reconverged = PrefixAffinity
            .select(
                &SelectionCtx {
                    prefix_owner: Some(5), // even if replica 5 emitted the latest Stored event
                    prefix_matches: Some(&all_six),
                    block_size: 16,
                    prefix_key_seed: Some(seed_a),
                    ..SelectionCtx::none()
                },
                &idle_candidates,
            )
            .unwrap();
        assert_eq!(reconverged.index, primary_a.index);
        assert_eq!(reconverged.fallback_reason, None);

        // When the top-2 Rendezvous owners for seed_b exceed `min_pending + slack` (0 + 4),
        // bounded Rendezvous spills to an uncongested replica rather than piling up.
        let mut busy_stats = idle_stats.clone();
        let mut ranked_b: Vec<(usize, u64)> = (0..6)
            .map(|i| (i, rendezvous_score(seed_b, i as u32)))
            .collect();
        ranked_b.sort_by(|a, b| b.1.cmp(&a.1));
        let top0 = ranked_b[0].0;
        let top1 = ranked_b[1].0;
        busy_stats[top0].pending_requests = 10;
        busy_stats[top1].pending_requests = 10;
        let busy_candidates: Vec<Candidate> = (0..6)
            .map(|i| Candidate {
                endpoint: &eps[i],
                stats: Some(&busy_stats[i]),
            })
            .collect();
        let spilled = select_bounded_rendezvous(&busy_candidates, seed_b, 2, 4).unwrap();
        assert!(spilled != top0 && spilled != top1);
    }

    #[test]
    fn test_power_of_two_choices_avoids_herd_and_prefers_lighter_sample() {
        assert_eq!(
            parse_strategy("power_of_two").unwrap().name(),
            "power_of_two"
        );
        assert_eq!(parse_strategy("p2c").unwrap().name(), "power_of_two");

        // 10 replicas: all have 0 pending (stale stats during a cold burst).
        // LeastPending always picks index 0 (herd behavior); P2C spreads across
        // the pool over 200 requests.
        let eps: Vec<EndpointInfo> = (0..10u32).map(|r| make_ep("m", r)).collect();
        let stats: Vec<EndpointStats> = (0..10u32)
            .map(|r| make_stats("m", r, 0, Some(0.1), None))
            .collect();
        let candidates: Vec<Candidate> = (0..10)
            .map(|i| Candidate {
                endpoint: &eps[i],
                stats: Some(&stats[i]),
            })
            .collect();

        let mut counts = [0usize; 10];
        for seed in 0..200u64 {
            let sel = select_p2c_with_seed(&SelectionCtx::none(), &candidates, seed).unwrap();
            counts[sel.index] += 1;
        }
        let touched = counts.iter().filter(|&&c| c > 0).count();
        assert!(
            touched >= 8,
            "P2C should spread equal-load cold bursts across replicas, got {counts:?}"
        );

        // When one replica is heavily overloaded (pending=100) and all others are 0,
        // P2C must NEVER pick the overloaded replica because every pair contains a
        // 0-pending peer.
        let mut skewed_stats = stats.clone();
        skewed_stats[3].pending_requests = 100;
        let skewed: Vec<Candidate> = (0..10)
            .map(|i| Candidate {
                endpoint: &eps[i],
                stats: Some(&skewed_stats[i]),
            })
            .collect();
        for seed in 0..200u64 {
            let sel = select_p2c_with_seed(&SelectionCtx::none(), &skewed, seed).unwrap();
            assert_ne!(
                sel.index, 3,
                "P2C must never pick the sole overloaded replica"
            );
        }
    }

    #[test]
    fn test_cold_start_penalty_protects_new_replica_until_warm_or_peers_busy() {
        let ep0 = make_ep("m", 0);
        let ep1 = make_ep("m", 1);
        // Replica 0 is established (pending=1), Replica 1 just joined (pending=0, cold).
        let s0 = make_stats("m", 0, 1, Some(0.2), None);
        let s1 = make_stats("m", 1, 0, Some(0.0), None);
        let candidates = vec![
            Candidate {
                endpoint: &ep0,
                stats: Some(&s0),
            },
            Candidate {
                endpoint: &ep1,
                stats: Some(&s1),
            },
        ];

        // Without cold-start penalty, LeastPending immediately routes to Replica 1.
        let without = LeastPending
            .select(&SelectionCtx::none(), &candidates)
            .unwrap();
        assert_eq!(without.index, 1);

        // With cold-start penalty=3.0 on Replica 1 (effective pending 3.0 > 1.0),
        // LeastPending keeps traffic on established Replica 0.
        let mut penalties = std::collections::HashMap::new();
        penalties.insert(1u32, 3.0);
        let with_ramp = LeastPending
            .select(
                &SelectionCtx {
                    cold_start_penalties: Some(&penalties),
                    ..SelectionCtx::none()
                },
                &candidates,
            )
            .unwrap();
        assert_eq!(with_ramp.index, 0);

        // Once Replica 0 gets busy (pending=5 > 0 + 3.0), traffic spills to Replica 1.
        let s0_busy = make_stats("m", 0, 5, Some(0.5), None);
        let busy_candidates = vec![
            Candidate {
                endpoint: &ep0,
                stats: Some(&s0_busy),
            },
            Candidate {
                endpoint: &ep1,
                stats: Some(&s1),
            },
        ];
        let spilled = LeastPending
            .select(
                &SelectionCtx {
                    cold_start_penalties: Some(&penalties),
                    ..SelectionCtx::none()
                },
                &busy_candidates,
            )
            .unwrap();
        assert_eq!(spilled.index, 1);

        // In PrefixAffinity, once Replica 1 actually owns warm KV blocks (e.g. 32 blocks =
        // 512 saved tokens > 3.0 * 64 = 192 penalty), it wins immediately.
        let mut matches = std::collections::HashMap::new();
        matches.insert(1u32, 32usize);
        let warm_win = PrefixAffinity
            .select(
                &SelectionCtx {
                    prefix_owner: Some(1),
                    prefix_matches: Some(&matches),
                    block_size: 16,
                    cold_start_penalties: Some(&penalties),
                    ..SelectionCtx::none()
                },
                &candidates,
            )
            .unwrap();
        assert_eq!(warm_win.index, 1);
        assert_eq!(warm_win.fallback_reason, None);
    }

    #[test]
    fn test_prefix_affinity_cold_fallback_p2c_spreads_no_signal_requests() {
        let eps: Vec<EndpointInfo> = (0..8u32).map(|r| make_ep("m", r)).collect();
        let stats: Vec<EndpointStats> = (0..8u32)
            .map(|r| make_stats("m", r, 0, Some(0.1), None))
            .collect();
        let candidates: Vec<Candidate> = (0..8)
            .map(|i| Candidate {
                endpoint: &eps[i],
                stats: Some(&stats[i]),
            })
            .collect();

        let tuning = PrefixAffinityTuning {
            cold_fallback_p2c: true,
            ..PrefixAffinityTuning::default()
        };
        let mut seen = std::collections::HashSet::new();
        for _ in 0..64 {
            let sel = PrefixAffinity
                .select(
                    &SelectionCtx {
                        tuning,
                        ..SelectionCtx::none()
                    },
                    &candidates,
                )
                .unwrap();
            assert_eq!(sel.fallback_reason, Some("no_signal"));
            seen.insert(sel.index);
        }
        assert!(
            seen.len() >= 4,
            "cold_fallback_p2c should distribute unmatched requests, only hit {seen:?}"
        );
    }

    #[test]
    fn predicted_ttft_balances_gpu_l2_locality_and_hot_replica_backlog() {
        let strat = parse_strategy("predicted_ttft").expect("parse predicted_ttft");
        assert_eq!(strat.name(), "predicted_ttft");

        let eps = [make_ep("m1", 0), make_ep("m1", 1), make_ep("m1", 2)];
        // Case 1: Idle cluster — GPU hit on r0 beats L2 hit on r1 beats cold r2.
        let idle = [
            EndpointStats {
                pending_requests: 0,
                ..Default::default()
            },
            EndpointStats {
                pending_requests: 0,
                ..Default::default()
            },
            EndpointStats {
                pending_requests: 0,
                ..Default::default()
            },
        ];
        let cands_idle: Vec<Candidate> = (0..3)
            .map(|i| Candidate {
                endpoint: &eps[i],
                stats: Some(&idle[i]),
            })
            .collect();
        let mut gpu = std::collections::HashMap::new();
        gpu.insert(0u32, 32usize); // 32 * 128 = 4096 GPU tokens
        let mut l2 = std::collections::HashMap::new();
        l2.insert(1u32, 32usize); // 32 * 128 = 4096 L2 tokens
        let sel1 = strat
            .select(
                &SelectionCtx {
                    prefix_matches: Some(&gpu),
                    l2_matches: Some(&l2),
                    prompt_tokens: 4096,
                    block_size: 128,
                    ..SelectionCtx::none()
                },
                &cands_idle,
            )
            .expect("sel1");
        assert_eq!(sel1.index, 0, "idle GPU L1 hit must win over L2 and cold");

        // Case 2: r0 (GPU) is heavily congested (8 waiting), r1 (L2) is idle -> r1 beats both r0 & cold r2!
        let congested = [
            EndpointStats {
                pending_requests: 8,
                waiting_requests: Some(8),
                ..Default::default()
            },
            EndpointStats {
                pending_requests: 0,
                waiting_requests: Some(0),
                ..Default::default()
            },
            EndpointStats {
                pending_requests: 0,
                waiting_requests: Some(0),
                ..Default::default()
            },
        ];
        let cands_cong: Vec<Candidate> = (0..3)
            .map(|i| Candidate {
                endpoint: &eps[i],
                stats: Some(&congested[i]),
            })
            .collect();
        let sel2 = strat
            .select(
                &SelectionCtx {
                    prefix_matches: Some(&gpu),
                    l2_matches: Some(&l2),
                    prompt_tokens: 4096,
                    block_size: 128,
                    ..SelectionCtx::none()
                },
                &cands_cong,
            )
            .expect("sel2");
        assert_eq!(
            sel2.index, 1,
            "idle L2 replica must win when GPU owner is heavily congested"
        );
    }

    #[test]
    fn predicted_ttft_shared_l2_sheds_congested_gpu_owner_onto_idle_peer() {
        let strat = parse_strategy("predicted_ttft").expect("parse predicted_ttft");
        let eps = [make_ep("m1", 0), make_ep("m1", 1)];
        // r0 owns 16K GPU + L2 prefix, with 4 waiting requests (8,192 backlog tok); r1 is idle.
        let stats = [
            EndpointStats {
                pending_requests: 4,
                waiting_requests: Some(4),
                ..Default::default()
            },
            EndpointStats {
                pending_requests: 0,
                waiting_requests: Some(0),
                ..Default::default()
            },
        ];
        let cands: Vec<Candidate> = (0..2)
            .map(|i| Candidate {
                endpoint: &eps[i],
                stats: Some(&stats[i]),
            })
            .collect();
        let mut gpu = std::collections::HashMap::new();
        gpu.insert(0u32, 128usize); // 16,384 tokens on r0 GPU
        let mut l2 = std::collections::HashMap::new();
        l2.insert(0u32, 128usize); // 16,384 tokens published to Shared L2 by r0

        // Without Shared L2, r1 sees 16,384 uncached tokens (> r0's 12*512 backlog), staying on r0.
        let sel_local = strat
            .select(
                &SelectionCtx {
                    prefix_matches: Some(&gpu),
                    l2_matches: Some(&l2),
                    shared_l2_enabled: false,
                    prompt_tokens: 16_384,
                    block_size: 128,
                    ..SelectionCtx::none()
                },
                &cands,
            )
            .expect("sel_local");
        assert_eq!(sel_local.index, 0);

        // With Shared L2 enabled, r1 can RDMA-pull the 16,384 tokens from Shared L2, shedding r0's backlog!
        let sel_shared = strat
            .select(
                &SelectionCtx {
                    prefix_matches: Some(&gpu),
                    l2_matches: Some(&l2),
                    shared_l2_enabled: true,
                    prompt_tokens: 16_384,
                    block_size: 128,
                    ..SelectionCtx::none()
                },
                &cands,
            )
            .expect("sel_shared");
        assert_eq!(
            sel_shared.index, 1,
            "idle peer must absorb overflow via Shared L2 RDMA pull"
        );
    }

    #[test]
    fn predicted_ttft_write_through_l2_does_not_double_count_or_penalize_gpu_owner() {
        let strat = parse_strategy("predicted_ttft").expect("parse predicted_ttft");
        let eps = [make_ep("m1", 0), make_ep("m1", 1)];
        // Both replicas have moderate backlog so `copy_price` is elevated (~2.05).
        // r0 holds the first 8K of a 16K prompt in BOTH GPU L1 and write-through local L2
        // (same 0..8K prefix); r1 holds 0 blocks. r0 must NOT be penalized for "fetching"
        // the 8K it already holds in GPU HBM!
        let stats = [
            EndpointStats {
                pending_requests: 8,
                waiting_requests: Some(2),
                running_requests: Some(6),
                ..Default::default()
            },
            EndpointStats {
                pending_requests: 8,
                waiting_requests: Some(2),
                running_requests: Some(6),
                ..Default::default()
            },
        ];
        let cands: Vec<Candidate> = (0..2)
            .map(|i| Candidate {
                endpoint: &eps[i],
                stats: Some(&stats[i]),
            })
            .collect();
        let mut gpu = std::collections::HashMap::new();
        gpu.insert(0u32, 64usize); // 8,192 tokens in r0 GPU L1
        let mut l2 = std::collections::HashMap::new();
        l2.insert(0u32, 64usize); // Same 8,192 tokens in r0 write-through L2

        let sel = strat
            .select(
                &SelectionCtx {
                    prefix_matches: Some(&gpu),
                    l2_matches: Some(&l2),
                    shared_l2_enabled: false,
                    prompt_tokens: 16_384,
                    block_size: 128,
                    ..SelectionCtx::none()
                },
                &cands,
            )
            .expect("sel");
        assert_eq!(
            sel.index, 0,
            "r0 already holds 0..8K in GPU HBM and must beat cold r1 without fake L2 copy penalty"
        );
    }

    #[test]
    fn predicted_ttft_cold_burst_spreads_across_all_replicas_without_index0_hotspot() {
        let strat = parse_strategy("predicted_ttft").expect("parse predicted_ttft");
        let eps = [
            make_ep("m1", 0),
            make_ep("m1", 1),
            make_ep("m1", 2),
            make_ep("m1", 3),
        ];
        let idle = [
            EndpointStats::default(),
            EndpointStats::default(),
            EndpointStats::default(),
            EndpointStats::default(),
        ];
        let cands: Vec<Candidate> = (0..4)
            .map(|i| Candidate {
                endpoint: &eps[i],
                stats: Some(&idle[i]),
            })
            .collect();
        let mut counts = [0usize; 4];
        for _ in 0..200 {
            let sel = strat
                .select(
                    &SelectionCtx {
                        shared_l2_enabled: true,
                        prompt_tokens: 16_384,
                        block_size: 128,
                        ..SelectionCtx::none()
                    },
                    &cands,
                )
                .expect("cold sel");
            assert_eq!(sel.fallback_reason, Some("no_signal"));
            counts[sel.index] += 1;
        }
        assert!(
            counts.iter().all(|&c| c > 10),
            "cold burst must spread across all 4 replicas instead of piling onto index 0: {counts:?}"
        );
    }
}
