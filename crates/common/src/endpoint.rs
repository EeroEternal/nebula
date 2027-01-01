use serde::{Deserialize, Serialize};

pub const ATTACHED_XENGINE_NODE: &str = "nebula-up-xengine";

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum EndpointKind {
    GrpcShim,
    NativeHttp,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum EndpointStatus {
    Starting,
    Ready,
    Unhealthy,
    Draining,
    /// Recovery budget exhausted; waiting for human / scheduler intervention.
    Failed,
}

/// Tiered endpoint health lifecycle state.
///
/// Coexists additively with the coarse `EndpointStatus` field for backward
/// compatibility with existing control-plane and OpenAPI consumers.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum EndpointLifecycleState {
    Starting,
    Loading,
    Warming,
    Validating,
    Ready,
    Degraded,
    Draining,
    Faulted,
}

impl EndpointLifecycleState {
    /// Whether this endpoint may accept production inference traffic.
    ///
    /// `Ready` accepts full production traffic; `Degraded` accepts restricted /
    /// deprioritized traffic (prefer healthy `Ready` replicas first); all other
    /// lifecycle states do not accept production traffic.
    #[inline]
    pub const fn accepts_production_traffic(self) -> bool {
        matches!(self, Self::Ready | Self::Degraded)
    }

    /// Whether this endpoint should be deprioritized behind healthy `Ready` replicas.
    #[inline]
    pub const fn is_deprioritized(self) -> bool {
        matches!(self, Self::Degraded)
    }

    /// Coarse backward-compatible `EndpointStatus` projection.
    #[inline]
    pub const fn to_endpoint_status(self) -> EndpointStatus {
        match self {
            Self::Starting | Self::Loading | Self::Warming | Self::Validating => {
                EndpointStatus::Starting
            }
            Self::Ready | Self::Degraded => EndpointStatus::Ready,
            Self::Draining => EndpointStatus::Draining,
            Self::Faulted => EndpointStatus::Failed,
        }
    }

    /// Default lifecycle state derived from a coarse legacy `EndpointStatus`.
    #[inline]
    pub const fn from_endpoint_status(status: EndpointStatus) -> Self {
        match status {
            EndpointStatus::Starting => Self::Starting,
            EndpointStatus::Ready => Self::Ready,
            EndpointStatus::Unhealthy => Self::Faulted,
            EndpointStatus::Draining => Self::Draining,
            EndpointStatus::Failed => Self::Faulted,
        }
    }

    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Loading => "loading",
            Self::Warming => "warming",
            Self::Validating => "validating",
            Self::Ready => "ready",
            Self::Degraded => "degraded",
            Self::Draining => "draining",
            Self::Faulted => "faulted",
        }
    }
}

/// Explicit observation quality for replica load metrics.
///
/// Prevents missing or stale telemetry from being silently treated as zero load.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum LoadObservation {
    /// Both waiting and running request gauges were freshly observed.
    Fresh,
    /// Only a subset of load gauges was observed (e.g., waiting without running).
    Partial,
    /// Load gauges were observed previously but exceeded the freshness window.
    Stale,
    /// No trustworthy load observation is available (absent metrics or no scrape).
    #[default]
    Unknown,
}

impl LoadObservation {
    /// Preference rank for routing comparisons: `Fresh (0) < Partial (1) < Stale (2) < Unknown (3)`.
    #[inline]
    pub const fn preference_rank(self) -> u8 {
        match self {
            Self::Fresh => 0,
            Self::Partial => 1,
            Self::Stale => 2,
            Self::Unknown => 3,
        }
    }

    /// True when load values are trustworthy for load-aware decisions (`Fresh` or `Partial`).
    #[inline]
    pub const fn is_trustworthy(self) -> bool {
        matches!(self, Self::Fresh | Self::Partial)
    }

    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Fresh => "fresh",
            Self::Partial => "partial",
            Self::Stale => "stale",
            Self::Unknown => "unknown",
        }
    }
}

/// Extended XEngine workload snapshot scraped from `/metrics` when exposed.
///
/// Every field is optional so older XEngine builds remain fully backward-compatible.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct WorkloadSnapshot {
    /// Unscheduled prefill tokens queued in XEngine (`queued_prefill_tokens`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queued_prefill_tokens: Option<u64>,

    /// Queued decode KV tokens waiting for scheduling (`queued_decode_kv_tokens`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queued_decode_kv_tokens: Option<u64>,

    /// Currently scheduled decode KV tokens in the active batch (`scheduled_decode_kv_tokens`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheduled_decode_kv_tokens: Option<u64>,

    /// Explicit idle indicator exposed by XEngine (`engine_idle`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_idle: Option<bool>,

    /// Cumulative engine busy time in seconds (`engine_busy_seconds_total`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_busy_seconds_total: Option<f64>,

    /// Cumulative engine idle time in seconds (`engine_idle_seconds_total`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_idle_seconds_total: Option<f64>,

    /// Cumulative engine draining time in seconds (`engine_draining_seconds_total`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_draining_seconds_total: Option<f64>,

    /// Cumulative Triton recompilation count (`triton_recompilations`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub triton_recompilations: Option<u64>,

    /// Canonical tokenizer/chat-template render fingerprint (`render_fingerprint`, e.g. `rf1:...`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub render_fingerprint: Option<String>,

    /// Quarantined KV ledger pages (`kv_ledger_pages{state="quarantined"}`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kv_ledger_quarantined_pages: Option<u64>,

    /// Total main KV pool pages (`xengine:kv_pages_capacity`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kv_pages_capacity: Option<u64>,

    /// Immediately free main KV pages (`xengine:kv_pages_free`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kv_pages_free: Option<u64>,

    /// Unpinned APC pages eligible for eviction (`xengine:kv_pages_evictable`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kv_pages_evictable: Option<u64>,

    /// Outstanding main KV page reservations (`xengine:kv_pages_reserved`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kv_pages_reserved: Option<u64>,

    /// HBM pages reserved for DRAM reloads (`xengine:kv_loading_area_pages`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kv_loading_area_pages: Option<u64>,

    /// Cold token budget from main KV pages (`xengine:kv_allocatable_tokens`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kv_allocatable_tokens: Option<u64>,

    /// Configured separate sliding-window KV pages (`xengine:swa_pages_capacity`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub swa_pages_capacity: Option<u64>,

    /// Total sequence slots (`xengine:sequence_slots_capacity`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sequence_slots_capacity: Option<u64>,

    /// Currently unleased sequence slots (`xengine:sequence_slots_free`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sequence_slots_free: Option<u64>,

    /// Total local DRAM KV blocks (`xengine:dram_kv_blocks_capacity`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dram_kv_blocks_capacity: Option<u64>,

    /// Immediately free local DRAM KV blocks (`xengine:dram_kv_blocks_free`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dram_kv_blocks_free: Option<u64>,

    /// Indexed local DRAM prefix blocks (`xengine:dram_kv_blocks_occupied`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dram_kv_blocks_occupied: Option<u64>,

    /// Cumulative prefix restore transfer errors across DRAM and Shared L2 (`xengine:kv_restore_errors_total`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kv_restore_errors_total: Option<u64>,
}

impl WorkloadSnapshot {
    pub fn is_empty(&self) -> bool {
        self.queued_prefill_tokens.is_none()
            && self.queued_decode_kv_tokens.is_none()
            && self.scheduled_decode_kv_tokens.is_none()
            && self.engine_idle.is_none()
            && self.engine_busy_seconds_total.is_none()
            && self.engine_idle_seconds_total.is_none()
            && self.engine_draining_seconds_total.is_none()
            && self.triton_recompilations.is_none()
            && self.render_fingerprint.is_none()
            && self.kv_ledger_quarantined_pages.is_none()
            && self.kv_pages_capacity.is_none()
            && self.kv_pages_free.is_none()
            && self.kv_pages_evictable.is_none()
            && self.kv_pages_reserved.is_none()
            && self.kv_loading_area_pages.is_none()
            && self.kv_allocatable_tokens.is_none()
            && self.swa_pages_capacity.is_none()
            && self.sequence_slots_capacity.is_none()
            && self.sequence_slots_free.is_none()
            && self.dram_kv_blocks_capacity.is_none()
            && self.dram_kv_blocks_free.is_none()
            && self.dram_kv_blocks_occupied.is_none()
            && self.kv_restore_errors_total.is_none()
    }

    /// True when the replica explicitly reports zero free sequence slots.
    pub fn is_slot_exhausted(&self) -> bool {
        self.sequence_slots_free == Some(0)
    }

    /// Shadow admission estimate: whether this replica reports enough immediate
    /// sequence-slot and allocatable-token headroom for `estimated_tokens`.
    ///
    /// Returns `None` when the replica does not expose M3a capacity gauges.
    pub fn has_immediate_admission_capacity(&self, estimated_tokens: u64) -> Option<bool> {
        if self.sequence_slots_free.is_none() && self.kv_allocatable_tokens.is_none() {
            return None;
        }
        if self.sequence_slots_free == Some(0) {
            return Some(false);
        }
        if let Some(alloc_tokens) = self.kv_allocatable_tokens {
            if alloc_tokens < estimated_tokens {
                return Some(false);
            }
        }
        Some(true)
    }

    /// Total decode KV token pressure (scheduled + queued when present).
    pub fn decode_kv_tokens(&self) -> Option<u64> {
        match (
            self.scheduled_decode_kv_tokens,
            self.queued_decode_kv_tokens,
        ) {
            (Some(sched), Some(queued)) => Some(sched.saturating_add(queued)),
            (Some(sched), None) => Some(sched),
            (None, Some(queued)) => Some(queued),
            (None, None) => None,
        }
    }

    /// True if any health degradation signal (Triton recompilations or quarantined KV pages) is active.
    pub fn has_degradation_signal(&self) -> bool {
        self.triton_recompilations.is_some_and(|n| n > 0)
            || self.kv_ledger_quarantined_pages.is_some_and(|n| n > 0)
    }

    /// Human-readable degradation reasons when `has_degradation_signal()` is true.
    pub fn degradation_reasons(&self) -> Vec<String> {
        let mut reasons = Vec::new();
        if let Some(n) = self.triton_recompilations.filter(|&n| n > 0) {
            reasons.push(format!("triton_recompilations={n}"));
        }
        if let Some(n) = self.kv_ledger_quarantined_pages.filter(|&n| n > 0) {
            reasons.push(format!("kv_ledger_quarantined_pages={n}"));
        }
        reasons
    }
}

fn default_endpoint_kind() -> EndpointKind {
    EndpointKind::NativeHttp
}

fn default_api_flavor() -> String {
    "openai".to_string()
}

use crate::model_deployment::ReplicaRole;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EndpointInfo {
    pub model_uid: String,
    pub replica_id: u32,
    #[serde(default)]
    pub plan_version: u64,
    #[serde(default)]
    pub node_id: String,

    #[serde(default = "default_endpoint_kind")]
    pub endpoint_kind: EndpointKind,
    #[serde(default = "default_api_flavor")]
    pub api_flavor: String,

    pub status: EndpointStatus,
    #[serde(default)]
    pub last_heartbeat_ms: u64,

    /// Human-readable detail when status is unhealthy/failed/degraded (OOM, exit code, etc.).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_detail: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grpc_target: Option<String>,
    pub base_url: Option<String>,

    /// Underlying engine type if known (e.g. "xengine").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_type: Option<String>,

    /// Role for pd_split routing (pool.md §pd_split v1.1). Written by the
    /// execution plane at registration from the replica_spec's role.
    #[serde(default)]
    pub role: ReplicaRole,

    /// Optional tiered lifecycle state. Falls back to `EndpointLifecycleState::from_endpoint_status(status)`
    /// when omitted by older producers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifecycle_state: Option<EndpointLifecycleState>,

    /// Canonical render fingerprint (`rf1:...`) advertised by the replica when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub render_fingerprint: Option<String>,
}

impl EndpointInfo {
    /// Resolved tiered lifecycle state (falls back to coarse `status` when unset).
    #[inline]
    pub fn effective_lifecycle_state(&self) -> EndpointLifecycleState {
        self.lifecycle_state
            .unwrap_or_else(|| EndpointLifecycleState::from_endpoint_status(self.status))
    }

    /// True when this endpoint accepts production inference traffic (`Ready` or `Degraded`).
    #[inline]
    pub fn accepts_production_traffic(&self) -> bool {
        self.effective_lifecycle_state()
            .accepts_production_traffic()
    }

    /// True when this endpoint is `Degraded` (restricted/deprioritized).
    #[inline]
    pub fn is_degraded(&self) -> bool {
        self.effective_lifecycle_state().is_deprioritized()
    }
}

/// Real-time control-plane stats for a replica.
///
/// `None` on optional metric fields means the value is unavailable
/// (unsupported by the engine version, scrape miss, or unknown) — never treat
/// absence as zero.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct EndpointStats {
    pub model_uid: String,
    pub replica_id: u32,
    pub last_updated_ms: u64,

    /// Observed pending requests (`waiting + running`). `None` when neither gauge was observed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_requests: Option<u64>,

    /// Explicit observation quality of the load metrics in this snapshot.
    #[serde(default)]
    pub load_observation: LoadObservation,

    /// Queued (unscheduled / Head-of-Line blocked) requests scraped from
    /// `num_requests_waiting` when exposed by the engine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_requests: Option<u64>,

    /// Actively executing requests in the continuous batch scraped from
    /// `num_requests_running` when exposed by the engine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub running_requests: Option<u64>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub prefix_cache_hit_rate: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_cache_hit_rate: Option<f64>,

    /// KV / cache occupancy ratio in `[0.0, 1.0]`.
    ///
    /// Replaces the legacy `kv_cache_used_bytes` / `kv_cache_free_bytes` fields,
    /// which stored a permille scale falsely labeled as bytes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kv_cache_usage: Option<f64>,

    /// Cumulative prefix-cache query count scraped from `prefix_cache_queries_total`
    /// when exposed by the engine (`None` when the engine does not expose the counter).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix_cache_queries_total: Option<f64>,

    /// Cumulative request preemptions / retractions scraped from `num_preemptions_total`
    /// when exposed by the engine (`None` when not exposed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub num_preemptions_total: Option<u64>,

    /// Extended XEngine workload snapshot when exposed by newer XEngine builds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workload: Option<WorkloadSnapshot>,
}

#[derive(Debug, Deserialize)]
struct EndpointStatsDe {
    model_uid: String,
    replica_id: u32,
    last_updated_ms: u64,
    #[serde(default)]
    pending_requests: Option<u64>,
    #[serde(default)]
    load_observation: Option<LoadObservation>,
    #[serde(default)]
    waiting_requests: Option<u64>,
    #[serde(default)]
    running_requests: Option<u64>,
    #[serde(default)]
    prefix_cache_hit_rate: Option<f64>,
    #[serde(default)]
    prompt_cache_hit_rate: Option<f64>,
    #[serde(default)]
    kv_cache_usage: Option<f64>,
    #[serde(default)]
    prefix_cache_queries_total: Option<f64>,
    #[serde(default)]
    num_preemptions_total: Option<u64>,
    #[serde(default)]
    workload: Option<WorkloadSnapshot>,
    /// Legacy permille-as-bytes fields; accepted on read only.
    #[serde(default)]
    kv_cache_used_bytes: Option<u64>,
    #[serde(default)]
    kv_cache_free_bytes: Option<u64>,
}

impl From<EndpointStatsDe> for EndpointStats {
    fn from(d: EndpointStatsDe) -> Self {
        let kv_cache_usage =
            d.kv_cache_usage
                .or_else(|| match (d.kv_cache_used_bytes, d.kv_cache_free_bytes) {
                    (Some(used), Some(free)) => {
                        let total = used.saturating_add(free);
                        if total > 0 {
                            Some(used as f64 / total as f64)
                        } else {
                            None
                        }
                    }
                    _ => None,
                });
        let load_observation = d.load_observation.unwrap_or(
            match (d.waiting_requests, d.running_requests, d.pending_requests) {
                (Some(_), Some(_), _) => LoadObservation::Fresh,
                (Some(_), None, _) | (None, Some(_), _) | (None, None, Some(_)) => {
                    LoadObservation::Partial
                }
                (None, None, None) => LoadObservation::Unknown,
            },
        );
        let pending_requests = match load_observation {
            LoadObservation::Unknown => None,
            _ => d
                .pending_requests
                .or_else(|| match (d.waiting_requests, d.running_requests) {
                    (Some(w), Some(r)) => Some(w.saturating_add(r)),
                    (Some(w), None) => Some(w),
                    (None, Some(r)) => Some(r),
                    (None, None) => None,
                }),
        };
        Self {
            model_uid: d.model_uid,
            replica_id: d.replica_id,
            last_updated_ms: d.last_updated_ms,
            pending_requests,
            load_observation,
            waiting_requests: d.waiting_requests,
            running_requests: d.running_requests,
            prefix_cache_hit_rate: d.prefix_cache_hit_rate,
            prompt_cache_hit_rate: d.prompt_cache_hit_rate,
            kv_cache_usage,
            prefix_cache_queries_total: d.prefix_cache_queries_total,
            num_preemptions_total: d.num_preemptions_total,
            workload: d.workload.filter(|w| !w.is_empty()),
        }
    }
}

impl<'de> Deserialize<'de> for EndpointStats {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        EndpointStatsDe::deserialize(deserializer).map(Into::into)
    }
}

impl EndpointStats {
    pub fn new(model_uid: impl Into<String>, replica_id: u32, last_updated_ms: u64) -> Self {
        Self {
            model_uid: model_uid.into(),
            replica_id,
            last_updated_ms,
            pending_requests: None,
            load_observation: LoadObservation::Unknown,
            waiting_requests: None,
            running_requests: None,
            prefix_cache_hit_rate: None,
            prompt_cache_hit_rate: None,
            kv_cache_usage: None,
            prefix_cache_queries_total: None,
            num_preemptions_total: None,
            workload: None,
        }
    }

    /// Resolve effective load observation quality at `now_ms` given a `max_age_ms` freshness budget.
    pub fn effective_observation(&self, now_ms: u64, max_age_ms: u64) -> LoadObservation {
        let base = if self.load_observation == LoadObservation::Unknown {
            // Preserve explicit Unknown even if timestamp is recent; however if a caller
            // constructed EndpointStats with struct-update `..Default::default()` and
            // populated waiting/running/pending directly, infer accurately.
            match (
                self.waiting_requests,
                self.running_requests,
                self.pending_requests,
            ) {
                (Some(_), Some(_), _) => LoadObservation::Fresh,
                (Some(_), None, _) | (None, Some(_), _) | (None, None, Some(_)) => {
                    LoadObservation::Partial
                }
                (None, None, None) => LoadObservation::Unknown,
            }
        } else {
            self.load_observation
        };
        if base == LoadObservation::Unknown {
            return LoadObservation::Unknown;
        }
        if self.last_updated_ms != 0 && now_ms.saturating_sub(self.last_updated_ms) > max_age_ms {
            return LoadObservation::Stale;
        }
        base
    }

    /// Observed pending count only when load metrics are not `Unknown`.
    pub fn observed_pending(&self) -> Option<u64> {
        if self.load_observation == LoadObservation::Unknown
            && self.waiting_requests.is_none()
            && self.running_requests.is_none()
            && self.pending_requests.is_none()
        {
            return None;
        }
        self.pending_requests
            .or_else(|| match (self.waiting_requests, self.running_requests) {
                (Some(w), Some(r)) => Some(w.saturating_add(r)),
                (Some(w), None) => Some(w),
                (None, Some(r)) => Some(r),
                (None, None) => None,
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deserializes_legacy_kv_permille_as_usage() {
        let json = r#"{
            "model_uid": "m",
            "replica_id": 0,
            "last_updated_ms": 1,
            "pending_requests": 2,
            "kv_cache_used_bytes": 450,
            "kv_cache_free_bytes": 550
        }"#;
        let stats: EndpointStats = serde_json::from_str(json).unwrap();
        assert_eq!(stats.pending_requests, Some(2));
        assert_eq!(stats.load_observation, LoadObservation::Partial);
        assert!((stats.kv_cache_usage.unwrap() - 0.45).abs() < 1e-9);
    }

    #[test]
    fn deserializes_minimal_third_party_endpoint_info() {
        let json = r#"{
            "model_uid": "qwen2.5-7b",
            "replica_id": 0,
            "status": "ready",
            "base_url": "http://10.99.255.102:9997",
            "engine_type": "powerllm"
        }"#;
        let ep: EndpointInfo = serde_json::from_str(json).unwrap();
        assert_eq!(ep.model_uid, "qwen2.5-7b");
        assert_eq!(ep.replica_id, 0);
        assert_eq!(ep.status, EndpointStatus::Ready);
        assert_eq!(
            ep.effective_lifecycle_state(),
            EndpointLifecycleState::Ready
        );
        assert!(ep.accepts_production_traffic());
        assert!(!ep.is_degraded());
        assert_eq!(ep.base_url.as_deref(), Some("http://10.99.255.102:9997"));
        assert_eq!(ep.endpoint_kind, EndpointKind::NativeHttp);
        assert_eq!(ep.api_flavor, "openai");
        assert_eq!(ep.plan_version, 0);
        assert_eq!(ep.node_id, "");
        assert_eq!(ep.engine_type.as_deref(), Some("powerllm"));
    }

    #[test]
    fn lifecycle_state_traffic_and_deprioritization_rules() {
        for (state, accepts, deprioritized) in [
            (EndpointLifecycleState::Starting, false, false),
            (EndpointLifecycleState::Loading, false, false),
            (EndpointLifecycleState::Warming, false, false),
            (EndpointLifecycleState::Validating, false, false),
            (EndpointLifecycleState::Ready, true, false),
            (EndpointLifecycleState::Degraded, true, true),
            (EndpointLifecycleState::Draining, false, false),
            (EndpointLifecycleState::Faulted, false, false),
        ] {
            assert_eq!(state.accepts_production_traffic(), accepts, "{state:?}");
            assert_eq!(state.is_deprioritized(), deprioritized, "{state:?}");
        }
    }

    #[test]
    fn load_observation_preference_order_and_staleness() {
        assert!(
            LoadObservation::Fresh.preference_rank() < LoadObservation::Partial.preference_rank()
        );
        assert!(
            LoadObservation::Partial.preference_rank() < LoadObservation::Stale.preference_rank()
        );
        assert!(
            LoadObservation::Stale.preference_rank() < LoadObservation::Unknown.preference_rank()
        );

        let mut stats = EndpointStats::new("m", 0, 1_000);
        assert_eq!(
            stats.effective_observation(1_500, 15_000),
            LoadObservation::Unknown
        );
        assert_eq!(stats.observed_pending(), None);

        stats.waiting_requests = Some(0);
        stats.running_requests = Some(0);
        stats.pending_requests = Some(0);
        stats.load_observation = LoadObservation::Fresh;
        assert_eq!(
            stats.effective_observation(1_500, 15_000),
            LoadObservation::Fresh
        );
        assert_eq!(
            stats.effective_observation(20_000, 15_000),
            LoadObservation::Stale
        );
    }
}
