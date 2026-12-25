use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use common::{EndpointInfo, EndpointStats};

static P2C_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Number of prefix-affinity selections that abandoned the Rendezvous owner
/// because its local prefix cache looked cold or its KV pool looked full.
pub static PREFIX_COLD_SPILLOVER_TOTAL: AtomicU64 = AtomicU64::new(0);

/// Owner replicas whose prefix-cache hit rate is below this are treated as
/// having lost the warm prefix they were chosen for.
const DEFAULT_PREFIX_MIN_HIT_RATE: f64 = 0.4;
/// Owner replicas whose KV occupancy is at or above this are treated as full:
/// new requests would evict the prefix they depend on.
const DEFAULT_PREFIX_OWNER_KV_MAX: f64 = 0.95;
/// Cumulative prefix-cache queries below this are too few to trust a hit rate
/// (a freshly started replica reports 0% until it serves a warm request).
const MIN_PREFIX_QUERIES_FOR_HIT_RATE: f64 = 16.0;

/// A candidate endpoint paired with its freshest optional stats.
pub struct Candidate<'a> {
    pub endpoint: &'a EndpointInfo,
    pub stats: Option<&'a EndpointStats>,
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

/// Cache-health thresholds a strategy wants applied before a sticky session
/// anchor is reused. Only strategies whose value depends on keeping a prefix
/// warm on one replica need this; pure load balancers keep raw stickiness.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AnchorHealthGate {
    pub min_hit_rate: f64,
    pub kv_max: f64,
}

/// Routing strategy for selecting among healthy candidate replicas.
pub trait RoutingStrategy: Send + Sync {
    fn name(&self) -> &'static str;
    fn select<'a>(
        &self,
        candidates: &[Candidate<'a>],
        prefix_seed: Option<u64>,
    ) -> Option<&'a EndpointInfo>;

    /// When `Some`, the router re-validates a sticky session anchor against the
    /// engine's APC report before reusing it. `None` keeps pure stickiness.
    fn anchor_health_gate(&self) -> Option<AnchorHealthGate> {
        None
    }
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

#[inline]
fn load_score(c: &Candidate<'_>) -> (u64, u64) {
    match c.stats {
        Some(s) => {
            let kv_bp = (s.kv_cache_usage.unwrap_or(0.0).clamp(0.0, 1.0) * 10_000.0) as u64;
            (s.pending_requests, kv_bp)
        }
        None => (u64::MAX / 2, 0),
    }
}

fn env_f64(name: &str, default: f64) -> f64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite())
        .unwrap_or(default)
}

/// Whether a replica's local prefix cache is too cold or too full to keep
/// serving as the affinity owner for its current request mix.
///
/// A missing metric is never treated as zero: engines that do not expose a
/// prefix-cache hit rate simply keep the old pending-only behaviour.
pub fn prefix_cache_is_cold(stats: &EndpointStats, min_hit_rate: f64, kv_max: f64) -> bool {
    let hit_rate_is_cold = stats.prefix_cache_hit_rate.is_some_and(|hit| {
        hit.is_finite()
            && stats
                .prefix_cache_queries_total
                .is_none_or(|queries| queries >= MIN_PREFIX_QUERIES_FOR_HIT_RATE)
            && hit < min_hit_rate
    });
    let kv_is_full = stats
        .kv_cache_usage
        .is_some_and(|kv| kv.is_finite() && kv >= kv_max);
    hit_rate_is_cold || kv_is_full
}

/// Picks the candidate with lowest `(pending_requests, kv_cache_usage)`.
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

/// Power-of-Two Choices: sample 2 candidates and pick the less loaded one.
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

/// Lightweight Rendezvous prefix affinity with load-bounded spillover.
///
/// Maps each prompt prefix seed to a primary owner replica (highest Rendezvous score)
/// so XEngine's local APC stays hot, while spilling over to the least-loaded replica
/// whenever the owner is significantly more congested than the cluster minimum, or
/// whenever the owner's own APC report shows its prefix cache has gone cold or its
/// KV pool is full.
pub struct PrefixAffinity {
    owner_load_slack: u64,
    min_hit_rate: f64,
    owner_kv_max: f64,
}

impl Default for PrefixAffinity {
    fn default() -> Self {
        let slack = std::env::var("NEBULA_PREFIX_OWNER_SLACK")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(4);
        Self {
            owner_load_slack: slack,
            min_hit_rate: env_f64("NEBULA_PREFIX_MIN_HIT_RATE", DEFAULT_PREFIX_MIN_HIT_RATE),
            owner_kv_max: env_f64("NEBULA_PREFIX_OWNER_KV_MAX", DEFAULT_PREFIX_OWNER_KV_MAX),
        }
    }
}

impl PrefixAffinity {
    fn owner_is_warm(&self, stats: Option<&EndpointStats>) -> bool {
        stats.is_none_or(|s| !prefix_cache_is_cold(s, self.min_hit_rate, self.owner_kv_max))
    }

    /// Whether this selection actually left a cold owner. When every replica is
    /// cold the fallback can still land back on the owner, which is not a spillover.
    fn counts_as_cold_spillover(&self, owner: &Candidate<'_>, chosen: &EndpointInfo) -> bool {
        !self.owner_is_warm(owner.stats) && chosen.replica_id != owner.endpoint.replica_id
    }
}

impl RoutingStrategy for PrefixAffinity {
    fn name(&self) -> &'static str {
        "prefix_affinity"
    }

    fn anchor_health_gate(&self) -> Option<AnchorHealthGate> {
        Some(AnchorHealthGate {
            min_hit_rate: self.min_hit_rate,
            kv_max: self.owner_kv_max,
        })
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
        let min_pending = candidates
            .iter()
            .filter_map(|c| c.stats.map(|s| s.pending_requests))
            .min()
            .unwrap_or(0);
        let owner = candidates
            .iter()
            .max_by_key(|c| rendezvous_score(seed, c.endpoint.replica_id))?;
        let owner_pending = owner.stats.map(|s| s.pending_requests).unwrap_or(0);
        let owner_warm = self.owner_is_warm(owner.stats);
        if owner_warm && owner_pending <= min_pending.saturating_add(self.owner_load_slack) {
            return Some(owner.endpoint);
        }
        let chosen = candidates
            .iter()
            .filter(|c| self.owner_is_warm(c.stats))
            .min_by_key(|c| (load_score(c), c.endpoint.replica_id))
            .map(|c| c.endpoint)
            .or_else(|| LeastPending.select(candidates, None));
        // Count only real departures: when every replica is cold the fallback can
        // still land back on the owner, which is not a spillover.
        if let Some(c) = chosen {
            if self.counts_as_cold_spillover(owner, c) {
                PREFIX_COLD_SPILLOVER_TOTAL.fetch_add(1, Ordering::Relaxed);
            }
        }
        chosen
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
        other => Err(format!(
            "unknown routing strategy '{other}'; supported: round_robin, least_pending, p2c, prefix_affinity"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use common::{EndpointKind, EndpointStatus, ReplicaRole};

    fn endpoint(replica_id: u32) -> EndpointInfo {
        EndpointInfo {
            model_uid: "qwen".into(),
            replica_id,
            plan_version: 1,
            node_id: format!("node-{replica_id}"),
            endpoint_kind: EndpointKind::NativeHttp,
            api_flavor: "openai".into(),
            status: EndpointStatus::Ready,
            status_detail: None,
            last_heartbeat_ms: 0,
            grpc_target: None,
            base_url: Some(format!("http://127.0.0.1:{}", 8000 + replica_id)),
            engine_type: Some("xengine".into()),
            role: ReplicaRole::Mixed,
        }
    }

    fn stats(
        replica_id: u32,
        pending: u64,
        kv: Option<f64>,
        hit_rate: Option<f64>,
        queries: Option<f64>,
    ) -> EndpointStats {
        EndpointStats {
            model_uid: "qwen".into(),
            replica_id,
            last_updated_ms: 0,
            pending_requests: pending,
            waiting_requests: Some(pending),
            running_requests: Some(0),
            prefix_cache_hit_rate: hit_rate,
            prompt_cache_hit_rate: None,
            kv_cache_usage: kv,
            prefix_cache_queries_total: queries,
            num_preemptions_total: None,
        }
    }

    fn strat() -> PrefixAffinity {
        PrefixAffinity {
            owner_load_slack: 1,
            min_hit_rate: 0.4,
            owner_kv_max: 0.95,
        }
    }

    fn owner_id(seed: u64, ids: &[u32]) -> u32 {
        *ids.iter()
            .max_by_key(|&&id| rendezvous_score(seed, id))
            .unwrap()
    }

    fn candidates<'a>(
        endpoints: &'a [EndpointInfo],
        stats: &'a [EndpointStats],
    ) -> Vec<Candidate<'a>> {
        endpoints
            .iter()
            .zip(stats.iter())
            .map(|(endpoint, stats)| Candidate {
                endpoint,
                stats: Some(stats),
            })
            .collect()
    }

    #[test]
    fn cold_detection_requires_enough_samples_and_trusts_explicit_hit_rate() {
        let few_samples = stats(0, 0, Some(0.1), Some(0.05), Some(4.0));
        assert!(!prefix_cache_is_cold(&few_samples, 0.4, 0.95));

        let enough_samples = stats(0, 0, Some(0.1), Some(0.05), Some(128.0));
        assert!(prefix_cache_is_cold(&enough_samples, 0.4, 0.95));

        let no_counter = stats(0, 0, Some(0.1), Some(0.05), None);
        assert!(prefix_cache_is_cold(&no_counter, 0.4, 0.95));

        let no_hit_rate = stats(0, 0, Some(0.1), None, None);
        assert!(!prefix_cache_is_cold(&no_hit_rate, 0.4, 0.95));

        let full_kv = stats(0, 0, Some(0.99), Some(0.9), Some(128.0));
        assert!(prefix_cache_is_cold(&full_kv, 0.4, 0.95));
    }

    #[test]
    fn cold_owner_spills_to_warm_replica() {
        let seed = 42;
        let ids = [0u32, 1, 2];
        let owner = owner_id(seed, &ids);
        let warm = ids.iter().copied().find(|&id| id != owner).unwrap();

        let endpoints: Vec<_> = ids.iter().map(|&id| endpoint(id)).collect();
        let stats: Vec<_> = ids
            .iter()
            .map(|&id| {
                if id == owner {
                    stats(id, 0, Some(0.2), Some(0.02), Some(256.0))
                } else if id == warm {
                    stats(id, 1, Some(0.2), Some(0.9), Some(256.0))
                } else {
                    stats(id, 5, Some(0.5), Some(0.9), Some(256.0))
                }
            })
            .collect();
        let candidates = candidates(&endpoints, &stats);

        let before = PREFIX_COLD_SPILLOVER_TOTAL.load(Ordering::Relaxed);
        let chosen = strat().select(&candidates, Some(seed)).unwrap();
        assert_eq!(chosen.replica_id, warm);
        assert!(PREFIX_COLD_SPILLOVER_TOTAL.load(Ordering::Relaxed) > before);
    }

    #[test]
    fn warm_owner_keeps_affinity() {
        let seed = 7;
        let ids = [0u32, 1, 2];
        let owner = owner_id(seed, &ids);

        let endpoints: Vec<_> = ids.iter().map(|&id| endpoint(id)).collect();
        let stats: Vec<_> = ids
            .iter()
            .map(|&id| {
                if id == owner {
                    stats(id, 0, Some(0.2), Some(0.9), Some(256.0))
                } else {
                    stats(id, 2, Some(0.3), Some(0.9), Some(256.0))
                }
            })
            .collect();
        let candidates = candidates(&endpoints, &stats);

        let chosen = strat().select(&candidates, Some(seed)).unwrap();
        assert_eq!(chosen.replica_id, owner);
    }

    #[test]
    fn full_kv_owner_spills_to_warm_replica() {
        let seed = 1234;
        let ids = [0u32, 1, 2];
        let owner = owner_id(seed, &ids);
        let warm = ids.iter().copied().find(|&id| id != owner).unwrap();

        let endpoints: Vec<_> = ids.iter().map(|&id| endpoint(id)).collect();
        let stats: Vec<_> = ids
            .iter()
            .map(|&id| {
                if id == owner {
                    stats(id, 0, Some(0.99), Some(0.9), Some(256.0))
                } else if id == warm {
                    stats(id, 1, Some(0.2), Some(0.9), Some(256.0))
                } else {
                    stats(id, 6, Some(0.4), Some(0.9), Some(256.0))
                }
            })
            .collect();
        let candidates = candidates(&endpoints, &stats);

        let chosen = strat().select(&candidates, Some(seed)).unwrap();
        assert_eq!(chosen.replica_id, warm);
    }

    #[test]
    fn congested_warm_owner_prefers_warm_replica_over_cold_least_loaded() {
        // The spillover path used to delegate to `LeastPending`, which would have
        // picked the idle but cold replica. Affinity is only worth keeping if the
        // replica we move to can actually serve a warm prefix.
        let seed = 314;
        let ids = [0u32, 1, 2];
        let owner = owner_id(seed, &ids);
        let others: Vec<u32> = ids.iter().copied().filter(|&id| id != owner).collect();
        let cold_idle = others[0];
        let warm_busy = others[1];

        let endpoints: Vec<_> = ids.iter().map(|&id| endpoint(id)).collect();
        let stats: Vec<_> = ids
            .iter()
            .map(|&id| {
                if id == owner {
                    stats(id, 8, Some(0.2), Some(0.9), Some(256.0))
                } else if id == cold_idle {
                    stats(id, 0, Some(0.2), Some(0.01), Some(256.0))
                } else {
                    stats(id, 3, Some(0.2), Some(0.9), Some(256.0))
                }
            })
            .collect();
        let candidates = candidates(&endpoints, &stats);

        let chosen = strat().select(&candidates, Some(seed)).unwrap();
        assert_eq!(chosen.replica_id, warm_busy);
    }

    #[test]
    fn all_cold_falls_back_to_least_pending() {
        let seed = 99;
        let ids = [0u32, 1, 2];

        let endpoints: Vec<_> = ids.iter().map(|&id| endpoint(id)).collect();
        let stats: Vec<_> = ids
            .iter()
            .map(|&id| {
                let pending = match id {
                    0 => 3,
                    1 => 1,
                    _ => 2,
                };
                stats(id, pending, Some(0.2), Some(0.01), Some(256.0))
            })
            .collect();
        let candidates = candidates(&endpoints, &stats);

        let chosen = strat().select(&candidates, Some(seed)).unwrap();
        assert_eq!(chosen.replica_id, 1);
    }

    #[test]
    fn cold_owner_with_no_warm_alternative_is_not_counted_as_spillover() {
        let seed = 2024;
        let ids = [0u32, 1, 2];
        let owner = owner_id(seed, &ids);

        let endpoints: Vec<_> = ids.iter().map(|&id| endpoint(id)).collect();
        let stats: Vec<_> = ids
            .iter()
            .map(|&id| {
                // Every replica is cold; the owner also happens to be the least loaded,
                // so the all-cold fallback lands back on it.
                let pending = if id == owner { 0 } else { 9 };
                stats(id, pending, Some(0.2), Some(0.01), Some(256.0))
            })
            .collect();
        let candidates = candidates(&endpoints, &stats);
        let owner_cand = candidates
            .iter()
            .find(|c| c.endpoint.replica_id == owner)
            .unwrap();
        let strat = strat();

        let chosen = strat.select(&candidates, Some(seed)).unwrap();
        assert_eq!(chosen.replica_id, owner);
        assert!(!strat.counts_as_cold_spillover(owner_cand, chosen));
    }

    #[test]
    fn missing_stats_preserves_owner_choice() {
        let seed = 55;
        let ids = [0u32, 1, 2];
        let owner = owner_id(seed, &ids);

        let endpoints: Vec<_> = ids.iter().map(|&id| endpoint(id)).collect();
        let candidates: Vec<Candidate<'_>> = endpoints
            .iter()
            .map(|endpoint| Candidate {
                endpoint,
                stats: None,
            })
            .collect();

        let chosen = strat().select(&candidates, Some(seed)).unwrap();
        assert_eq!(chosen.replica_id, owner);
    }

    #[test]
    fn missing_prefix_seed_falls_back_to_least_pending() {
        let ids = [0u32, 1, 2];
        let endpoints: Vec<_> = ids.iter().map(|&id| endpoint(id)).collect();
        let stats: Vec<_> = ids
            .iter()
            .map(|&id| stats(id, if id == 2 { 0 } else { 4 }, Some(0.2), None, None))
            .collect();
        let candidates = candidates(&endpoints, &stats);

        let chosen = strat().select(&candidates, None).unwrap();
        assert_eq!(chosen.replica_id, 2);
    }
}
