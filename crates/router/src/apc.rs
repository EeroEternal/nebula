//! Windowed Automatic Prefix Caching (APC) health tracking.
//!
//! XEngine only exports *cumulative* counters (`prefix_cache_queries_total` and
//! `prefix_cache_hits_total`, both counted in prompt tokens). Routing on the
//! lifetime ratio `hits / queries` has two problems:
//!
//! 1. **Lag.** After a replica has served millions of tokens at a high hit rate,
//!    losing its cached prefixes barely moves the lifetime average, so a cold
//!    replica keeps looking warm for a very long time.
//! 2. **Dilution.** A replica whose traffic mixes hot multi-turn conversations
//!    with unique single-turn prompts can sit at a permanently low lifetime hit
//!    rate even though its cache works perfectly.
//!
//! This module therefore differences consecutive scrapes to get a per-window hit
//! rate, and compares that window against **the replica's own demonstrated
//! baseline** rather than only against an absolute threshold. A replica that has
//! never shown a high hit rate is not punished for it; a replica that suddenly
//! drops far below what it used to achieve is treated as cold.

use std::collections::HashSet;

use common::EndpointStats;
use dashmap::DashMap;

use crate::strategy::env_f64;

/// Fraction of its own baseline below which a replica is considered to have lost
/// its cache, before the absolute ceiling is applied.
const DEFAULT_BASELINE_RATIO: f64 = 0.5;
/// Absolute ceiling for the cold threshold: even a replica with a very high
/// baseline is allowed to degrade only down to this hit rate.
const DEFAULT_MIN_HIT_RATE: f64 = 0.4;
/// Prompt tokens that must be queried inside one scrape window before the
/// window's hit rate is considered evidence. Small windows are pure noise.
const DEFAULT_MIN_WINDOW_QUERIES: f64 = 1024.0;
/// How fast a healthy baseline follows warm windows. Cold windows never move the
/// baseline, so a degraded replica cannot quietly re-define itself as healthy.
const BASELINE_ALPHA: f64 = 0.3;

/// Latest APC assessment for one replica. `Default` means "no evidence", which
/// must never be read as "cold".
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ApcHealth {
    /// Token-weighted hit rate over the most recent usable scrape window.
    pub window_hit_rate: Option<f64>,
    /// Prompt tokens queried in that window.
    pub window_queries: Option<f64>,
    /// The replica's own demonstrated healthy hit rate.
    pub baseline_hit_rate: Option<f64>,
    /// Verdict computed when the window was ingested.
    pub cold: bool,
}

#[derive(Debug, Clone, Copy)]
struct ReplicaApc {
    last_queries: f64,
    last_hits: f64,
    baseline_hit_rate: Option<f64>,
    health: ApcHealth,
}

/// Cold when the windowed hit rate dropped below `min(baseline * ratio, cap)`.
///
/// The relative term keeps low-reuse workloads from being permanently condemned;
/// the absolute cap stops a historically excellent replica from being forgiven
/// for degrading into a clearly bad state.
fn cold_verdict(window: f64, baseline: f64, min_hit_rate: f64, baseline_ratio: f64) -> bool {
    window < (baseline * baseline_ratio).min(min_hit_rate)
}

/// Per-replica APC window state, fed by `/stats/` updates.
pub struct ApcTracker {
    replicas: DashMap<(String, u32), ReplicaApc>,
    min_hit_rate: f64,
    baseline_ratio: f64,
    min_window_queries: f64,
}

impl Default for ApcTracker {
    fn default() -> Self {
        Self::from_env()
    }
}

impl ApcTracker {
    pub fn from_env() -> Self {
        Self {
            replicas: DashMap::new(),
            min_hit_rate: env_f64("NEBULA_PREFIX_MIN_HIT_RATE", DEFAULT_MIN_HIT_RATE),
            baseline_ratio: env_f64("NEBULA_PREFIX_BASELINE_RATIO", DEFAULT_BASELINE_RATIO),
            min_window_queries: env_f64(
                "NEBULA_PREFIX_MIN_WINDOW_QUERIES",
                DEFAULT_MIN_WINDOW_QUERIES,
            ),
        }
    }

    #[cfg(test)]
    fn with_config(min_hit_rate: f64, baseline_ratio: f64, min_window_queries: f64) -> Self {
        Self {
            replicas: DashMap::new(),
            min_hit_rate,
            baseline_ratio,
            min_window_queries,
        }
    }

    pub fn health(&self, model_uid: &str, replica_id: u32) -> ApcHealth {
        self.replicas
            .get(&(model_uid.to_string(), replica_id))
            .map(|r| r.health)
            .unwrap_or_default()
    }

    pub fn remove(&self, model_uid: &str, replica_id: u32) {
        self.replicas.remove(&(model_uid.to_string(), replica_id));
    }

    /// Drop replicas absent from a full stats snapshot. Otherwise a later replica
    /// with the same ID could be differenced against a previous engine instance.
    pub fn retain(&self, keep: &HashSet<(String, u32)>) {
        self.replicas.retain(|key, _| keep.contains(key));
    }

    /// Deterministic `(model_uid, replica_id, health)` view for `/metrics`.
    pub fn snapshot(&self) -> Vec<(String, u32, ApcHealth)> {
        let mut out: Vec<_> = self
            .replicas
            .iter()
            .map(|entry| (entry.key().0.clone(), entry.key().1, entry.value().health))
            .collect();
        out.sort_by(|a, b| (&a.0, a.1).cmp(&(&b.0, b.1)));
        out
    }

    /// Ingest one scrape. Missing or invalid counters invalidate all previous APC
    /// evidence: routing must not keep using a verdict that has no data support.
    pub fn observe(&self, stats: &EndpointStats) {
        let key = (stats.model_uid.clone(), stats.replica_id);
        let (Some(queries), Some(hits)) = (
            stats.prefix_cache_queries_total,
            stats.prefix_cache_hits_total,
        ) else {
            self.replicas.remove(&key);
            return;
        };
        if !queries.is_finite() || !hits.is_finite() {
            self.replicas.remove(&key);
            return;
        }
        let baseline_of = |window: f64, previous: Option<f64>| previous.unwrap_or(window);

        match self.replicas.entry(key) {
            dashmap::mapref::entry::Entry::Vacant(slot) => {
                // First scrape only establishes the reference point for the next one.
                slot.insert(ReplicaApc {
                    last_queries: queries,
                    last_hits: hits,
                    baseline_hit_rate: None,
                    health: ApcHealth::default(),
                });
            }
            dashmap::mapref::entry::Entry::Occupied(mut slot) => {
                let previous = *slot.get();
                if queries < previous.last_queries || hits < previous.last_hits {
                    // Counters moved backwards: the engine restarted, so the old
                    // baseline describes a cache that no longer exists.
                    slot.insert(ReplicaApc {
                        last_queries: queries,
                        last_hits: hits,
                        baseline_hit_rate: None,
                        health: ApcHealth::default(),
                    });
                    return;
                }

                let window_queries = queries - previous.last_queries;
                let window_hits = hits - previous.last_hits;
                let mut next = ReplicaApc {
                    last_queries: queries,
                    last_hits: hits,
                    ..previous
                };
                if window_queries < self.min_window_queries {
                    // Too little new traffic to judge. Keep the baseline, but drop the
                    // verdict so an idle replica is not pinned as cold forever.
                    next.health = ApcHealth {
                        window_hit_rate: None,
                        window_queries: Some(window_queries),
                        baseline_hit_rate: previous.baseline_hit_rate,
                        cold: false,
                    };
                } else {
                    let window = (window_hits / window_queries).clamp(0.0, 1.0);
                    let baseline = baseline_of(window, previous.baseline_hit_rate);
                    // Without a baseline there is nothing to compare against yet.
                    let cold = previous.baseline_hit_rate.is_some()
                        && cold_verdict(window, baseline, self.min_hit_rate, self.baseline_ratio);
                    next.baseline_hit_rate = Some(if cold {
                        baseline
                    } else {
                        baseline + (window - baseline) * BASELINE_ALPHA
                    });
                    next.health = ApcHealth {
                        window_hit_rate: Some(window),
                        window_queries: Some(window_queries),
                        baseline_hit_rate: Some(baseline),
                        cold,
                    };
                }
                slot.insert(next);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tracker() -> ApcTracker {
        ApcTracker::with_config(0.4, 0.5, 1024.0)
    }

    fn stats(replica_id: u32, queries: f64, hits: f64) -> EndpointStats {
        EndpointStats {
            model_uid: "qwen".into(),
            replica_id,
            prefix_cache_queries_total: Some(queries),
            prefix_cache_hits_total: Some(hits),
            ..Default::default()
        }
    }

    #[test]
    fn first_scrape_only_establishes_a_reference_point() {
        let tracker = tracker();
        tracker.observe(&stats(0, 100_000.0, 90_000.0));
        let health = tracker.health("qwen", 0);
        assert_eq!(health, ApcHealth::default());
        assert!(!health.cold);
    }

    #[test]
    fn window_hit_rate_uses_deltas_not_lifetime_average() {
        let tracker = tracker();
        // Lifetime average is 90%, but the new window is entirely uncached.
        tracker.observe(&stats(0, 100_000.0, 90_000.0));
        tracker.observe(&stats(0, 108_192.0, 98_192.0));
        let warm = tracker.health("qwen", 0);
        assert_eq!(warm.window_hit_rate, Some(1.0));
        assert!(!warm.cold);

        tracker.observe(&stats(0, 112_384.0, 98_192.0));
        let cold = tracker.health("qwen", 0);
        assert_eq!(cold.window_hit_rate, Some(0.0));
        assert!(cold.cold, "a 0% window must be cold despite a warm history");
    }

    #[test]
    fn thin_window_is_not_used_as_evidence() {
        let tracker = tracker();
        tracker.observe(&stats(0, 100_000.0, 90_000.0));
        tracker.observe(&stats(0, 108_192.0, 98_192.0));
        tracker.observe(&stats(0, 108_292.0, 98_192.0));
        let health = tracker.health("qwen", 0);
        assert_eq!(health.window_queries, Some(100.0));
        assert_eq!(health.window_hit_rate, None);
        assert!(!health.cold);
        // The baseline survives a thin window.
        assert!(health.baseline_hit_rate.is_some());
    }

    #[test]
    fn low_reuse_replica_is_not_permanently_cold() {
        // The dilution case: this replica legitimately lives at ~18% hits.
        let tracker = tracker();
        tracker.observe(&stats(0, 0.0, 0.0));
        for round in 1..=6 {
            let q = 4096.0 * round as f64;
            tracker.observe(&stats(0, q, q * 0.18));
            assert!(
                !tracker.health("qwen", 0).cold,
                "steady low-reuse traffic must not be condemned at round {round}"
            );
        }
        // A real collapse relative to its own baseline is still detected.
        tracker.observe(&stats(0, 4096.0 * 7.0, 4096.0 * 6.0 * 0.18));
        assert!(tracker.health("qwen", 0).cold);
    }

    #[test]
    fn counter_reset_clears_the_baseline() {
        let tracker = tracker();
        tracker.observe(&stats(0, 100_000.0, 90_000.0));
        tracker.observe(&stats(0, 108_192.0, 98_192.0));
        assert!(tracker.health("qwen", 0).baseline_hit_rate.is_some());

        tracker.observe(&stats(0, 0.0, 0.0));
        assert_eq!(tracker.health("qwen", 0), ApcHealth::default());
    }

    #[test]
    fn baseline_does_not_decay_while_the_replica_is_cold() {
        let tracker = tracker();
        tracker.observe(&stats(0, 0.0, 0.0));
        tracker.observe(&stats(0, 4096.0, 3686.0));
        let baseline = tracker.health("qwen", 0).baseline_hit_rate.unwrap();
        assert!(baseline > 0.8);

        for round in 2..=8 {
            tracker.observe(&stats(0, 4096.0 * round as f64, 3686.0));
            assert!(tracker.health("qwen", 0).cold);
            assert_eq!(
                tracker.health("qwen", 0).baseline_hit_rate.unwrap(),
                baseline,
                "cold windows must not teach the replica a lower baseline"
            );
        }
    }

    #[test]
    fn missing_or_invalid_counters_clear_a_previous_verdict() {
        let tracker = tracker();
        for replica_id in 0..2 {
            tracker.observe(&stats(replica_id, 0.0, 0.0));
            tracker.observe(&stats(replica_id, 4096.0, 3686.0));
            tracker.observe(&stats(replica_id, 8192.0, 3686.0));
            assert!(tracker.health("qwen", replica_id).cold);
        }

        tracker.observe(&EndpointStats {
            model_uid: "qwen".into(),
            replica_id: 0,
            ..Default::default()
        });
        let mut invalid = stats(1, f64::NAN, 3686.0);
        invalid.prefix_cache_hits_total = Some(3686.0);
        tracker.observe(&invalid);

        assert_eq!(tracker.health("qwen", 0), ApcHealth::default());
        assert_eq!(tracker.health("qwen", 1), ApcHealth::default());
        assert!(tracker.snapshot().is_empty());
    }

    #[test]
    fn full_snapshot_retention_drops_removed_replicas() {
        let tracker = tracker();
        tracker.observe(&stats(0, 100_000.0, 90_000.0));
        tracker.observe(&stats(1, 100_000.0, 90_000.0));
        let keep = HashSet::from([("qwen".to_string(), 1)]);
        tracker.retain(&keep);
        assert_eq!(tracker.health("qwen", 0), ApcHealth::default());
        assert!(tracker.snapshot().iter().all(|(_, id, _)| *id == 1));
    }

    #[test]
    fn cold_verdict_combines_relative_and_absolute_bounds() {
        // High baseline: the absolute cap dominates.
        assert!(cold_verdict(0.39, 0.9, 0.4, 0.5));
        assert!(!cold_verdict(0.41, 0.9, 0.4, 0.5));
        // Low baseline: the relative term dominates and is far more forgiving.
        assert!(!cold_verdict(0.18, 0.18, 0.4, 0.5));
        assert!(cold_verdict(0.02, 0.18, 0.4, 0.5));
    }
}
