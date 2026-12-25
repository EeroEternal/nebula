pub mod apc;
pub mod args;
pub mod first_byte;
pub mod handlers;
pub mod metrics;
pub mod server;
pub mod sse;
pub mod state;
pub mod strategy;
pub mod sync;

pub use sse::{sse_error_frame, SseDecodeTracker};

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use common::{EndpointInfo, EndpointStats, EndpointStatus, ExecutionContext};
use dashmap::DashMap;

use crate::apc::{ApcHealth, ApcTracker};
use crate::strategy::{seed_from_bytes, Candidate, LeastPending, RoutingStrategy};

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

pub struct Router {
    endpoints: DashMap<(String, u32), EndpointInfo>,
    stats: DashMap<(String, u32), EndpointStats>,
    /// Windowed APC health derived from consecutive stats scrapes.
    apc: ApcTracker,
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

    stale_stats_dropped_total: AtomicU64,
    circuit_skipped_total: AtomicU64,
    circuit_open_total: AtomicU64,
    session_affinity_hit_total: AtomicU64,
    prefix_hint_hit_total: AtomicU64,
    session_affinity_spillover_total: AtomicU64,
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
        Self {
            endpoints: DashMap::new(),
            stats: DashMap::new(),
            apc: ApcTracker::from_env(),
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
            stale_stats_dropped_total: AtomicU64::new(0),
            circuit_skipped_total: AtomicU64::new(0),
            circuit_open_total: AtomicU64::new(0),
            session_affinity_hit_total: AtomicU64::new(0),
            prefix_hint_hit_total: AtomicU64::new(0),
            session_affinity_spillover_total: AtomicU64::new(0),
        }
    }

    pub fn strategy_name(&self) -> &'static str {
        self.strategy.name()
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
            .filter(|e| e.value().status == EndpointStatus::Ready)
            .map(|e| e.value().clone())
            .collect()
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
        self.apc.observe(&stats);
        self.stats
            .insert((stats.model_uid.clone(), stats.replica_id), stats);
    }

    pub fn remove_stats(&self, model_uid: &str, replica_id: u32) {
        self.stats.remove(&(model_uid.to_string(), replica_id));
        self.apc.remove(model_uid, replica_id);
    }

    pub fn replace_all_stats(&self, items: Vec<EndpointStats>) {
        let keep: HashSet<(String, u32)> = items
            .iter()
            .map(|s| (s.model_uid.clone(), s.replica_id))
            .collect();
        self.stats.retain(|k, _| keep.contains(k));
        self.apc.retain(&keep);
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
            if ep.model_uid != model_uid || ep.status != EndpointStatus::Ready {
                continue;
            }
            ready_count += 1;
            if let Some(stats) = self.stats.get(&(ep.model_uid.clone(), ep.replica_id)) {
                let fresh = stats.last_updated_ms == 0
                    || now.saturating_sub(stats.last_updated_ms) <= self.stats_max_age_ms;
                if fresh {
                    let pending_sat = max_pending > 0 && stats.pending_requests >= max_pending;
                    let kv_sat = max_kv > 0.0 && stats.kv_cache_usage.is_some_and(|u| u >= max_kv);
                    if pending_sat || kv_sat {
                        saturated_count += 1;
                    }
                }
            }
        }
        ready_count > 0 && saturated_count == ready_count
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
                if ep.model_uid != model_uid || ep.status != EndpointStatus::Ready {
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

        // Attach fresh stats.
        let mut owned_stats: Vec<Option<EndpointStats>> = Vec::with_capacity(raw_endpoints.len());
        for ep in &raw_endpoints {
            let st = self
                .stats
                .get(&(ep.model_uid.clone(), ep.replica_id))
                .and_then(|s| {
                    if s.last_updated_ms == 0
                        || now.saturating_sub(s.last_updated_ms) <= self.stats_max_age_ms
                    {
                        Some(s.clone())
                    } else {
                        self.stale_stats_dropped_total
                            .fetch_add(1, Ordering::Relaxed);
                        None
                    }
                });
            owned_stats.push(st);
        }

        let candidates: Vec<Candidate<'_>> = raw_endpoints
            .iter()
            .zip(owned_stats.iter())
            .map(|(endpoint, stats)| Candidate {
                endpoint,
                // Stale or missing stats also invalidate the APC window: acting on an
                // old verdict would be worse than having no signal at all.
                apc: if stats.is_some() {
                    self.apc.health(&endpoint.model_uid, endpoint.replica_id)
                } else {
                    ApcHealth::default()
                },
                stats: stats.as_ref(),
            })
            .collect();

        // Sticky session affinity with spillover protection.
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
                        let min_pending = candidates
                            .iter()
                            .filter_map(|c| c.stats.map(|s| s.pending_requests))
                            .min()
                            .unwrap_or(0);
                        let anchor_pending = cand.stats.map(|s| s.pending_requests).unwrap_or(0);
                        // Prefix-affinity anchors are only worth keeping while the
                        // engine still reports a warm APC cache; a cold or KV-full
                        // anchor would force a full re-prefill anyway.
                        let anchor_warm = match self.strategy.anchor_health_gate() {
                            Some(gate) => !crate::strategy::replica_cache_is_cold(
                                cand.stats,
                                &cand.apc,
                                gate.kv_max,
                            ),
                            None => true,
                        };
                        if anchor_warm
                            && anchor_pending
                                <= min_pending.saturating_add(self.session_spillover_slack)
                        {
                            self.session_affinity_hit_total
                                .fetch_add(1, Ordering::Relaxed);
                            self.sessions.insert(
                                key.clone(),
                                SessionAnchor {
                                    replica_id: cand.endpoint.replica_id,
                                    expires_at_ms: now.saturating_add(self.session_ttl_ms),
                                },
                            );
                            return Ok(cand.endpoint.clone());
                        }
                        self.session_affinity_spillover_total
                            .fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        }

        let effective_seed = prefix_seed.or_else(|| {
            ctx.session_id.as_deref().map(|sid| {
                seed_from_bytes(&[
                    ctx.tenant_id.as_deref().unwrap_or("").as_bytes(),
                    model_uid.as_bytes(),
                    sid.as_bytes(),
                ])
            })
        });
        if prefix_seed.is_some() && self.strategy.name() == "prefix_affinity" {
            self.prefix_hint_hit_total.fetch_add(1, Ordering::Relaxed);
        }

        let chosen = self
            .strategy
            .select(&candidates, effective_seed)
            .ok_or(RouteError::NoEndpoint)?
            .clone();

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

    /// Prefix-affinity selections that left the Rendezvous owner because its APC
    /// report showed a cold prefix cache or a full KV pool.
    pub fn prefix_cold_spillover_total(&self) -> u64 {
        self.strategy.prefix_cold_spillover_total()
    }

    /// Per-replica windowed APC assessment, for observability.
    pub fn apc_snapshot(&self) -> Vec<(String, u32, ApcHealth)> {
        self.apc.snapshot()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use common::{EndpointKind, ReplicaRole};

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
        }
    }

    fn ep_stats(model_uid: &str, replica_id: u32, pending: u64, kv: f64) -> EndpointStats {
        EndpointStats {
            model_uid: model_uid.into(),
            replica_id,
            last_updated_ms: now_ms(),
            pending_requests: pending,
            waiting_requests: Some(pending),
            running_requests: Some(0),
            prefix_cache_hit_rate: None,
            prompt_cache_hit_rate: None,
            kv_cache_usage: Some(kv),
            prefix_cache_queries_total: None,
            prefix_cache_hits_total: None,
            num_preemptions_total: None,
        }
    }

    /// Drive the APC tracker with cumulative counters, one call per scrape window.
    fn scrape_apc(
        router: &Router,
        model_uid: &str,
        replica_id: u32,
        queries: f64,
        hits: f64,
        pending: u64,
        kv: f64,
    ) {
        let mut stats = ep_stats(model_uid, replica_id, pending, kv);
        stats.prefix_cache_queries_total = Some(queries);
        stats.prefix_cache_hits_total = Some(hits);
        stats.prefix_cache_hit_rate = if queries > 0.0 {
            Some(hits / queries)
        } else {
            None
        };
        router.upsert_stats(stats);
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
    fn prefix_affinity_session_anchor_spills_when_its_apc_goes_cold() {
        let strat = strategy::parse_strategy("prefix_affinity").unwrap();
        let router = Router::with_strategy(strat);
        router.upsert_endpoint(ready_ep("qwen", 0, 8000));
        router.upsert_endpoint(ready_ep("qwen", 1, 8001));
        // Two scrapes establish a healthy ~90% windowed baseline on both replicas.
        for id in 0..2 {
            scrape_apc(&router, "qwen", id, 0.0, 0.0, 0, 0.1);
            scrape_apc(
                &router,
                "qwen",
                id,
                4096.0,
                3686.0,
                if id == 0 { 0 } else { 5 },
                0.1,
            );
        }

        let ctx = ExecutionContext {
            session_id: Some("sess-cold".into()),
            ..Default::default()
        };
        let first = router.route(&ctx, "qwen", None).unwrap().replica_id;
        let other = if first == 0 { 1 } else { 0 };
        assert_eq!(router.session_affinity_hit_total(), 0);

        // The anchor is still the least loaded replica, but its latest APC window
        // served zero cached tokens: the prefix it was pinned for is gone.
        scrape_apc(&router, "qwen", first, 8192.0, 3686.0, 0, 0.2);
        scrape_apc(&router, "qwen", other, 8192.0, 7372.0, 0, 0.2);

        let spilled = router.route(&ctx, "qwen", None).unwrap();
        assert_eq!(spilled.replica_id, other);
        assert_eq!(router.session_affinity_spillover_total(), 1);
        assert_eq!(router.session_affinity_hit_total(), 0);
    }

    #[test]
    fn cold_session_anchor_still_sticks_under_load_balancing_strategies() {
        // `least_pending` has no APC gate, so its stickiness must stay unchanged
        // even when the tracker reports a collapsed window.
        let router = Router::new();
        router.upsert_endpoint(ready_ep("qwen", 0, 8000));
        router.upsert_endpoint(ready_ep("qwen", 1, 8001));
        for id in 0..2 {
            scrape_apc(&router, "qwen", id, 0.0, 0.0, 0, 0.1);
            scrape_apc(
                &router,
                "qwen",
                id,
                4096.0,
                3686.0,
                if id == 0 { 0 } else { 5 },
                0.1,
            );
        }

        let ctx = ExecutionContext {
            session_id: Some("sess-lb".into()),
            ..Default::default()
        };
        let first = router.route(&ctx, "qwen", None).unwrap().replica_id;
        let other = if first == 0 { 1 } else { 0 };
        scrape_apc(&router, "qwen", first, 8192.0, 3686.0, 0, 0.2);
        scrape_apc(&router, "qwen", other, 8192.0, 7372.0, 0, 0.2);
        assert!(router.apc.health("qwen", first).cold);

        assert_eq!(router.route(&ctx, "qwen", None).unwrap().replica_id, first);
        assert_eq!(router.session_affinity_hit_total(), 1);
        assert_eq!(router.session_affinity_spillover_total(), 0);
    }

    #[test]
    fn full_stats_snapshot_prunes_apc_state_and_prevents_cross_instance_windows() {
        let router = Router::new();
        scrape_apc(&router, "qwen", 0, 0.0, 0.0, 0, 0.1);
        scrape_apc(&router, "qwen", 0, 4096.0, 3686.0, 0, 0.1);
        assert_eq!(router.apc_snapshot().len(), 1);

        router.replace_all_stats(Vec::new());
        assert!(router.apc_snapshot().is_empty());

        // A new engine may reuse the replica ID and larger counter values. Its
        // first scrape is only a new reference point, not a delta from the old one.
        scrape_apc(&router, "qwen", 0, 8192.0, 7372.0, 0, 0.1);
        assert_eq!(router.apc_snapshot().len(), 1);
        assert_eq!(router.apc.health("qwen", 0), ApcHealth::default());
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
    fn sse_decode_tracker_computes_tpot() {
        let mut tracker = SseDecodeTracker::default();
        let t0 = std::time::Instant::now();
        tracker.feed_at(
            b"data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"\"}}]}\n",
            t0,
        );
        tracker.feed_at(
            b"data: {\"choices\":[{\"delta\":{\"content\":\"Hi\"}}]}\n",
            t0 + std::time::Duration::from_millis(100),
        );
        tracker.feed_at(
            b"data: {\"choices\":[{\"delta\":{\"content\":\" there\"}}]}\n",
            t0 + std::time::Duration::from_millis(150),
        );
        tracker.feed_at(
            b"data: {\"choices\":[{\"delta\":{\"content\":\"!\"}}]}\n",
            t0 + std::time::Duration::from_millis(200),
        );
        assert_eq!(tracker.decode_tokens(), 2);
        let tpot = tracker
            .finish_tpot_at(t0 + std::time::Duration::from_millis(200))
            .unwrap();
        assert!((tpot - 0.05).abs() < 1e-6);
    }
}
