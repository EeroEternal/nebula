use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use common::{EndpointInfo, EndpointStats};

static P2C_COUNTER: AtomicU64 = AtomicU64::new(1);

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
/// whenever the owner is significantly more congested than the cluster minimum.
pub struct PrefixAffinity {
    owner_load_slack: u64,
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
        let min_pending = candidates
            .iter()
            .filter_map(|c| c.stats.map(|s| s.pending_requests))
            .min()
            .unwrap_or(0);
        let owner = candidates
            .iter()
            .max_by_key(|c| rendezvous_score(seed, c.endpoint.replica_id))?;
        let owner_pending = owner.stats.map(|s| s.pending_requests).unwrap_or(0);
        if owner_pending <= min_pending.saturating_add(self.owner_load_slack) {
            Some(owner.endpoint)
        } else {
            LeastPending.select(candidates, None)
        }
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
