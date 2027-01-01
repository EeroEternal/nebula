pub mod args;
pub mod first_byte;
pub mod handlers;
pub mod metrics;
pub mod server;
pub mod sse;
pub mod state;
pub mod strategy;
pub mod sync;

pub use sse::{linear_percentile, sse_error_frame, SseDecodeTracker};
pub use strategy::{
    Candidate, CandidateCostEstimate, RenderFingerprintPolicy, WorkloadAware, WorkloadCostConfig,
    WorkloadShadowDecision,
};

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use common::{EndpointInfo, EndpointStats, ExecutionContext, LoadObservation};
use dashmap::DashMap;

use crate::strategy::{seed_from_bytes, LeastPending, RoutingStrategy};

const DEFAULT_STATS_MAX_AGE_MS: u64 = 15_000;
const DEFAULT_CIRCUIT_FAILURE_THRESHOLD: u32 = 3;
const DEFAULT_CIRCUIT_OPEN_MS: u64 = 15_000;
const DEFAULT_SESSION_TTL_MS: u64 = 300_000;
const DEFAULT_SESSION_SPILLOVER_SLACK: u64 = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteError {
    NoEndpoint,
    Overloaded,
}

#[derive(Debug, Clone, Default)]
struct CircuitState {
    consecutive_failures: u32,
    open_until_ms: u64,
}

#[derive(Debug, Clone)]
struct SessionAnchor {
    replica_id: u32,
    expires_at_ms: u64,
}

/// RAII guard tracking router-local in-flight requests per `(model_uid, replica_id)`.
pub struct InflightGuard {
    router: Arc<Router>,
    model_uid: String,
    replica_id: u32,
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        self.router
            .decrement_inflight(&self.model_uid, self.replica_id);
    }
}

pub struct Router {
    endpoints: DashMap<(String, u32), EndpointInfo>,
    stats: DashMap<(String, u32), EndpointStats>,
    local_inflight: DashMap<(String, u32), AtomicU64>,
    plan_versions: DashMap<String, u64>,
    /// `model_name` -> `model_uid`
    name_to_uid: DashMap<String, String>,
    /// `model_uid` -> `model_name` (exact `--served-model-name` expected by XEngine)
    uid_to_name: DashMap<String, String>,
    circuits: DashMap<(String, u32), CircuitState>,
    sessions: DashMap<String, SessionAnchor>,
    strategy: Box<dyn RoutingStrategy>,

    stats_max_age_ms: u64,
    circuit_failure_threshold: u32,
    circuit_open_ms: u64,
    session_ttl_ms: u64,
    session_spillover_slack: u64,
    shadow_workload_routing: AtomicBool,
    expected_render_fingerprint: RwLock<Option<(String, RenderFingerprintPolicy)>>,

    stale_stats_dropped_total: AtomicU64,
    circuit_skipped_total: AtomicU64,
    circuit_open_total: AtomicU64,
    session_affinity_hit_total: AtomicU64,
    prefix_hint_hit_total: AtomicU64,
    session_affinity_spillover_total: AtomicU64,
    degraded_fallback_total: AtomicU64,
    render_fingerprint_mismatch_total: AtomicU64,
    workload_shadow_diverged_total: AtomicU64,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn env_u64(key: &str, default: u64) -> u64 {
    std::env::var(key)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(default)
}

fn env_bool(key: &str, default: bool) -> bool {
    match std::env::var(key)
        .ok()
        .map(|v| v.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("1" | "true" | "yes" | "on") => true,
        Some("0" | "false" | "no" | "off") => false,
        _ => default,
    }
}

impl Default for Router {
    fn default() -> Self {
        Self::new_inner(Box::new(LeastPending))
    }
}

impl Router {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn with_strategy(strategy: Box<dyn RoutingStrategy>) -> Arc<Self> {
        Arc::new(Self::new_inner(strategy))
    }

    fn new_inner(strategy: Box<dyn RoutingStrategy>) -> Self {
        let shadow_default = strategy.name() != "workload_aware";
        let shadow_workload_routing = env_bool("NEBULA_SHADOW_WORKLOAD_ROUTING", shadow_default);
        let expected_render_fingerprint = std::env::var("NEBULA_EXPECTED_RENDER_FINGERPRINT")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .map(|fp| (fp, RenderFingerprintPolicy::from_env()));
        Self {
            endpoints: DashMap::new(),
            stats: DashMap::new(),
            local_inflight: DashMap::new(),
            plan_versions: DashMap::new(),
            name_to_uid: DashMap::new(),
            uid_to_name: DashMap::new(),
            circuits: DashMap::new(),
            sessions: DashMap::new(),
            strategy,
            stats_max_age_ms: env_u64("NEBULA_ROUTER_STATS_MAX_AGE_MS", DEFAULT_STATS_MAX_AGE_MS),
            circuit_failure_threshold: env_u64(
                "NEBULA_ROUTER_CIRCUIT_FAILURES",
                DEFAULT_CIRCUIT_FAILURE_THRESHOLD as u64,
            ) as u32,
            circuit_open_ms: env_u64("NEBULA_ROUTER_CIRCUIT_OPEN_MS", DEFAULT_CIRCUIT_OPEN_MS),
            session_ttl_ms: env_u64("NEBULA_ROUTER_SESSION_TTL_MS", DEFAULT_SESSION_TTL_MS),
            session_spillover_slack: env_u64(
                "NEBULA_ROUTER_SESSION_SPILLOVER_SLACK",
                DEFAULT_SESSION_SPILLOVER_SLACK,
            ),
            shadow_workload_routing: AtomicBool::new(shadow_workload_routing),
            expected_render_fingerprint: RwLock::new(expected_render_fingerprint),
            stale_stats_dropped_total: AtomicU64::new(0),
            circuit_skipped_total: AtomicU64::new(0),
            circuit_open_total: AtomicU64::new(0),
            session_affinity_hit_total: AtomicU64::new(0),
            prefix_hint_hit_total: AtomicU64::new(0),
            session_affinity_spillover_total: AtomicU64::new(0),
            degraded_fallback_total: AtomicU64::new(0),
            render_fingerprint_mismatch_total: AtomicU64::new(0),
            workload_shadow_diverged_total: AtomicU64::new(0),
        }
    }

    pub fn strategy_name(&self) -> &'static str {
        self.strategy.name()
    }

    pub fn set_shadow_workload_routing(&self, enabled: bool) {
        self.shadow_workload_routing
            .store(enabled, Ordering::Relaxed);
    }

    pub fn is_shadow_workload_routing_enabled(&self) -> bool {
        self.shadow_workload_routing.load(Ordering::Relaxed)
    }

    pub fn set_expected_render_fingerprint(
        &self,
        expected: Option<String>,
        policy: RenderFingerprintPolicy,
    ) {
        if let Ok(mut guard) = self.expected_render_fingerprint.write() {
            *guard = expected.filter(|s| !s.is_empty()).map(|fp| (fp, policy));
        }
    }

    // ---- Local in-flight tracking ----

    pub fn increment_inflight(&self, model_uid: &str, replica_id: u32) -> u64 {
        let key = (model_uid.to_string(), replica_id);
        let entry = self
            .local_inflight
            .entry(key)
            .or_insert_with(|| AtomicU64::new(0));
        entry.fetch_add(1, Ordering::Relaxed) + 1
    }

    pub fn decrement_inflight(&self, model_uid: &str, replica_id: u32) {
        let key = (model_uid.to_string(), replica_id);
        if let Some(entry) = self.local_inflight.get(&key) {
            let _ = entry.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
                Some(cur.saturating_sub(1))
            });
        }
    }

    pub fn local_inflight(&self, model_uid: &str, replica_id: u32) -> u64 {
        self.local_inflight
            .get(&(model_uid.to_string(), replica_id))
            .map(|v| v.load(Ordering::Relaxed))
            .unwrap_or(0)
    }

    pub fn track_inflight(self: &Arc<Self>, model_uid: &str, replica_id: u32) -> InflightGuard {
        self.increment_inflight(model_uid, replica_id);
        InflightGuard {
            router: self.clone(),
            model_uid: model_uid.to_string(),
            replica_id,
        }
    }

    // ---- Endpoint / stats / model / plan_version state sync ----

    pub fn upsert_endpoint(&self, info: EndpointInfo) {
        self.endpoints
            .insert((info.model_uid.clone(), info.replica_id), info);
    }

    pub fn remove_endpoint(&self, model_uid: &str, replica_id: u32) {
        self.endpoints.remove(&(model_uid.to_string(), replica_id));
    }

    pub fn ready_endpoints_snapshot(&self) -> Vec<EndpointInfo> {
        self.endpoints
            .iter()
            .filter(|e| e.value().accepts_production_traffic())
            .map(|e| e.value().clone())
            .collect()
    }

    pub fn all_endpoints_snapshot(&self) -> Vec<EndpointInfo> {
        self.endpoints.iter().map(|e| e.value().clone()).collect()
    }

    pub fn all_stats_snapshot(&self) -> Vec<EndpointStats> {
        self.stats.iter().map(|e| e.value().clone()).collect()
    }

    pub fn replace_all_endpoints(&self, items: Vec<EndpointInfo>) {
        let keep: HashSet<(String, u32)> = items
            .iter()
            .map(|e| (e.model_uid.clone(), e.replica_id))
            .collect();
        self.endpoints.retain(|k, _| keep.contains(k));
        for info in items {
            self.upsert_endpoint(info);
        }
    }

    pub fn upsert_stats(&self, stats: EndpointStats) {
        self.stats
            .insert((stats.model_uid.clone(), stats.replica_id), stats);
    }

    pub fn remove_stats(&self, model_uid: &str, replica_id: u32) {
        self.stats.remove(&(model_uid.to_string(), replica_id));
    }

    pub fn replace_all_stats(&self, items: Vec<EndpointStats>) {
        let keep: HashSet<(String, u32)> = items
            .iter()
            .map(|s| (s.model_uid.clone(), s.replica_id))
            .collect();
        self.stats.retain(|k, _| keep.contains(k));
        for s in items {
            self.upsert_stats(s);
        }
    }

    pub fn set_plan_version(&self, model_uid: &str, version: u64) {
        self.plan_versions.insert(model_uid.to_string(), version);
    }

    pub fn remove_plan_version(&self, model_uid: &str) {
        self.plan_versions.remove(model_uid);
    }

    pub fn replace_all_plan_versions(&self, items: Vec<(String, u64)>) {
        let keep: HashSet<String> = items.iter().map(|(u, _)| u.clone()).collect();
        self.plan_versions.retain(|k, _| keep.contains(k));
        for (uid, v) in items {
            self.plan_versions.insert(uid, v);
        }
    }

    pub fn plan_version_for(&self, model_uid: &str) -> Option<u64> {
        self.plan_versions.get(model_uid).map(|v| *v)
    }

    pub fn set_model_mapping(&self, model_uid: &str, model_name: &str) {
        self.uid_to_name
            .insert(model_uid.to_string(), model_name.to_string());
        self.name_to_uid
            .insert(model_name.to_string(), model_uid.to_string());
    }

    pub fn resolve_model(&self, raw: &str) -> String {
        if let Some(uid) = self.name_to_uid.get(raw) {
            return uid.clone();
        }
        raw.to_string()
    }

    pub fn get_engine_model_name(&self, model_uid: &str) -> Option<String> {
        self.uid_to_name.get(model_uid).map(|v| v.clone())
    }

    // ---- Circuit breaker ----

    pub fn record_endpoint_failure(&self, model_uid: &str, replica_id: u32) {
        let key = (model_uid.to_string(), replica_id);
        let mut entry = self.circuits.entry(key).or_default();
        entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
        if entry.consecutive_failures >= self.circuit_failure_threshold {
            let now = now_ms();
            if entry.open_until_ms <= now {
                self.circuit_open_total.fetch_add(1, Ordering::Relaxed);
            }
            entry.open_until_ms = now.saturating_add(self.circuit_open_ms);
        }
    }

    pub fn record_endpoint_success(&self, model_uid: &str, replica_id: u32) {
        self.circuits.remove(&(model_uid.to_string(), replica_id));
    }

    fn is_circuit_open(&self, model_uid: &str, replica_id: u32, now: u64) -> bool {
        self.circuits
            .get(&(model_uid.to_string(), replica_id))
            .is_some_and(|c| c.open_until_ms > now)
    }

    // ---- Lightweight prompt prefix seed extraction (zero tokenizer / zero ZMQ) ----

    /// Hash the leading prompt / system + early message text from a JSON request body
    /// so `prefix_affinity` keeps XEngine's local APC warm across replicas.
    pub fn extract_prefix_seed(&self, body: &[u8], tenant_id: Option<&str>) -> Option<u64> {
        let val: serde_json::Value = serde_json::from_slice(body).ok()?;
        let mut prefix = Vec::with_capacity(512);
        if let Some(t) = tenant_id {
            prefix.extend_from_slice(t.as_bytes());
            prefix.push(0);
        }
        const MAX_PREFIX_BYTES: usize = 2048;
        if let Some(messages) = val.get("messages").and_then(|m| m.as_array()) {
            for msg in messages.iter().take(4) {
                if let Some(role) = msg.get("role").and_then(|r| r.as_str()) {
                    prefix.extend_from_slice(role.as_bytes());
                    prefix.push(b':');
                }
                if let Some(content) = msg.get("content").and_then(|c| c.as_str()) {
                    let take = content
                        .len()
                        .min(MAX_PREFIX_BYTES.saturating_sub(prefix.len()));
                    prefix.extend_from_slice(&content.as_bytes()[..take]);
                }
                if prefix.len() >= MAX_PREFIX_BYTES {
                    break;
                }
            }
        } else if let Some(prompt) = val.get("prompt").and_then(|p| p.as_str()) {
            let take = prompt.len().min(MAX_PREFIX_BYTES);
            prefix.extend_from_slice(&prompt.as_bytes()[..take]);
        } else {
            return None;
        }
        if prefix.is_empty() {
            return None;
        }
        Some(seed_from_bytes(&[&prefix]))
    }

    // ---- Pool saturation ----

    pub fn is_model_pool_saturated(&self, raw_model: &str, max_pending: u64, max_kv: f64) -> bool {
        let model_uid = self.resolve_model(raw_model);
        let now = now_ms();
        let mut ready_count = 0usize;
        let mut saturated_count = 0usize;
        for entry in self.endpoints.iter() {
            let ep = entry.value();
            if ep.model_uid != model_uid || !ep.accepts_production_traffic() {
                continue;
            }
            ready_count += 1;
            if let Some(stats) = self.stats.get(&(ep.model_uid.clone(), ep.replica_id)) {
                let obs = stats.effective_observation(now, self.stats_max_age_ms);
                if obs.is_trustworthy() {
                    let pending_sat = max_pending > 0
                        && stats.observed_pending().is_some_and(|p| p >= max_pending);
                    let kv_sat = max_kv > 0.0 && stats.kv_cache_usage.is_some_and(|u| u >= max_kv);
                    if pending_sat || kv_sat {
                        saturated_count += 1;
                    }
                }
            }
        }
        ready_count > 0 && saturated_count == ready_count
    }

    // ---- Shadow-decision helper for WorkloadAware ----

    /// Evaluate `WorkloadAware` in shadow mode against the current endpoint/stats snapshot
    /// for `model_uid` and compare with `primary_replica_id`.
    pub fn shadow_workload_decision(
        &self,
        model_uid: &str,
        primary_replica_id: u32,
        prefix_seed: Option<u64>,
        expected_fingerprint: Option<&str>,
    ) -> Option<WorkloadShadowDecision> {
        let now = now_ms();
        let mut raw_endpoints: Vec<EndpointInfo> = self
            .endpoints
            .iter()
            .filter_map(|e| {
                let ep = e.value();
                if ep.model_uid == model_uid && ep.accepts_production_traffic() {
                    Some(ep.clone())
                } else {
                    None
                }
            })
            .collect();
        if raw_endpoints.is_empty() {
            return None;
        }
        raw_endpoints.sort_by_key(|ep| ep.replica_id);
        let (owned_stats, observations, inflights) =
            self.collect_candidate_state(&raw_endpoints, now, false);
        let candidates: Vec<Candidate<'_>> = raw_endpoints
            .iter()
            .zip(owned_stats.iter())
            .zip(observations.iter())
            .zip(inflights.iter())
            .map(|(((ep, st), &obs), &inflight)| {
                Candidate::with_observation(ep, st.as_ref(), obs, inflight)
            })
            .collect();
        let decision = WorkloadAware::default().shadow_decision(
            &candidates,
            primary_replica_id,
            prefix_seed,
            expected_fingerprint,
        )?;
        if decision.diverged {
            self.workload_shadow_diverged_total
                .fetch_add(1, Ordering::Relaxed);
        }
        if decision.fingerprint_mismatch_detected {
            self.render_fingerprint_mismatch_total
                .fetch_add(1, Ordering::Relaxed);
        }
        Some(decision)
    }

    /// Run read-only `WorkloadAware` shadow evaluation against the live candidate slice
    /// during `route_inner`. Never mutates the primary routing decision, session state,
    /// in-flight counters, or retry behavior.
    fn record_shadow_workload_decision(
        &self,
        model_uid: &str,
        candidates: &[Candidate<'_>],
        primary_replica_id: u32,
        prefix_seed: Option<u64>,
        expected_fingerprint: Option<&str>,
    ) {
        if !self.shadow_workload_routing.load(Ordering::Relaxed)
            || self.strategy.name() == "workload_aware"
            || candidates.len() < 2
        {
            return;
        }
        if let Some(decision) = WorkloadAware::default().shadow_decision(
            candidates,
            primary_replica_id,
            prefix_seed,
            expected_fingerprint,
        ) {
            if decision.diverged {
                self.workload_shadow_diverged_total
                    .fetch_add(1, Ordering::Relaxed);
                tracing::debug!(
                    model_uid = %model_uid,
                    primary_strategy = %self.strategy.name(),
                    primary_replica_id = decision.primary_replica_id,
                    shadow_replica_id = decision.shadow_replica_id,
                    primary_cost = decision.primary_cost,
                    shadow_cost = decision.shadow_cost,
                    "workload_aware shadow routing diverged from primary decision"
                );
            }
        }
    }

    fn collect_candidate_state(
        &self,
        raw_endpoints: &[EndpointInfo],
        now: u64,
        count_stale_drops: bool,
    ) -> (Vec<Option<EndpointStats>>, Vec<LoadObservation>, Vec<u64>) {
        let mut owned_stats = Vec::with_capacity(raw_endpoints.len());
        let mut observations = Vec::with_capacity(raw_endpoints.len());
        let mut inflights = Vec::with_capacity(raw_endpoints.len());

        for ep in raw_endpoints {
            let (st, obs) = match self.stats.get(&(ep.model_uid.clone(), ep.replica_id)) {
                Some(s) => {
                    let obs = s.effective_observation(now, self.stats_max_age_ms);
                    if obs == LoadObservation::Stale && count_stale_drops {
                        self.stale_stats_dropped_total
                            .fetch_add(1, Ordering::Relaxed);
                    }
                    (Some(s.clone()), obs)
                }
                None => (None, LoadObservation::Unknown),
            };
            owned_stats.push(st);
            observations.push(obs);
            inflights.push(self.local_inflight(&ep.model_uid, ep.replica_id));
        }
        (owned_stats, observations, inflights)
    }

    // ---- Core routing ----

    pub fn route(
        &self,
        ctx: &ExecutionContext,
        model_uid: &str,
        prefix_seed: Option<u64>,
    ) -> Result<EndpointInfo, RouteError> {
        self.route_inner(ctx, model_uid, None, None, prefix_seed)
    }

    pub fn route_excluding(
        &self,
        ctx: &ExecutionContext,
        model_uid: &str,
        excluded: (&str, u32),
        prefix_seed: Option<u64>,
    ) -> Result<EndpointInfo, RouteError> {
        self.route_inner(ctx, model_uid, None, Some(excluded), prefix_seed)
    }

    pub fn route_with_plan_version(
        &self,
        ctx: &ExecutionContext,
        model_uid: &str,
        plan_version: u64,
        prefix_seed: Option<u64>,
    ) -> Result<EndpointInfo, RouteError> {
        self.route_inner(ctx, model_uid, Some(plan_version), None, prefix_seed)
    }

    pub fn route_with_plan_version_excluding(
        &self,
        ctx: &ExecutionContext,
        model_uid: &str,
        plan_version: u64,
        excluded: (&str, u32),
        prefix_seed: Option<u64>,
    ) -> Result<EndpointInfo, RouteError> {
        self.route_inner(
            ctx,
            model_uid,
            Some(plan_version),
            Some(excluded),
            prefix_seed,
        )
    }

    fn route_inner(
        &self,
        ctx: &ExecutionContext,
        model_uid: &str,
        plan_version: Option<u64>,
        excluded: Option<(&str, u32)>,
        prefix_seed: Option<u64>,
    ) -> Result<EndpointInfo, RouteError> {
        let now = now_ms();
        let mut raw_endpoints: Vec<EndpointInfo> = self
            .endpoints
            .iter()
            .filter_map(|e| {
                let ep = e.value();
                if ep.model_uid != model_uid || !ep.accepts_production_traffic() {
                    return None;
                }
                if let Some((ex_m, ex_r)) = excluded {
                    if ep.model_uid == ex_m && ep.replica_id == ex_r {
                        return None;
                    }
                }
                if let Some(pv) = plan_version {
                    if ep.plan_version != 0 && ep.plan_version != pv {
                        return None;
                    }
                }
                Some(ep.clone())
            })
            .collect();

        if raw_endpoints.is_empty() {
            return Err(RouteError::NoEndpoint);
        }

        // Filter open circuits (fall back to all candidates if every circuit is open).
        let healthy: Vec<EndpointInfo> = raw_endpoints
            .iter()
            .filter(|ep| {
                if self.is_circuit_open(&ep.model_uid, ep.replica_id, now) {
                    self.circuit_skipped_total.fetch_add(1, Ordering::Relaxed);
                    false
                } else {
                    true
                }
            })
            .cloned()
            .collect();
        if !healthy.is_empty() {
            raw_endpoints = healthy;
        }
        raw_endpoints.sort_by_key(|ep| ep.replica_id);

        // Attach stats with explicit LoadObservation and local in-flight count.
        let (owned_stats, observations, inflights) =
            self.collect_candidate_state(&raw_endpoints, now, true);

        let all_candidates: Vec<Candidate<'_>> = raw_endpoints
            .iter()
            .zip(owned_stats.iter())
            .zip(observations.iter())
            .zip(inflights.iter())
            .map(|(((endpoint, stats), &observation), &local_inflight)| {
                Candidate::with_observation(endpoint, stats.as_ref(), observation, local_inflight)
            })
            .collect();

        // Tiered lifecycle preference: prefer healthy Ready replicas over Degraded replicas
        // across all strategies (including RoundRobin), falling back to Degraded only when
        // no non-degraded Ready replica is available.
        let non_degraded_indices: Vec<usize> = all_candidates
            .iter()
            .enumerate()
            .filter(|(_, c)| !c.is_degraded())
            .map(|(i, _)| i)
            .collect();
        let candidates: Vec<Candidate<'_>> = if non_degraded_indices.is_empty() {
            self.degraded_fallback_total.fetch_add(1, Ordering::Relaxed);
            all_candidates
        } else {
            non_degraded_indices
                .into_iter()
                .map(|i| Candidate {
                    endpoint: all_candidates[i].endpoint,
                    stats: all_candidates[i].stats,
                    observation: all_candidates[i].observation,
                    local_inflight: all_candidates[i].local_inflight,
                })
                .collect()
        };

        // Detect heterogeneous or mismatched render_fingerprint (rf1) across active candidates
        // and apply explicit expected_render_fingerprint policy if configured on the router.
        let mut mismatch_counted = false;
        let distinct_fps: HashSet<&str> = candidates
            .iter()
            .filter_map(|c| c.render_fingerprint())
            .collect();
        if distinct_fps.len() > 1 {
            self.render_fingerprint_mismatch_total
                .fetch_add(1, Ordering::Relaxed);
            mismatch_counted = true;
        }

        let configured_fp = self
            .expected_render_fingerprint
            .read()
            .ok()
            .and_then(|g| g.clone());
        let expected_fp_str = configured_fp.as_ref().map(|(fp, _)| fp.clone());
        let candidates: Vec<Candidate<'_>> = if let Some((ref exp_fp, policy)) = configured_fp {
            let matching: Vec<Candidate<'_>> = candidates
                .iter()
                .filter(|c| c.render_fingerprint() == Some(exp_fp.as_str()))
                .map(|c| Candidate {
                    endpoint: c.endpoint,
                    stats: c.stats,
                    observation: c.observation,
                    local_inflight: c.local_inflight,
                })
                .collect();
            let any_mismatch = matching.len() < candidates.len();
            if any_mismatch && !mismatch_counted {
                self.render_fingerprint_mismatch_total
                    .fetch_add(1, Ordering::Relaxed);
                mismatch_counted = true;
            }
            match policy {
                RenderFingerprintPolicy::Strict => {
                    if matching.is_empty() {
                        return Err(RouteError::NoEndpoint);
                    }
                    matching
                }
                RenderFingerprintPolicy::Prefer => {
                    if matching.is_empty() {
                        tracing::warn!(
                            model_uid = %model_uid,
                            expected_fingerprint = %exp_fp,
                            candidate_count = candidates.len(),
                            "render_fingerprint_policy=prefer falling back to non-matching replicas"
                        );
                        candidates
                    } else {
                        matching
                    }
                }
            }
        } else {
            candidates
        };

        let effective_seed = prefix_seed.or_else(|| {
            ctx.session_id.as_deref().map(|sid| {
                seed_from_bytes(&[
                    ctx.tenant_id.as_deref().unwrap_or("").as_bytes(),
                    model_uid.as_bytes(),
                    sid.as_bytes(),
                ])
            })
        });

        // Sticky session affinity with observation-aware spillover protection.
        let mut spillover_exclude_exhausted = false;
        let session_key = ctx.session_id.as_deref().map(|sid| {
            let tenant = ctx.tenant_id.as_deref().unwrap_or("");
            format!("{tenant}:{model_uid}:{sid}")
        });
        if let Some(ref key) = session_key {
            if let Some(anchor) = self.sessions.get(key).map(|a| a.clone()) {
                if anchor.expires_at_ms > now {
                    if let Some(cand) = candidates
                        .iter()
                        .find(|c| c.endpoint.replica_id == anchor.replica_id)
                    {
                        let anchor_slot_exhausted = cand
                            .stats
                            .and_then(|s| s.workload.as_ref())
                            .is_some_and(|w| w.is_slot_exhausted())
                            && candidates.iter().any(|other| {
                                other.endpoint.replica_id != cand.endpoint.replica_id
                                    && other.observation.is_trustworthy()
                                    && other
                                        .stats
                                        .and_then(|s| s.workload.as_ref())
                                        .and_then(|w| w.sequence_slots_free)
                                        .is_some_and(|free| free > 0)
                            });

                        let anchor_can_stick = if anchor_slot_exhausted {
                            false
                        } else if cand.observation.is_trustworthy() {
                            let min_pending = candidates
                                .iter()
                                .filter_map(|c| {
                                    c.observed_pending()
                                        .map(|p| p.saturating_add(c.local_inflight))
                                })
                                .min()
                                .unwrap_or(0);
                            cand.observed_pending()
                                .map(|p| p.saturating_add(cand.local_inflight))
                                .is_some_and(|anchor_pending| {
                                    anchor_pending
                                        <= min_pending.saturating_add(self.session_spillover_slack)
                                })
                        } else {
                            // Never treat missing/stale/unknown anchor stats as zero load when
                            // a healthy trustworthy replica exists.
                            let better_exists = candidates.iter().any(|c| {
                                c.observation.preference_rank() < cand.observation.preference_rank()
                            });
                            if better_exists {
                                false
                            } else {
                                let min_inflight = candidates
                                    .iter()
                                    .map(|c| c.local_inflight)
                                    .min()
                                    .unwrap_or(0);
                                cand.local_inflight
                                    <= min_inflight.saturating_add(self.session_spillover_slack)
                            }
                        };

                        if anchor_can_stick {
                            self.session_affinity_hit_total
                                .fetch_add(1, Ordering::Relaxed);
                            self.sessions.insert(
                                key.clone(),
                                SessionAnchor {
                                    replica_id: cand.endpoint.replica_id,
                                    expires_at_ms: now.saturating_add(self.session_ttl_ms),
                                },
                            );
                            self.record_shadow_workload_decision(
                                model_uid,
                                &candidates,
                                cand.endpoint.replica_id,
                                effective_seed,
                                expected_fp_str.as_deref(),
                            );
                            return Ok(cand.endpoint.clone());
                        }
                        if anchor_slot_exhausted {
                            spillover_exclude_exhausted = true;
                        }
                        self.session_affinity_spillover_total
                            .fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        }

        if prefix_seed.is_some()
            && matches!(self.strategy.name(), "prefix_affinity" | "workload_aware")
        {
            self.prefix_hint_hit_total.fetch_add(1, Ordering::Relaxed);
        }

        let selection_candidates: Vec<Candidate<'_>> = if spillover_exclude_exhausted {
            let non_exhausted: Vec<Candidate<'_>> = candidates
                .iter()
                .filter(|c| {
                    !c.stats
                        .and_then(|s| s.workload.as_ref())
                        .is_some_and(|w| w.is_slot_exhausted())
                })
                .cloned()
                .collect();
            if non_exhausted.is_empty() {
                candidates.clone()
            } else {
                non_exhausted
            }
        } else {
            candidates.clone()
        };

        let Some(chosen) = self
            .strategy
            .select(&selection_candidates, effective_seed)
            .cloned()
        else {
            if !candidates.is_empty() && !mismatch_counted {
                self.render_fingerprint_mismatch_total
                    .fetch_add(1, Ordering::Relaxed);
            }
            return Err(RouteError::NoEndpoint);
        };

        self.record_shadow_workload_decision(
            model_uid,
            &candidates,
            chosen.replica_id,
            effective_seed,
            expected_fp_str.as_deref(),
        );

        if let Some(key) = session_key {
            self.sessions.insert(
                key,
                SessionAnchor {
                    replica_id: chosen.replica_id,
                    expires_at_ms: now.saturating_add(self.session_ttl_ms),
                },
            );
        }

        Ok(chosen)
    }

    // ---- Metrics accessors ----

    pub fn route_stale_stats_dropped_total(&self) -> u64 {
        self.stale_stats_dropped_total.load(Ordering::Relaxed)
    }

    pub fn route_circuit_skipped_total(&self) -> u64 {
        self.circuit_skipped_total.load(Ordering::Relaxed)
    }

    pub fn circuit_open_total(&self) -> u64 {
        self.circuit_open_total.load(Ordering::Relaxed)
    }

    pub fn session_affinity_hit_total(&self) -> u64 {
        self.session_affinity_hit_total.load(Ordering::Relaxed)
    }

    pub fn prefix_hint_hit_total(&self) -> u64 {
        self.prefix_hint_hit_total.load(Ordering::Relaxed)
    }

    pub fn session_affinity_spillover_total(&self) -> u64 {
        self.session_affinity_spillover_total
            .load(Ordering::Relaxed)
    }

    pub fn degraded_fallback_total(&self) -> u64 {
        self.degraded_fallback_total.load(Ordering::Relaxed)
    }

    pub fn render_fingerprint_mismatch_total(&self) -> u64 {
        self.render_fingerprint_mismatch_total
            .load(Ordering::Relaxed)
    }

    pub fn workload_shadow_diverged_total(&self) -> u64 {
        self.workload_shadow_diverged_total.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use common::{
        EndpointKind, EndpointLifecycleState, EndpointStatus, ReplicaRole, WorkloadSnapshot,
    };

    fn ready_ep(model_uid: &str, replica_id: u32, port: u16) -> EndpointInfo {
        EndpointInfo {
            node_id: "node-1".into(),
            model_uid: model_uid.into(),
            replica_id,
            plan_version: 1,
            endpoint_kind: EndpointKind::NativeHttp,
            api_flavor: "openai".into(),
            engine_type: Some("xengine".into()),
            role: ReplicaRole::Mixed,
            base_url: Some(format!("http://127.0.0.1:{port}")),
            grpc_target: None,
            status: EndpointStatus::Ready,
            status_detail: None,
            last_heartbeat_ms: now_ms(),
            lifecycle_state: Some(EndpointLifecycleState::Ready),
            render_fingerprint: None,
        }
    }

    fn ep_stats(model_uid: &str, replica_id: u32, pending: u64, kv: f64) -> EndpointStats {
        EndpointStats {
            model_uid: model_uid.into(),
            replica_id,
            last_updated_ms: now_ms(),
            pending_requests: Some(pending),
            load_observation: LoadObservation::Fresh,
            waiting_requests: Some(pending),
            running_requests: Some(0),
            prefix_cache_hit_rate: None,
            prompt_cache_hit_rate: None,
            kv_cache_usage: Some(kv),
            prefix_cache_queries_total: None,
            num_preemptions_total: None,
            workload: None,
        }
    }

    #[test]
    fn least_pending_selects_lightest_replica_and_circuit_opens() {
        let router = Router::new();
        router.upsert_endpoint(ready_ep("qwen", 0, 8000));
        router.upsert_endpoint(ready_ep("qwen", 1, 8001));
        router.upsert_stats(ep_stats("qwen", 0, 10, 0.5));
        router.upsert_stats(ep_stats("qwen", 1, 1, 0.1));

        let ctx = ExecutionContext::default();
        let chosen = router.route(&ctx, "qwen", None).unwrap();
        assert_eq!(chosen.replica_id, 1);

        // Trip circuit on replica 1 -> routes to replica 0.
        for _ in 0..DEFAULT_CIRCUIT_FAILURE_THRESHOLD {
            router.record_endpoint_failure("qwen", 1);
        }
        assert_eq!(router.circuit_open_total(), 1);
        let fallback = router.route(&ctx, "qwen", None).unwrap();
        assert_eq!(fallback.replica_id, 0);
        assert!(router.route_circuit_skipped_total() >= 1);
    }

    #[test]
    fn session_affinity_sticks_and_spills_over_on_congestion() {
        let router = Router::new();
        router.upsert_endpoint(ready_ep("qwen", 0, 8000));
        router.upsert_endpoint(ready_ep("qwen", 1, 8001));
        router.upsert_stats(ep_stats("qwen", 0, 0, 0.1));
        router.upsert_stats(ep_stats("qwen", 1, 5, 0.1));

        let ctx = ExecutionContext {
            session_id: Some("sess-1".into()),
            ..Default::default()
        };
        let first = router.route(&ctx, "qwen", None).unwrap();
        assert_eq!(first.replica_id, 0);

        // Slightly busier anchor stays sticky.
        router.upsert_stats(ep_stats("qwen", 0, 4, 0.2));
        router.upsert_stats(ep_stats("qwen", 1, 0, 0.1));
        let second = router.route(&ctx, "qwen", None).unwrap();
        assert_eq!(second.replica_id, 0);
        assert_eq!(router.session_affinity_hit_total(), 1);

        // Severely congested anchor spills over.
        router.upsert_stats(ep_stats("qwen", 0, 20, 0.9));
        let third = router.route(&ctx, "qwen", None).unwrap();
        assert_eq!(third.replica_id, 1);
        assert_eq!(router.session_affinity_spillover_total(), 1);
    }

    #[test]
    fn session_affinity_spills_over_when_anchor_stats_become_unknown() {
        let router = Router::new();
        router.upsert_endpoint(ready_ep("qwen", 0, 8000));
        router.upsert_endpoint(ready_ep("qwen", 1, 8001));
        router.upsert_stats(ep_stats("qwen", 0, 0, 0.1));
        router.upsert_stats(ep_stats("qwen", 1, 2, 0.1));

        let ctx = ExecutionContext {
            session_id: Some("sess-unknown".into()),
            ..Default::default()
        };
        assert_eq!(router.route(&ctx, "qwen", None).unwrap().replica_id, 0);

        // Remove stats on anchor 0 => Unknown; must spill over to Fresh replica 1.
        router.remove_stats("qwen", 0);
        assert_eq!(router.route(&ctx, "qwen", None).unwrap().replica_id, 1);
        assert_eq!(router.session_affinity_spillover_total(), 1);
    }

    #[test]
    fn prefix_affinity_routes_deterministically_for_same_prompt() {
        let strat = strategy::parse_strategy("prefix_affinity").unwrap();
        let router = Router::with_strategy(strat);
        for i in 0..4 {
            router.upsert_endpoint(ready_ep("qwen", i, 8000 + i as u16));
            router.upsert_stats(ep_stats("qwen", i, 0, 0.1));
        }
        let body = br#"{"model":"qwen","messages":[{"role":"system","content":"You are an XEngine expert."}]}"#;
        let seed = router.extract_prefix_seed(body, Some("t1")).unwrap();
        let ctx = ExecutionContext::default();
        let first = router.route(&ctx, "qwen", Some(seed)).unwrap().replica_id;
        for _ in 0..10 {
            assert_eq!(
                router.route(&ctx, "qwen", Some(seed)).unwrap().replica_id,
                first
            );
        }
    }

    #[test]
    fn tiered_lifecycle_excludes_non_ready_and_deprioritizes_degraded() {
        let router = Router::new();
        let mut warming = ready_ep("qwen", 0, 8000);
        warming.lifecycle_state = Some(EndpointLifecycleState::Warming);
        let mut validating = ready_ep("qwen", 1, 8001);
        validating.lifecycle_state = Some(EndpointLifecycleState::Validating);
        let mut degraded = ready_ep("qwen", 2, 8002);
        degraded.lifecycle_state = Some(EndpointLifecycleState::Degraded);
        let ready = ready_ep("qwen", 3, 8003);

        router.upsert_endpoint(warming);
        router.upsert_endpoint(validating);
        router.upsert_endpoint(degraded);
        router.upsert_endpoint(ready);
        router.upsert_stats(ep_stats("qwen", 2, 0, 0.05));
        router.upsert_stats(ep_stats("qwen", 3, 5, 0.4));

        // Only Ready (3) and Degraded (2) accept production traffic; Ready (3) wins despite higher load.
        let ctx = ExecutionContext::default();
        assert_eq!(router.route(&ctx, "qwen", None).unwrap().replica_id, 3);
        assert_eq!(router.degraded_fallback_total(), 0);

        // Removing Ready (3) leaves only Degraded (2) accepting restricted fallback traffic.
        router.remove_endpoint("qwen", 3);
        assert_eq!(router.route(&ctx, "qwen", None).unwrap().replica_id, 2);
        assert_eq!(router.degraded_fallback_total(), 1);

        // Removing Degraded (2) leaves only Warming + Validating => NoEndpoint.
        router.remove_endpoint("qwen", 2);
        assert_eq!(
            router.route(&ctx, "qwen", None),
            Err(RouteError::NoEndpoint)
        );
    }

    #[test]
    fn workload_aware_shadow_and_inflight_guard() {
        let router = Router::new();
        let mut ep0 = ready_ep("qwen", 0, 8000);
        ep0.render_fingerprint = Some("rf1:aaa".into());
        let mut ep1 = ready_ep("qwen", 1, 8001);
        ep1.render_fingerprint = Some("rf1:aaa".into());
        router.upsert_endpoint(ep0);
        router.upsert_endpoint(ep1);

        let mut st0 = ep_stats("qwen", 0, 1, 0.2);
        st0.workload = Some(WorkloadSnapshot {
            queued_prefill_tokens: Some(12_000),
            scheduled_decode_kv_tokens: Some(4_096),
            ..Default::default()
        });
        let mut st1 = ep_stats("qwen", 1, 1, 0.2);
        st1.workload = Some(WorkloadSnapshot {
            queued_prefill_tokens: Some(64),
            scheduled_decode_kv_tokens: Some(512),
            ..Default::default()
        });
        router.upsert_stats(st0);
        router.upsert_stats(st1);

        let _g = router.track_inflight("qwen", 0);
        assert_eq!(router.local_inflight("qwen", 0), 1);
        let shadow = router
            .shadow_workload_decision("qwen", 0, None, Some("rf1:aaa"))
            .unwrap();
        assert!(shadow.diverged);
        assert_eq!(shadow.shadow_replica_id, 1);
        assert_eq!(router.workload_shadow_diverged_total(), 1);
        drop(_g);
        assert_eq!(router.local_inflight("qwen", 0), 0);
    }

    #[test]
    fn sse_decode_tracker_computes_tpot_and_chunk_gaps() {
        let mut tracker = SseDecodeTracker::default();
        let t0 = std::time::Instant::now();
        assert!(tracker
            .feed_at(
                b"data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"\"}}]}\n",
                t0,
            )
            .is_none());
        assert!(tracker
            .feed_at(
                b"data: {\"choices\":[{\"delta\":{\"content\":\"Hi\"}}]}\n",
                t0 + std::time::Duration::from_millis(100),
            )
            .is_none());
        let gap1 = tracker
            .feed_at(
                b"data: {\"choices\":[{\"delta\":{\"content\":\" there\"}}]}\n",
                t0 + std::time::Duration::from_millis(150),
            )
            .unwrap();
        let gap2 = tracker
            .feed_at(
                b"data: {\"choices\":[{\"delta\":{\"content\":\"!\"}}]}\n",
                t0 + std::time::Duration::from_millis(350),
            )
            .unwrap();
        assert!((gap1 - 0.05).abs() < 1e-6);
        assert!((gap2 - 0.20).abs() < 1e-6);
        assert!((tracker.max_sse_chunk_gap_secs().unwrap() - 0.20).abs() < 1e-6);
        // Linear-interpolated P99 over [0.05, 0.20]: 0.05 + 0.99 * 0.15 = 0.1985 (matches Evalith).
        assert!((tracker.p99_sse_chunk_gap_secs().unwrap() - 0.1985).abs() < 1e-6);
        assert_eq!(tracker.decode_tokens(), 2);
        assert_eq!(tracker.total_output_tokens(), 3);
        let tpot = tracker
            .finish_tpot_at(t0 + std::time::Duration::from_millis(350))
            .unwrap();
        assert!((tpot - 0.125).abs() < 1e-6);
    }

    #[test]
    fn route_inner_wires_shadow_workload_decision_without_changing_primary_or_stickiness() {
        let router = Router::new();
        router.set_shadow_workload_routing(true);
        assert!(router.is_shadow_workload_routing_enabled());

        // Replica 0: 2 pending + 240,000 queued prefill tokens (LeastPending winner, WorkloadAware loser)
        // Replica 1: 8 pending + 4,000 queued prefill tokens (WorkloadAware winner, LeastPending loser)
        router.upsert_endpoint(ready_ep("qwen", 0, 8000));
        router.upsert_endpoint(ready_ep("qwen", 1, 8001));

        let mut st0 = ep_stats("qwen", 0, 2, 0.2);
        st0.workload = Some(WorkloadSnapshot {
            queued_prefill_tokens: Some(240_000),
            scheduled_decode_kv_tokens: Some(8_192),
            ..Default::default()
        });
        let mut st1 = ep_stats("qwen", 1, 8, 0.2);
        st1.workload = Some(WorkloadSnapshot {
            queued_prefill_tokens: Some(4_000),
            scheduled_decode_kv_tokens: Some(4_096),
            ..Default::default()
        });
        router.upsert_stats(st0);
        router.upsert_stats(st1);

        let ctx = ExecutionContext {
            session_id: Some("sess-shadow-1".into()),
            ..Default::default()
        };

        // Turn 1: primary LeastPending MUST still pick replica 0, while shadow diverges to replica 1.
        let chosen1 = router.route(&ctx, "qwen", None).unwrap();
        assert_eq!(chosen1.replica_id, 0);
        assert_eq!(router.workload_shadow_diverged_total(), 1);
        assert_eq!(router.local_inflight("qwen", 0), 0);
        assert_eq!(router.local_inflight("qwen", 1), 0);

        // Turn 2: sticky session STILL sticks to replica 0, shadow still detects divergence.
        let chosen2 = router.route(&ctx, "qwen", None).unwrap();
        assert_eq!(chosen2.replica_id, 0);
        assert_eq!(router.session_affinity_hit_total(), 1);
        assert_eq!(router.workload_shadow_diverged_total(), 2);

        // Disabling shadow toggle stops further divergence increments without changing selection.
        router.set_shadow_workload_routing(false);
        let chosen3 = router.route(&ctx, "qwen", None).unwrap();
        assert_eq!(chosen3.replica_id, 0);
        assert_eq!(router.workload_shadow_diverged_total(), 2);
    }

    #[test]
    fn router_enforces_strict_and_prefer_render_fingerprint_policies() {
        let rf_expected = "rf1:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef:xengine-rs/1.7.7;renderer=qwen4;tokenizer=tokenizers/0.21";
        let rf_other = "rf1:fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210:xengine-rs/1.7.7;renderer=qwen3;tokenizer=tokenizers/0.20";

        let router = Router::new();
        let mut ep0 = ready_ep("qwen", 0, 8000);
        ep0.render_fingerprint = Some(rf_other.into());
        router.upsert_endpoint(ep0);
        router.upsert_stats(ep_stats("qwen", 0, 0, 0.1));

        // Strict policy with all candidates mismatched => Err(NoEndpoint) + mismatch incremented.
        router.set_expected_render_fingerprint(
            Some(rf_expected.into()),
            RenderFingerprintPolicy::Strict,
        );
        assert_eq!(
            router.route(&ExecutionContext::default(), "qwen", None),
            Err(RouteError::NoEndpoint)
        );
        assert_eq!(router.render_fingerprint_mismatch_total(), 1);

        // Prefer policy falls back to replica 0 while still incrementing mismatch counter.
        router.set_expected_render_fingerprint(
            Some(rf_expected.into()),
            RenderFingerprintPolicy::Prefer,
        );
        assert_eq!(
            router
                .route(&ExecutionContext::default(), "qwen", None)
                .unwrap()
                .replica_id,
            0
        );
        assert_eq!(router.render_fingerprint_mismatch_total(), 2);

        // WorkloadAware with its own Strict config on Router also returns NoEndpoint & increments counter.
        let wa_router =
            Router::with_strategy(Box::new(WorkloadAware::with_config(WorkloadCostConfig {
                expected_render_fingerprint: Some(rf_expected.into()),
                render_fingerprint_policy: RenderFingerprintPolicy::Strict,
                ..Default::default()
            })));
        let mut ep_bad = ready_ep("qwen", 0, 8000);
        ep_bad.render_fingerprint = Some(rf_other.into());
        wa_router.upsert_endpoint(ep_bad);
        wa_router.upsert_stats(ep_stats("qwen", 0, 0, 0.1));
        assert_eq!(
            wa_router.route(&ExecutionContext::default(), "qwen", None),
            Err(RouteError::NoEndpoint)
        );
        assert_eq!(wa_router.render_fingerprint_mismatch_total(), 1);
    }

    #[tokio::test]
    async fn http_proxy_routes_to_primary_while_shadow_divergence_increments_metrics() {
        use axum::{routing::post, Router as AxumRouter};

        let hits_a = Arc::new(AtomicU64::new(0));
        let hits_b = Arc::new(AtomicU64::new(0));

        let hits_a_srv = hits_a.clone();
        let listener_a = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_a = listener_a.local_addr().unwrap();
        let srv_a = tokio::spawn(async move {
            let app = AxumRouter::new().route(
                "/v1/chat/completions",
                post(move || {
                    let c = hits_a_srv.clone();
                    async move {
                        c.fetch_add(1, Ordering::Relaxed);
                        axum::Json(serde_json::json!({
                            "id": "cmpl-a",
                            "choices": [{"index": 0, "message": {"role": "assistant", "content": "from-a"}}]
                        }))
                    }
                }),
            );
            axum::serve(listener_a, app).await.unwrap();
        });

        let hits_b_srv = hits_b.clone();
        let listener_b = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_b = listener_b.local_addr().unwrap();
        let srv_b = tokio::spawn(async move {
            let app = AxumRouter::new().route(
                "/v1/chat/completions",
                post(move || {
                    let c = hits_b_srv.clone();
                    async move {
                        c.fetch_add(1, Ordering::Relaxed);
                        axum::Json(serde_json::json!({
                            "id": "cmpl-b",
                            "choices": [{"index": 0, "message": {"role": "assistant", "content": "from-b"}}]
                        }))
                    }
                }),
            );
            axum::serve(listener_b, app).await.unwrap();
        });

        let router = Router::new();
        router.set_shadow_workload_routing(true);
        let mut ep_a = ready_ep("qwen", 0, addr_a.port());
        ep_a.base_url = Some(format!("http://{addr_a}"));
        let mut ep_b = ready_ep("qwen", 1, addr_b.port());
        ep_b.base_url = Some(format!("http://{addr_b}"));
        router.upsert_endpoint(ep_a);
        router.upsert_endpoint(ep_b);

        // Replica A (0): 2 pending + 240K queued prefill (LeastPending picks A)
        // Replica B (1): 8 pending + 4K queued prefill (WorkloadAware would pick B)
        let mut st_a = ep_stats("qwen", 0, 2, 0.25);
        st_a.workload = Some(WorkloadSnapshot {
            queued_prefill_tokens: Some(240_000),
            scheduled_decode_kv_tokens: Some(8_192),
            ..Default::default()
        });
        let mut st_b = ep_stats("qwen", 1, 8, 0.25);
        st_b.workload = Some(WorkloadSnapshot {
            queued_prefill_tokens: Some(4_000),
            scheduled_decode_kv_tokens: Some(4_096),
            ..Default::default()
        });
        router.upsert_stats(st_a);
        router.upsert_stats(st_b);

        let st = crate::state::AppState {
            model_uid: "qwen".into(),
            router: router.clone(),
            upstream: Arc::new(common::ReqwestTransport::new(
                reqwest::Client::builder().no_proxy().build().unwrap(),
            )),
            metrics: Arc::new(crate::metrics::Metrics::default()),
            max_request_body_bytes: 1024 * 1024,
            retry_max: 0,
            retry_backoff_ms: 10,
            auth: common::auth::AuthConfig {
                enabled: false,
                multi_tenant: false,
                tokens: Arc::new(std::collections::HashMap::new()),
                rate_limits: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
                limit_per_minute: 0,
            },
            session_extract: common::SessionExtractConfig::default(),
        };

        let app = AxumRouter::new()
            .route(
                "/v1/chat/completions",
                post(crate::handlers::proxy_chat_completions),
            )
            .route(
                "/metrics",
                axum::routing::get(crate::metrics::metrics_handler),
            )
            .with_state(st);

        let router_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let router_addr = router_listener.local_addr().unwrap();
        let router_srv = tokio::spawn(async move {
            axum::serve(router_listener, app).await.unwrap();
        });

        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let resp = client
            .post(format!("http://{router_addr}/v1/chat/completions"))
            .header("content-type", "application/json")
            .header("x-session-id", "http-sess-1")
            .body(r#"{"model":"qwen","messages":[{"role":"user","content":"hello"}]}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        let body = resp.text().await.unwrap();
        assert!(body.contains("from-a"), "unexpected body: {body}");

        // Actual upstream request hit Replica A ONLY; Replica B untouched; inflight back to 0.
        assert_eq!(hits_a.load(Ordering::Relaxed), 1);
        assert_eq!(hits_b.load(Ordering::Relaxed), 0);
        assert_eq!(router.local_inflight("qwen", 0), 0);
        assert_eq!(router.local_inflight("qwen", 1), 0);
        assert_eq!(router.workload_shadow_diverged_total(), 1);

        // Scrape /metrics and confirm nebula_router_workload_shadow_diverged_total == 1.
        let metrics_text = client
            .get(format!("http://{router_addr}/metrics"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(
            metrics_text.contains("nebula_router_workload_shadow_diverged_total 1\n"),
            "unexpected metrics:\n{metrics_text}"
        );

        router_srv.abort();
        srv_a.abort();
        srv_b.abort();
    }

    #[test]
    fn workload_aware_and_session_affinity_avoid_slot_exhausted_replica() {
        let router = Router::with_strategy(Box::new(crate::strategy::WorkloadAware::with_config(
            crate::strategy::WorkloadCostConfig::default(),
        )));
        router.upsert_endpoint(ready_ep("m1", 0, 8000));
        router.upsert_endpoint(ready_ep("m1", 1, 8001));

        let now = now_ms();
        // Replica 0 has low KV usage (0.35) but zero free sequence slots;
        // Replica 1 has higher KV usage (0.75) but 32 free sequence slots.
        router.upsert_stats(EndpointStats {
            model_uid: "m1".into(),
            replica_id: 0,
            last_updated_ms: now,
            pending_requests: Some(2),
            load_observation: LoadObservation::Fresh,
            waiting_requests: Some(0),
            running_requests: Some(2),
            prefix_cache_hit_rate: None,
            prompt_cache_hit_rate: None,
            kv_cache_usage: Some(0.35),
            prefix_cache_queries_total: None,
            num_preemptions_total: None,
            workload: Some(WorkloadSnapshot {
                sequence_slots_capacity: Some(64),
                sequence_slots_free: Some(0),
                kv_allocatable_tokens: Some(65536),
                ..Default::default()
            }),
        });
        router.upsert_stats(EndpointStats {
            model_uid: "m1".into(),
            replica_id: 1,
            last_updated_ms: now,
            pending_requests: Some(2),
            load_observation: LoadObservation::Fresh,
            waiting_requests: Some(0),
            running_requests: Some(2),
            prefix_cache_hit_rate: None,
            prompt_cache_hit_rate: None,
            kv_cache_usage: Some(0.75),
            prefix_cache_queries_total: None,
            num_preemptions_total: None,
            workload: Some(WorkloadSnapshot {
                sequence_slots_capacity: Some(64),
                sequence_slots_free: Some(32),
                kv_allocatable_tokens: Some(65536),
                ..Default::default()
            }),
        });

        let ctx = ExecutionContext {
            request_id: "req-cap-1".into(),
            session_id: Some("sess-cap".into()),
            tenant_id: Some("tenant-a".into()),
            priority: None,
            deadline_ms: None,
            budget_tokens: None,
            pinned_replica_id: None,
            inference_hint: None,
            hint_trusted: false,
        };
        // WorkloadAware must pick Replica 1 even though Replica 0 has lower KV usage.
        let picked = router.route(&ctx, "m1", None).expect("route");
        assert_eq!(picked.replica_id, 1);

        // Even if a session anchor was pinned on Replica 0, slot exhaustion triggers spillover to Replica 1.
        router.sessions.insert(
            "tenant-a:m1:sess-cap".into(),
            SessionAnchor {
                replica_id: 0,
                expires_at_ms: now + 60_000,
            },
        );
        let spilled = router.route(&ctx, "m1", None).expect("spillover route");
        assert_eq!(spilled.replica_id, 1);
        assert!(router.session_affinity_spillover_total() >= 1);
    }

    #[test]
    fn default_least_pending_spillover_excludes_slot_exhausted_anchor() {
        let router = Router::with_strategy(Box::new(crate::strategy::LeastPending));
        router.upsert_endpoint(ready_ep("m1", 0, 8000));
        router.upsert_endpoint(ready_ep("m1", 1, 8001));

        let now = now_ms();
        // Anchor Replica 0 has lower pending (0) than Replica 1 (1), but zero free sequence slots.
        router.upsert_stats(EndpointStats {
            model_uid: "m1".into(),
            replica_id: 0,
            last_updated_ms: now,
            pending_requests: Some(0),
            load_observation: LoadObservation::Fresh,
            waiting_requests: Some(0),
            running_requests: Some(0),
            prefix_cache_hit_rate: None,
            prompt_cache_hit_rate: None,
            kv_cache_usage: Some(0.20),
            prefix_cache_queries_total: None,
            num_preemptions_total: None,
            workload: Some(WorkloadSnapshot {
                sequence_slots_capacity: Some(64),
                sequence_slots_free: Some(0),
                ..Default::default()
            }),
        });
        router.upsert_stats(EndpointStats {
            model_uid: "m1".into(),
            replica_id: 1,
            last_updated_ms: now,
            pending_requests: Some(1),
            load_observation: LoadObservation::Fresh,
            waiting_requests: Some(0),
            running_requests: Some(1),
            prefix_cache_hit_rate: None,
            prompt_cache_hit_rate: None,
            kv_cache_usage: Some(0.50),
            prefix_cache_queries_total: None,
            num_preemptions_total: None,
            workload: Some(WorkloadSnapshot {
                sequence_slots_capacity: Some(64),
                sequence_slots_free: Some(2),
                ..Default::default()
            }),
        });

        let ctx = ExecutionContext {
            request_id: "req-lp-spill".into(),
            session_id: Some("sess-lp".into()),
            tenant_id: Some("tenant-a".into()),
            priority: None,
            deadline_ms: None,
            budget_tokens: None,
            pinned_replica_id: None,
            inference_hint: None,
            hint_trusted: false,
        };
        router.sessions.insert(
            "tenant-a:m1:sess-lp".into(),
            SessionAnchor {
                replica_id: 0,
                expires_at_ms: now + 60_000,
            },
        );
        // Even under default LeastPending, spillover must pick Replica 1 (not re-select exhausted Replica 0).
        let picked = router.route(&ctx, "m1", None).expect("spillover route");
        assert_eq!(picked.replica_id, 1);
        assert_eq!(router.session_affinity_spillover_total(), 1);
    }
}
