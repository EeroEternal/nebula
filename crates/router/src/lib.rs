use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use common::{
    EndpointInfo, EndpointStats, EndpointStatus, ExecutionContext, InferenceHint, ModelSpec,
    ReplicaRole,
};
use dashmap::DashMap;

pub mod agent_kv_dir;
pub mod args;
pub mod first_byte;
mod handlers;
pub use kv::{kv_events, kv_hash};
pub mod latency_predictor;
mod metrics;
mod pd_split;
pub mod prompt_hash;
pub mod server;
pub mod sse;
mod state;
pub mod strategy;
pub mod sync;
mod tool_pause;

use pd_split::PD_WARM_CACHE_MS;
#[cfg(test)]
use pd_split::{lookup_matched_tokens_for_router, warm_cache_key, PD_WARM_CACHE_MAX_ENTRIES};
pub use sse::{response_has_tool_calls, sse_error_frame, ToolCallScanner};
#[cfg(test)]
use tool_pause::pin_prefix_len;
use tool_pause::tool_pause_pin_base_from_env;

use strategy::{Candidate, LeastPending, RoutingStrategy, SelectionCtx};

/// KV cache usage threshold (fraction 0.0–1.0). When ALL endpoints exceed this,
/// admission control kicks in and returns Overloaded.
const KV_CACHE_OVERLOAD_THRESHOLD: f64 = 0.95;

/// Default prompt-token threshold below which `pd_split` skips controller
/// `/lookup` and routes directly to an unsaturated Decode replica (Batch 5.1,
/// aligned with Nebula KV's 256-token chunk boundary).
pub const DEFAULT_PD_BYPASS_TOKENS: usize = 256;

/// Default `NEBULA_PD_PREFILL_SPILLOVER_PENDING` (0 = disabled by default so
/// `pd_split` preserves strict Prefill/Decode stage isolation unless opted in).
pub const DEFAULT_PD_PREFILL_SPILLOVER_PENDING: u64 = 0;

/// Default TTL (ms) and capacity bound for Coding Agent `Tool-Pause` session
/// leases and session affinity (Batch 5.3).
pub const DEFAULT_TOOL_PAUSE_TTL_MS: u64 = 60_000;
pub const TOOL_PAUSE_MAX_ENTRIES: usize = 4_096;
pub const SESSION_AFFINITY_MAX_ENTRIES: usize = 4_096;
pub const DEFAULT_SESSION_AFFINITY_TTL_MS: u64 = 1_800_000;
pub const DEFAULT_SESSION_MAX_WAITING: u64 = 8;
pub const DEFAULT_PREEMPTION_WINDOW_MS: u64 = 30_000;

/// Default number of prompt tokens remembered per Tool-Pause session and pinned on
/// `tool_calls`. The pin protects the *spine* (system prompt + tool schemas), not the
/// churning tail: measured on the rig at ~0.11 MB of L1 per pinned token, so 4k tokens
/// is ~0.45 GB of a 5 GB L1 — the budget is what bounds this, not the wire format.
pub const DEFAULT_TOOL_PAUSE_PIN_TOKENS: usize = 65_536;
/// Bounded stash of session spine token ids (ids, not hashes: `/pin` takes tokens).
pub const TOOL_PAUSE_PIN_MAX_ENTRIES: usize = 1_024;

/// Tenant-scoped session key `(tenant_id, session_id)` so one tenant cannot
/// collide with, hijack, or borrow another tenant's continuation lease or
/// replica affinity.
type SessionKey = (Option<String>, String);

fn session_key(tenant_id: Option<&str>, session_id: &str) -> SessionKey {
    let tenant = tenant_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    (tenant, session_id.trim().to_string())
}

#[derive(Debug, Clone, Default)]
struct EndpointCircuitState {
    consecutive_failures: u32,
    open_until_ms: u64,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_millis() as u64
}

#[derive(Debug, Clone)]
pub enum RouteError {
    /// No ready endpoint found for the requested model.
    NoEndpoint,
    /// All endpoints are overloaded (kv_cache_usage > threshold).
    Overloaded,
}

impl std::fmt::Display for RouteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RouteError::NoEndpoint => write!(f, "no ready endpoint"),
            RouteError::Overloaded => write!(f, "all endpoints overloaded"),
        }
    }
}

#[derive(Debug)]
pub struct ReplicaInflightGuard {
    counter: Arc<AtomicU64>,
}

impl Drop for ReplicaInflightGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::Relaxed);
    }
}

pub struct Router {
    endpoints: DashMap<(String, u32), EndpointInfo>,
    stats: DashMap<(String, u32), EndpointStats>,
    /// Sliding-window preemption tracker: `(model_uid, replica_id) -> (last_total, last_increase_ms)`.
    preemption_window: DashMap<(String, u32), (u64, Option<u64>)>,
    preemption_window_ms: u64,
    session_affinity: DashMap<SessionKey, (String, u32)>,
    session_last_seen: DashMap<SessionKey, u64>,
    session_affinity_max_entries: usize,
    session_affinity_ttl_ms: u64,
    session_max_waiting: u64,
    session_affinity_spillover_total: AtomicU64,
    /// Batch 5.3: bounded single-use Tool-Pause session leases
    /// `(tenant_id, session_id) -> (model_uid, replica_id, expires_at_ms, queue_admitted)`.
    tool_pause_leases: DashMap<SessionKey, (String, u32, u64, bool)>,
    tool_pause_ttl_ms: u64,
    tool_pause_marked_total: AtomicU64,
    tool_continuation_hit_total: AtomicU64,
    /// Batch 5.4: bounded `(tenant, session) -> (first N prompt token ids, expires_at_ms)`.
    /// Captured on the request path (the only place the body still exists) so a later
    /// *server-observed* `tool_calls` can pin exactly the L1 chunks the resumed turn will
    /// re-prefill. Consumed on use; expiry is a leak guard, not the policy.
    session_prefix_ids: DashMap<SessionKey, (Vec<u32>, u64)>,
    tool_pause_pin_tokens_cap: usize,
    /// Nebula KV manager base URL for `POST /v1/kv/pin`; `None` disables Tool-Pause pinning.
    tool_pause_pin_base: Option<String>,
    tool_pause_pin_ok_total: AtomicU64,
    tool_pause_pin_failed_total: AtomicU64,
    tool_pause_pin_skipped_total: AtomicU64,
    tool_pause_pinned_tokens_total: AtomicU64,
    strategy: Box<dyn RoutingStrategy>,
    /// model_name → model_uid (e.g. "Qwen/Qwen2.5-0.5B-Instruct" → "qwen2_5_0_5b")
    model_names: DashMap<String, String>,
    /// model_uid → model_name (reverse mapping)
    model_uids_to_names: DashMap<String, String>,
    /// model_uid → OpenAI model id sent to the engine (`--served-model-name` when set).
    engine_model_ids: DashMap<String, String>,
    /// Registered alias strings per model_uid (for cleanup on spec update/delete).
    model_alias_keys: DashMap<String, Vec<String>>,
    /// Rebuildable spec projection: experimental replicas accept privileged traffic only.
    experiment_models: DashMap<String, ()>,
    /// model_uid → latest PlacementPlan.version
    plan_versions: DashMap<String, u64>,
    route_stale_stats_dropped_total: AtomicU64,
    route_circuit_skipped_total: AtomicU64,
    circuit_open_total: AtomicU64,
    hint_received_total: AtomicU64,
    hint_adopted_total: AtomicU64,
    hint_conflict_rejected_total: AtomicU64,
    hint_expired_total: AtomicU64,
    hint_stale_degraded_total: AtomicU64,
    session_affinity_hit_total: AtomicU64,
    prefix_hint_hit_total: AtomicU64,
    /// Strategy fell back to least_pending: (strategy, reason) → count.
    /// Counted so silent degradation is observable (the engine_metrics bug
    /// hid exactly this way). Reasons: no_signal / below_threshold /
    /// owner_unavailable / owner_congested.
    strategy_fallback: DashMap<(&'static str, &'static str), AtomicU64>,
    /// P1c: prefix block-hash → replica index, fed by engine KV events.
    /// Rebuildable cache — dropping it only loses routing hints.
    prefix_index: Arc<kv_events::PrefixIndex>,
    agent_branch_dir: agent_kv_dir::AgentBranchDir,
    agent_retention_sync: bool,
    agent_retention_api_key: Option<String>,
    agent_retention_sync_ok_total: AtomicU64,
    agent_retention_sync_failed_total: AtomicU64,
    min_pull_tokens: usize,
    prefix_hasher: Arc<prompt_hash::PromptHasher>,
    /// Bounded semaphore guarding `spawn_blocking` JSON-parse + BPE tokenization so
    /// large-context agent requests never stall Tokio HTTP reactor threads.
    tokenize_sem: Arc<tokio::sync::Semaphore>,
    /// P1c affinity observability: model → (lookups, hits).
    prefix_lookup: DashMap<String, (AtomicU64, AtomicU64)>,
    /// pd_split stage-pool fallbacks (empty role pool → all candidates).
    stage_prefill_fallback_total: AtomicU64,
    stage_decode_fallback_total: AtomicU64,
    /// pd_split single-mapper bottleneck protection: cold requests spilled over
    /// to idle/lighter Decode (kv_both) replicas when the Prefill pool is busy.
    stage_prefill_spillover_total: AtomicU64,
    /// pd_split Tier-1 locality: warm requests routed to a Decode replica that
    /// already holds the prefix in local GPU VRAM (skipping TCP KV shuffle).
    pd_decode_local_hit_total: AtomicU64,
    /// Minimum pending_requests across Prefill replicas before cold requests
    /// can spill over to idle Decode replicas (0 disables spillover).
    pd_prefill_spillover_pending: AtomicU64,
    /// Batch 5.1: token threshold below which `pd_split` skips controller `/lookup`
    /// and routes cold short requests directly to unsaturated Decode replicas.
    pd_bypass_tokens: usize,
    pd_short_bypass_total: AtomicU64,
    /// Minimum remote matched tokens required before `pd_split` treats a prompt
    /// as warm (`NEBULA_PD_MIN_CACHED_TOKEN_DELTA`, default 0).
    pd_min_cached_token_delta: AtomicU64,
    pd_warm_gated_total: AtomicU64,
    /// When true (`NEBULA_PD_LOCKSTEP_REVISION=1`), `pd_split` requires a complete
    /// revision (at least one Ready Prefill and one Ready Decode with matching
    /// `plan_version`) and fails closed (`None` → 503) instead of cross-version
    /// pairing or single-role fallback.
    pd_lockstep_revision: std::sync::atomic::AtomicBool,
    pd_lockstep_fail_closed_total: AtomicU64,
    /// Phase 3: lightweight online TTFT/TPOT predictor for homogeneous pools
    /// (`NEBULA_LATENCY_PREDICTOR=1`), falling back cleanly to heuristics when cold.
    latency_predictor: latency_predictor::OnlineLatencyPredictor,
    /// Phase 3 (Dynamic Symmetric P/D): CAS-versioned per-model P/D role weights
    /// synced from `/pd_roles/{deployment_id}` for zero-restart role flips and late-binding Decode.
    pd_roles: DashMap<String, common::PdRoleTable>,
    /// Per-model cross-node Shared L2 enablement (e.g. Mooncake RDMA pool).
    shared_l2_models: DashMap<String, bool>,
    /// Global default for Shared L2 routing (`NEBULA_SHARED_L2_ENABLED=1`).
    shared_l2_default: bool,
    /// Per-replica local in-flight request counter (`(model_uid, replica_id) -> count`).
    /// Overlaid immediately onto scraped `/stats/` so concurrent bursts do not pile onto
    /// a single replica during the stats scrape interval.
    replica_inflight: DashMap<(String, u32), Arc<AtomicU64>>,
    /// Batch 6.4 (Account): prefill tokens the chosen replica already held, per model.
    /// `matched_blocks * block_size` for the replica that actually served the request, so this is
    /// the conservative form of the ROI numerator - it only counts cache hits we routed to.
    saved_prefill_tokens: DashMap<String, AtomicU64>,
    /// Total tokenized prompt tokens evaluated on the routing path per model (denominator
    /// pairing with `saved_prefill_tokens` for sliding-window hit-rate PromQL).
    routed_prompt_tokens: DashMap<String, AtomicU64>,
    prefix_tuning: strategy::PrefixAffinityTuning,
    /// Stage decisions skipped for lack of fresh `/stats/` (decision → count):
    /// `short_bypass` | `prefill_spillover`. Without the node/controller scrape these
    /// decisions are impossible, and the degradation used to be invisible.
    stage_stats_missing: DashMap<&'static str, AtomicU64>,
    /// pd_split controller warm-lookup cache: (model, sha256(token_ids)) → (matched_tokens, ts).
    pd_warm_cache: DashMap<(String, [u8; 32]), (u64, u64)>,
    /// pd_split remote matched token depth keyed by (model_uid, first_block_hash) → (matched_tokens, ts),
    /// used to credit `saved_prefill_tokens` when remote KV lookup reports a warm prefix.
    pd_warm_tokens_by_prefix: DashMap<(String, [u8; 32]), (u64, u64)>,
    pd_lookup_total: AtomicU64,
    /// Set once when the cold-streak alarm has been logged for this process.
    pd_cold_streak_warned: std::sync::atomic::AtomicBool,
    pd_lookup_warm_total: AtomicU64,
    http_client: reqwest::Client,
    stats_max_age_ms: u64,
    circuit_failure_threshold: u32,
    circuit_open_ms: u64,
    endpoint_circuit: DashMap<(String, u32), EndpointCircuitState>,
    /// Rebuildable local timestamp when each `(model_uid, replica_id)` became Ready,
    /// used for slow-start cold-replica protection (`NEBULA_ENDPOINT_WARMUP_SECS`).
    endpoint_ready_since: DashMap<(String, u32), std::time::Instant>,
    endpoint_warmup_ms: AtomicU64,
    endpoint_warmup_penalty: f64,
    cold_start_ramp_applied_total: AtomicU64,
}

impl std::fmt::Debug for Router {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Router")
            .field("strategy", &self.strategy.name())
            .finish()
    }
}

fn extract_body_hints_single_pass(
    hasher: &prompt_hash::PromptHasher,
    model_uid: &str,
    model_name: Option<&str>,
    body: &[u8],
) -> Option<(Vec<u32>, Option<String>)> {
    let v: serde_json::Value = serde_json::from_slice(body).ok()?;
    let echo = v.get("echo").and_then(|e| e.as_bool()).unwrap_or(false);
    let prompt_logprobs = match v.get("prompt_logprobs") {
        Some(serde_json::Value::Bool(b)) => *b,
        Some(serde_json::Value::Number(n)) => n.as_i64().map(|k| k > 0).unwrap_or(false),
        _ => false,
    };
    if echo || prompt_logprobs {
        return None;
    }
    let cache_salt = v
        .get("cache_salt")
        .and_then(|s| s.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let is_score_payload = (v.get("items").is_some() || v.get("label_token_ids").is_some())
        && v.get("documents").is_none();
    let ids = match v.get("prompt") {
        Some(serde_json::Value::String(s)) => hasher.prompt_ids(model_uid, model_name, s),
        Some(serde_json::Value::Array(a)) => a
            .first()
            .and_then(|x| x.as_str())
            .and_then(|s| hasher.prompt_ids(model_uid, model_name, s)),
        _ if v.get("messages").is_some() => hasher.chat_ids(model_uid, model_name, &v),
        _ if is_score_payload && v.get("query").is_some() => match v.get("query")? {
            serde_json::Value::String(s) => hasher.prompt_ids(model_uid, model_name, s),
            serde_json::Value::Array(a) => {
                let ids: Vec<u32> = a
                    .iter()
                    .filter_map(|x| x.as_u64().map(|n| n as u32))
                    .collect();
                if ids.is_empty() {
                    None
                } else {
                    Some(ids)
                }
            }
            _ => None,
        },
        _ if is_score_payload && v.get("text").and_then(|t| t.as_str()).is_some() => {
            let s = v.get("text")?.as_str()?;
            hasher.prompt_ids(model_uid, model_name, s)
        }
        _ => None,
    };
    // Explicitly drop parsed JSON DOM before returning token ids.
    drop(v);
    ids.map(|toks| (toks, cache_salt))
}

impl Router {
    pub fn new() -> Arc<Self> {
        Self::with_strategy(Box::new(LeastPending))
    }

    pub fn with_strategy(strategy: Box<dyn RoutingStrategy>) -> Arc<Self> {
        tracing::info!(strategy = strategy.name(), "router initialized");
        let stats_max_age_ms = std::env::var("NEBULA_ROUTE_STATS_MAX_AGE_MS")
            .ok()
            .and_then(|v| v.parse().ok())
            .or_else(|| {
                std::env::var("NEBULA_XTRACE_METRIC_MAX_AGE_MS")
                    .ok()
                    .and_then(|v| v.parse().ok())
            })
            .unwrap_or(60_000);
        let circuit_failure_threshold = std::env::var("NEBULA_ROUTE_CIRCUIT_FAILURE_THRESHOLD")
            .ok()
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(3);
        let circuit_open_ms = std::env::var("NEBULA_ROUTE_CIRCUIT_OPEN_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(30_000);
        let pd_prefill_spillover_pending = std::env::var("NEBULA_PD_PREFILL_SPILLOVER_PENDING")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(DEFAULT_PD_PREFILL_SPILLOVER_PENDING);
        let pd_bypass_tokens = std::env::var("NEBULA_PD_BYPASS_TOKENS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(DEFAULT_PD_BYPASS_TOKENS);
        let pd_min_cached_token_delta = std::env::var("NEBULA_PD_MIN_CACHED_TOKEN_DELTA")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(0);
        let pd_lockstep_revision = std::env::var("NEBULA_PD_LOCKSTEP_REVISION")
            .ok()
            .map(|v| {
                let s = v.trim().to_ascii_lowercase();
                s == "1" || s == "true" || s == "yes"
            })
            .unwrap_or(false);
        let tool_pause_ttl_ms = std::env::var("NEBULA_TOOL_PAUSE_TTL_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(DEFAULT_TOOL_PAUSE_TTL_MS);
        let tool_pause_pin_tokens_cap = std::env::var("NEBULA_TOOL_PAUSE_PIN_TOKENS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(DEFAULT_TOOL_PAUSE_PIN_TOKENS);
        let session_affinity_max_entries = std::env::var("NEBULA_SESSION_AFFINITY_MAX_ENTRIES")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .filter(|&v| v > 0)
            .unwrap_or(SESSION_AFFINITY_MAX_ENTRIES);
        let session_affinity_ttl_ms = std::env::var("NEBULA_SESSION_AFFINITY_TTL_MS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(DEFAULT_SESSION_AFFINITY_TTL_MS);
        let session_max_waiting = std::env::var("NEBULA_SESSION_MAX_WAITING")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(DEFAULT_SESSION_MAX_WAITING);
        let preemption_window_ms = std::env::var("NEBULA_PREEMPTION_WINDOW_MS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(DEFAULT_PREEMPTION_WINDOW_MS);
        let endpoint_warmup_ms = std::env::var("NEBULA_ENDPOINT_WARMUP_SECS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(0)
            .saturating_mul(1000);
        let endpoint_warmup_penalty = std::env::var("NEBULA_ENDPOINT_WARMUP_PENALTY")
            .ok()
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v >= 0.0)
            .unwrap_or(4.0);
        let prefix_tuning = strategy::PrefixAffinityTuning::from_env();
        let tool_pause_pin_base = tool_pause_pin_base_from_env();
        if tool_pause_pin_base.is_some() {
            tracing::info!(
                cap_tokens = tool_pause_pin_tokens_cap,
                "Tool-Pause KV pinning enabled (Nebula KV manager /v1/kv/pin lease)"
            );
        }
        Arc::new(Self {
            endpoints: DashMap::new(),
            stats: DashMap::new(),
            preemption_window: DashMap::new(),
            preemption_window_ms,
            session_affinity: DashMap::new(),
            session_last_seen: DashMap::new(),
            session_affinity_max_entries,
            session_affinity_ttl_ms,
            session_max_waiting,
            session_affinity_spillover_total: AtomicU64::new(0),
            tool_pause_leases: DashMap::new(),
            tool_pause_ttl_ms,
            tool_pause_marked_total: AtomicU64::new(0),
            tool_continuation_hit_total: AtomicU64::new(0),
            session_prefix_ids: DashMap::new(),
            tool_pause_pin_tokens_cap,
            tool_pause_pin_base,
            tool_pause_pin_ok_total: AtomicU64::new(0),
            tool_pause_pin_failed_total: AtomicU64::new(0),
            tool_pause_pin_skipped_total: AtomicU64::new(0),
            tool_pause_pinned_tokens_total: AtomicU64::new(0),
            strategy,
            model_names: DashMap::new(),
            model_uids_to_names: DashMap::new(),
            engine_model_ids: DashMap::new(),
            model_alias_keys: DashMap::new(),
            experiment_models: DashMap::new(),
            plan_versions: DashMap::new(),
            route_stale_stats_dropped_total: AtomicU64::new(0),
            route_circuit_skipped_total: AtomicU64::new(0),
            circuit_open_total: AtomicU64::new(0),
            hint_received_total: AtomicU64::new(0),
            hint_adopted_total: AtomicU64::new(0),
            hint_conflict_rejected_total: AtomicU64::new(0),
            hint_expired_total: AtomicU64::new(0),
            hint_stale_degraded_total: AtomicU64::new(0),
            session_affinity_hit_total: AtomicU64::new(0),
            prefix_hint_hit_total: AtomicU64::new(0),
            strategy_fallback: DashMap::new(),
            prefix_index: kv_events::PrefixIndex::new(),
            agent_branch_dir: agent_kv_dir::AgentBranchDir::from_env(),
            agent_retention_sync: !std::env::var("NEBULA_AGENT_RETENTION_SYNC")
                .map(|v| {
                    matches!(
                        v.trim().to_ascii_lowercase().as_str(),
                        "0" | "false" | "off" | "no"
                    )
                })
                .unwrap_or(false),
            agent_retention_api_key: std::env::var("NEBULA_AGENT_RETENTION_API_KEY")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
            agent_retention_sync_ok_total: AtomicU64::new(0),
            agent_retention_sync_failed_total: AtomicU64::new(0),
            min_pull_tokens: std::env::var("NEBULA_MIN_PULL_TOKENS")
                .ok()
                .and_then(|v| v.trim().parse::<usize>().ok())
                .unwrap_or(512),
            prefix_hasher: Arc::new(prompt_hash::PromptHasher::from_env()),
            tokenize_sem: Arc::new(tokio::sync::Semaphore::new(64)),
            prefix_lookup: DashMap::new(),
            stage_prefill_fallback_total: AtomicU64::new(0),
            stage_decode_fallback_total: AtomicU64::new(0),
            stage_stats_missing: DashMap::new(),
            saved_prefill_tokens: DashMap::new(),
            routed_prompt_tokens: DashMap::new(),
            prefix_tuning,
            stage_prefill_spillover_total: AtomicU64::new(0),
            pd_decode_local_hit_total: AtomicU64::new(0),
            pd_prefill_spillover_pending: AtomicU64::new(pd_prefill_spillover_pending),
            pd_bypass_tokens,
            pd_short_bypass_total: AtomicU64::new(0),
            pd_min_cached_token_delta: AtomicU64::new(pd_min_cached_token_delta),
            pd_warm_gated_total: AtomicU64::new(0),
            pd_lockstep_revision: std::sync::atomic::AtomicBool::new(pd_lockstep_revision),
            pd_lockstep_fail_closed_total: AtomicU64::new(0),
            latency_predictor: latency_predictor::OnlineLatencyPredictor::default(),
            pd_roles: DashMap::new(),
            shared_l2_models: DashMap::new(),
            shared_l2_default: matches!(
                std::env::var("NEBULA_SHARED_L2_ENABLED")
                    .unwrap_or_default()
                    .trim()
                    .to_ascii_lowercase()
                    .as_str(),
                "1" | "true" | "yes" | "on"
            ),
            replica_inflight: DashMap::new(),
            pd_warm_cache: DashMap::new(),
            pd_warm_tokens_by_prefix: DashMap::new(),
            pd_lookup_total: AtomicU64::new(0),
            pd_cold_streak_warned: std::sync::atomic::AtomicBool::new(false),
            pd_lookup_warm_total: AtomicU64::new(0),
            http_client: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(30))
                .build()
                .unwrap_or_default(),
            stats_max_age_ms,
            circuit_failure_threshold,
            circuit_open_ms,
            endpoint_circuit: DashMap::new(),
            endpoint_ready_since: DashMap::new(),
            endpoint_warmup_ms: AtomicU64::new(endpoint_warmup_ms),
            endpoint_warmup_penalty,
            cold_start_ramp_applied_total: AtomicU64::new(0),
        })
    }

    pub fn strategy_name(&self) -> &'static str {
        self.strategy.name()
    }

    /// Access the Agent branch KV directory (compaction auto-detection & retention metrics).
    pub fn agent_branch_dir(&self) -> &agent_kv_dir::AgentBranchDir {
        &self.agent_branch_dir
    }

    /// True when background retention sync (`POST /admin/kv/retention`) is enabled.
    pub fn agent_retention_sync_enabled(&self) -> bool {
        self.agent_retention_sync
    }

    /// `(ok, failed)` counters for background `POST /admin/kv/retention` dispatches.
    pub fn agent_retention_sync_stats(&self) -> (u64, u64) {
        (
            self.agent_retention_sync_ok_total.load(Ordering::Relaxed),
            self.agent_retention_sync_failed_total
                .load(Ordering::Relaxed),
        )
    }

    /// Upsert the CAS-versioned dynamic P/D role table for a model/deployment.
    pub fn upsert_pd_roles(&self, model_uid: impl Into<String>, table: common::PdRoleTable) {
        self.pd_roles.insert(model_uid.into(), table);
    }

    /// Remove a dynamic P/D role table when deleted from MetaStore.
    pub fn remove_pd_roles(&self, model_uid: &str) {
        self.pd_roles.remove(model_uid);
    }

    /// Replace all cached dynamic P/D role tables from a full MetaStore snapshot
    /// without momentarily clearing active tables during watch resyncs.
    pub fn replace_all_pd_roles(&self, tables: Vec<(String, common::PdRoleTable)>) {
        let keep: std::collections::HashSet<String> =
            tables.iter().map(|(uid, _)| uid.clone()).collect();
        for (model_uid, table) in tables {
            self.pd_roles.insert(model_uid, table);
        }
        self.pd_roles.retain(|uid, _| keep.contains(uid));
    }

    /// Read the active dynamic P/D role table for `model_uid`, if configured.
    pub fn pd_roles_for(&self, model_uid: &str) -> Option<common::PdRoleTable> {
        self.pd_roles.get(model_uid).map(|r| r.value().clone())
    }

    /// Snapshot `(model_uid, epoch, draining_replicas)` for Prometheus `/metrics`.
    pub fn pd_roles_metrics_snapshot(&self) -> Vec<(String, u64, usize)> {
        self.pd_roles
            .iter()
            .map(|e| {
                let draining = e
                    .value()
                    .worker_weights
                    .values()
                    .filter(|w| w.draining_decode)
                    .count();
                (e.key().clone(), e.value().epoch, draining)
            })
            .collect()
    }

    /// Project a replica's effective role under a dynamic `PdRoleTable`.
    /// Returns `None` while the replica is in non-destructive `D -> P` drain or zero-weighted.
    fn effective_dynamic_pd_role(
        ep: &EndpointInfo,
        table: &common::PdRoleTable,
    ) -> Option<ReplicaRole> {
        let Some(w) = table.worker_weights.get(&ep.replica_id) else {
            return Some(ep.role);
        };
        if w.draining_decode {
            return None;
        }
        match (w.p_weight > 0, w.d_weight > 0) {
            (true, false) => Some(ReplicaRole::Prefill),
            (false, true) => Some(ReplicaRole::Decode),
            (true, true) => Some(ReplicaRole::Mixed),
            (false, false) => None,
        }
    }

    /// Late-binding Decode replica selection (`POST /internal/pd/select-decode`).
    ///
    /// Called after a Prefill replica begins its first chunk so the freshest Decode
    /// queue depth and free KV occupancy decide the Decode target without pre-binding
    /// across long Prefill queues. Respects dynamic `PdRoleTable` `D -> P` drain flags
    /// and never selects a draining or prefill-only replica.
    pub fn select_late_decode(
        &self,
        model_uid: &str,
        prompt_tokens: usize,
        exclude_replica_id: Option<u32>,
    ) -> Result<(EndpointInfo, Option<f64>, u64), RouteError> {
        let now = now_ms();
        let role_table = self.pd_roles.get(model_uid).map(|r| r.value().clone());

        let mut ready_candidates: Vec<EndpointInfo> = self
            .endpoints
            .iter()
            .filter(|e| e.key().0 == model_uid && e.value().status == EndpointStatus::Ready)
            .map(|e| e.value().clone())
            .collect();

        if ready_candidates.is_empty() {
            return Err(RouteError::NoEndpoint);
        }

        // Filter to Decode-capable replicas: prefer dynamic PdRoleTable when present,
        // otherwise fall back to static EndpointInfo.role (!= Prefill).
        let eligible: Vec<EndpointInfo> = if let Some(ref tbl) = role_table {
            ready_candidates
                .drain(..)
                .filter(|ep| {
                    tbl.worker_weights
                        .get(&ep.replica_id)
                        .map(|w| w.accepts_decode())
                        .unwrap_or(false)
                })
                .collect()
        } else {
            let decode_pool: Vec<EndpointInfo> = ready_candidates
                .iter()
                .filter(|ep| ep.role != ReplicaRole::Prefill)
                .cloned()
                .collect();
            if decode_pool.is_empty() {
                ready_candidates
            } else {
                decode_pool
            }
        };

        // Avoid co-locating with the Prefill replica when another Decode replica exists.
        let filtered: Vec<EndpointInfo> = if let Some(excl) = exclude_replica_id {
            let non_self: Vec<EndpointInfo> = eligible
                .iter()
                .filter(|ep| ep.replica_id != excl)
                .cloned()
                .collect();
            if non_self.is_empty() {
                eligible
            } else {
                non_self
            }
        } else {
            eligible
        };

        if filtered.is_empty() {
            return Err(RouteError::NoEndpoint);
        }

        let mut saw_any_circuit_ok = false;
        let mut best: Option<(f64, u32, EndpointInfo, Option<f64>, u64)> = None;
        let prompt_pressure = (prompt_tokens as f64 / 32_768.0).min(2.0);

        for ep in filtered {
            if self.is_endpoint_circuit_open(model_uid, ep.replica_id) {
                continue;
            }
            saw_any_circuit_ok = true;
            let stats = self.stats.get(&(model_uid.to_string(), ep.replica_id));
            let fresh_stats = stats
                .as_deref()
                .filter(|s| now.saturating_sub(s.last_updated_ms) <= self.stats_max_age_ms);
            let kv_usage = fresh_stats.and_then(|s| s.kv_cache_usage);
            if kv_usage.is_some_and(|u| u >= KV_CACHE_OVERLOAD_THRESHOLD) {
                continue;
            }
            let pending = fresh_stats
                .map(|s| {
                    s.pending_requests
                        .saturating_add(s.waiting_requests.unwrap_or(0))
                })
                .unwrap_or(0);
            let kv_penalty = kv_usage.unwrap_or(0.0) * (4.0 + prompt_pressure);
            let score = pending as f64 + kv_penalty;

            let replace = match &best {
                None => true,
                Some((best_score, best_rid, _, _, _)) => {
                    score < *best_score - 1e-9
                        || ((score - *best_score).abs() <= 1e-9 && ep.replica_id < *best_rid)
                }
            };
            if replace {
                best = Some((score, ep.replica_id, ep, kv_usage, pending));
            }
        }

        match best {
            Some((_, _, ep, kv_usage, pending)) => Ok((ep, kv_usage, pending)),
            None if saw_any_circuit_ok => Err(RouteError::Overloaded),
            None => Err(RouteError::NoEndpoint),
        }
    }

    /// True when the active routing strategy consumes prefix block hashes.
    #[inline]
    pub fn strategy_uses_prefix_hashes(&self) -> bool {
        matches!(
            self.strategy_name(),
            "prefix_affinity" | "predicted_ttft" | "prefix_cache_aware"
        )
    }

    pub fn set_model_shared_l2(&self, model_uid: impl Into<String>, enabled: bool) {
        self.shared_l2_models.insert(model_uid.into(), enabled);
    }

    pub fn clear_model_shared_l2(&self, model_uid: &str) {
        self.shared_l2_models.remove(model_uid);
    }

    /// Snapshot Ready endpoints for lightweight background Roofline step-stats scraping.
    pub fn ready_endpoints_snapshot(&self) -> Vec<EndpointInfo> {
        self.endpoints
            .iter()
            .filter(|e| e.value().status == EndpointStatus::Ready)
            .map(|e| e.value().clone())
            .collect()
    }

    /// Feed scraped `xengine` `GET /admin/step-stats` Roofline samples into the online
    /// `RooflineNnls` predictor so `PredictedTtft` auto-calibrates per-hardware rates.
    pub fn ingest_roofline_step_samples(
        &self,
        model_uid: &str,
        prefill_samples: &[latency_predictor::RooflinePrefillSample],
        decode_samples: &[latency_predictor::RooflineDecodeSample],
    ) {
        for &s in prefill_samples {
            self.latency_predictor
                .record_roofline_prefill_step(model_uid, s);
        }
        for &s in decode_samples {
            self.latency_predictor
                .record_roofline_decode_step(model_uid, s);
        }
    }

    /// Compute optional `x-nebula-decode-target` header for Late-Binding Decode when
    /// `pd_roles.late_decode == true` and the request is dispatched to a Prefill replica.
    pub fn late_decode_target_header(
        &self,
        model_uid: &str,
        prompt_tokens: usize,
        prefill_replica_id: u32,
    ) -> Option<String> {
        let tbl = self.pd_roles.get(model_uid)?;
        if !tbl.late_decode {
            return None;
        }
        drop(tbl);
        let (ep, _, _) = self
            .select_late_decode(model_uid, prompt_tokens, Some(prefill_replica_id))
            .ok()?;
        let base = ep.base_url.as_deref().unwrap_or("");
        if base.is_empty() {
            Some(format!("replica_id={}", ep.replica_id))
        } else {
            Some(format!(
                "replica_id={};url={}",
                ep.replica_id,
                base.trim_end_matches('/')
            ))
        }
    }

    pub fn is_shared_l2_enabled(&self, model_uid: &str) -> bool {
        self.shared_l2_models
            .get(model_uid)
            .map(|r| *r.value())
            .unwrap_or(self.shared_l2_default)
    }

    /// Return estimated L2-cached prefix tokens on `replica_id` when they exceed
    /// `NEBULA_MIN_PULL_TOKENS` (default 512), emitted as `x-nebula-kv-pull-hint`.
    /// When cross-node Shared L2 is enabled for `model_uid`, queries cluster-wide L2 depth
    /// across all replicas minus `replica_id`'s local GPU prefix match.
    pub fn l2_pull_hint_tokens(
        &self,
        model_uid: &str,
        replica_id: u32,
        prefix_hashes: &[[u8; 32]],
    ) -> Option<usize> {
        if prefix_hashes.is_empty() {
            return None;
        }
        let bs = self.effective_block_size(model_uid);
        if self.is_shared_l2_enabled(model_uid) {
            let tiered = self
                .prefix_index
                .lookup_tiered(model_uid, prefix_hashes, None);
            let local_gpu_blocks = tiered.gpu_matches.get(&replica_id).copied().unwrap_or(0);
            let cluster_l2_blocks = tiered.l2_matches.values().copied().max().unwrap_or(0);
            let pull_blocks = cluster_l2_blocks.saturating_sub(local_gpu_blocks);
            let pull_tokens = pull_blocks.saturating_mul(bs);
            return (pull_tokens >= self.min_pull_tokens).then_some(pull_tokens);
        }
        let allowed = [replica_id];
        let tiered = self
            .prefix_index
            .lookup_tiered(model_uid, prefix_hashes, Some(&allowed));
        let local_gpu_blocks = tiered.gpu_matches.get(&replica_id).copied().unwrap_or(0);
        let l2_blocks = tiered.l2_matches.get(&replica_id).copied().unwrap_or(0);
        let pull_blocks = l2_blocks.saturating_sub(local_gpu_blocks);
        let l2_tokens = pull_blocks.saturating_mul(bs);
        (l2_tokens >= self.min_pull_tokens).then_some(l2_tokens)
    }

    /// Format `x-nebula-kv-pull-hint` header value (`"tokens=<N>;source=shared_l2"` when
    /// cross-node Shared L2 is enabled, or `"<N>"` for single-node local L2).
    pub fn l2_pull_hint_header(
        &self,
        model_uid: &str,
        replica_id: u32,
        prefix_hashes: &[[u8; 32]],
    ) -> Option<String> {
        let tokens = self.l2_pull_hint_tokens(model_uid, replica_id, prefix_hashes)?;
        if self.is_shared_l2_enabled(model_uid) {
            Some(format!("tokens={tokens};source=shared_l2"))
        } else {
            Some(tokens.to_string())
        }
    }

    /// Observe one turn of an Agent branch and asynchronously sync `branch_release`
    /// followed sequentially by `branch_acquire` to `xengine` `POST /admin/kv/retention`.
    #[allow(clippy::too_many_arguments)]
    pub fn observe_agent_branch_turn(
        self: &Arc<Self>,
        tenant_id: Option<&str>,
        session_id: &str,
        branch_id: Option<&str>,
        branch_finish: bool,
        target_endpoint: &str,
        prefix_hashes: &[[u8; 32]],
        forwarded_authorization: Option<&str>,
    ) -> agent_kv_dir::BranchTransition {
        let external_u64: Vec<u64> = prefix_hashes
            .iter()
            .map(|h| u64::from_be_bytes(crate::kv_hash::external(h)))
            .collect();
        let transition = self.agent_branch_dir.observe_turn(
            tenant_id,
            session_id,
            branch_id,
            branch_finish,
            target_endpoint,
            &external_u64,
            now_ms(),
        );
        if self.agent_retention_sync
            && (transition.release.is_some() || transition.acquire.is_some())
        {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let router = Arc::clone(self);
                let rel_opt = transition.release.clone();
                let acq_opt = transition.acquire.clone();
                let auth_header: Option<String> = self
                    .agent_retention_api_key
                    .as_ref()
                    .map(|k| format!("Bearer {k}"))
                    .or_else(|| {
                        forwarded_authorization
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                    });
                // Execute `branch_release` strictly before `branch_acquire` inside one task
                // so network jitter can never reorder compaction releases behind new acquires.
                handle.spawn(async move {
                    let mut calls: Vec<(&'static str, String, serde_json::Value)> =
                        Vec::with_capacity(2);
                    if let Some(rel) = rel_opt {
                        calls.push((
                            "branch_release",
                            format!("{}/admin/kv/retention", rel.endpoint_base_url),
                            serde_json::json!({
                                "op": "branch_release",
                                "branch_id": rel.branch_key,
                                "block_hashes": agent_kv_dir::format_external_hashes_hex(&rel.block_hashes),
                            }),
                        ));
                    }
                    if let Some(acq) = acq_opt {
                        calls.push((
                            "branch_acquire",
                            format!("{}/admin/kv/retention", acq.endpoint_base_url),
                            serde_json::json!({
                                "op": "branch_acquire",
                                "branch_id": acq.branch_key,
                                "block_hashes": agent_kv_dir::format_external_hashes_hex(&acq.block_hashes),
                                "ttl_ms": acq.ttl_ms,
                            }),
                        ));
                    }
                    for (op_name, url, body) in calls {
                        let mut req = router
                            .http_client
                            .post(&url)
                            .header(common::HEADER_INTERNAL_AUTH, "1")
                            .json(&body)
                            .timeout(Duration::from_millis(2_000));
                        if let Some(ref auth) = auth_header {
                            req = req.header(reqwest::header::AUTHORIZATION, auth);
                        }
                        match req.send().await {
                            Ok(resp) if resp.status().is_success() => {
                                router
                                    .agent_retention_sync_ok_total
                                    .fetch_add(1, Ordering::Relaxed);
                            }
                            Ok(resp) => {
                                let status = resp.status();
                                router
                                    .agent_retention_sync_failed_total
                                    .fetch_add(1, Ordering::Relaxed);
                                tracing::warn!(
                                    op = op_name,
                                    url = %url,
                                    status = %status,
                                    "agent KV retention sync rejected by engine"
                                );
                            }
                            Err(err) => {
                                router
                                    .agent_retention_sync_failed_total
                                    .fetch_add(1, Ordering::Relaxed);
                                tracing::warn!(
                                    op = op_name,
                                    url = %url,
                                    error = %err,
                                    "agent KV retention sync request failed"
                                );
                            }
                        }
                    }
                });
            }
        }
        transition
    }

    pub fn replace_all_endpoints(&self, infos: Vec<EndpointInfo>) {
        let keep: std::collections::HashSet<(String, u32)> = infos
            .iter()
            .map(|i| (i.model_uid.clone(), i.replica_id))
            .collect();
        self.endpoint_ready_since.retain(|k, _| keep.contains(k));
        self.endpoints.clear();
        let now_inst = std::time::Instant::now();
        for info in infos {
            let key = (info.model_uid.clone(), info.replica_id);
            if info.status == EndpointStatus::Ready {
                self.endpoint_ready_since
                    .entry(key.clone())
                    .or_insert(now_inst);
            } else {
                self.endpoint_ready_since.remove(&key);
            }
            self.endpoints.insert(key, info);
        }
        self.session_affinity.clear();
        self.session_last_seen.clear();
        self.tool_pause_leases.clear();
        self.session_prefix_ids.clear();
    }

    pub fn upsert_endpoint(&self, info: EndpointInfo) {
        let key = (info.model_uid.clone(), info.replica_id);
        let mut reset_warmup = false;
        if let Some(old) = self.endpoints.get(&key) {
            if old.base_url != info.base_url {
                self.endpoint_circuit.remove(&key);
                reset_warmup = true;
            }
            if old.status != EndpointStatus::Ready && info.status == EndpointStatus::Ready {
                reset_warmup = true;
            }
        }
        if info.status == EndpointStatus::Ready {
            if reset_warmup {
                self.endpoint_ready_since
                    .insert(key.clone(), std::time::Instant::now());
            } else {
                self.endpoint_ready_since
                    .entry(key.clone())
                    .or_insert_with(std::time::Instant::now);
            }
        } else {
            self.endpoint_ready_since.remove(&key);
        }
        self.endpoints.insert(key, info);
    }

    pub fn remove_endpoint(&self, model_uid: &str, replica_id: u32) {
        let key = (model_uid.to_string(), replica_id);
        self.endpoints.remove(&key);
        self.endpoint_ready_since.remove(&key);
    }

    /// Configure cold-start slow-start warmup window in milliseconds (0 disables).
    pub fn set_endpoint_warmup_ms(&self, warmup_ms: u64) {
        self.endpoint_warmup_ms.store(warmup_ms, Ordering::Relaxed);
    }

    pub fn cold_start_ramp_applied_total(&self) -> u64 {
        self.cold_start_ramp_applied_total.load(Ordering::Relaxed)
    }

    fn compute_cold_start_penalties(
        &self,
        candidates_data: &[(EndpointInfo, Option<EndpointStats>)],
    ) -> Option<std::collections::HashMap<u32, f64>> {
        let warmup_ms = self.endpoint_warmup_ms.load(Ordering::Relaxed);
        if warmup_ms == 0 || self.endpoint_warmup_penalty <= 0.0 || candidates_data.len() <= 1 {
            return None;
        }
        let now_inst = std::time::Instant::now();
        let warmup_f = warmup_ms as f64;
        let mut penalties = std::collections::HashMap::new();
        for (ep, _) in candidates_data {
            let key = (ep.model_uid.clone(), ep.replica_id);
            if let Some(since) = self.endpoint_ready_since.get(&key) {
                let elapsed_ms = now_inst.saturating_duration_since(*since).as_millis() as f64;
                if elapsed_ms < warmup_f {
                    let frac = (1.0 - elapsed_ms / warmup_f).clamp(0.0, 1.0);
                    let penalty = self.endpoint_warmup_penalty * frac;
                    if penalty > 1e-6 {
                        penalties.insert(ep.replica_id, penalty);
                    }
                }
            }
        }
        if penalties.is_empty() {
            None
        } else {
            // Only apply ramp when at least one peer is already warmed up, so a brand-new
            // cluster where all replicas start simultaneously still distributes normally.
            if penalties.len() == candidates_data.len() {
                None
            } else {
                self.cold_start_ramp_applied_total
                    .fetch_add(1, Ordering::Relaxed);
                Some(penalties)
            }
        }
    }

    pub fn upsert_stats(&self, stats: EndpointStats) {
        let key = (stats.model_uid.clone(), stats.replica_id);
        if let Some(cur_total) = stats.num_preemptions_total {
            let ts = stats.last_updated_ms;
            let prev = self.preemption_window.get(&key).map(|e| *e.value());
            let next_state = match prev {
                // First observation establishes baseline so historical lifetime
                // preemptions from days ago do not permanently penalize a replica.
                None => (cur_total, None),
                Some((prev_total, _)) if cur_total > prev_total => (cur_total, Some(ts)),
                Some((prev_total, prev_inc)) if cur_total == prev_total => {
                    let active_inc = prev_inc
                        .filter(|&inc_ts| ts.saturating_sub(inc_ts) < self.preemption_window_ms);
                    (cur_total, active_inc)
                }
                // Counter decreased (engine restarted): reset baseline cleanly.
                Some(_) => (cur_total, (cur_total > 0).then_some(ts)),
            };
            self.preemption_window.insert(key.clone(), next_state);
        }
        self.stats.insert(key, stats);
    }

    pub fn remove_stats(&self, model_uid: &str, replica_id: u32) {
        let key = (model_uid.to_string(), replica_id);
        self.stats.remove(&key);
        self.preemption_window.remove(&key);
    }

    pub fn replace_all_stats(&self, items: Vec<EndpointStats>) {
        let keep: std::collections::HashSet<(String, u32)> = items
            .iter()
            .map(|s| (s.model_uid.clone(), s.replica_id))
            .collect();
        self.preemption_window.retain(|k, _| keep.contains(k));
        self.stats.clear();
        for stats in items {
            self.upsert_stats(stats);
        }
    }

    fn is_actively_preempting(&self, model_uid: &str, replica_id: u32, now_ms: u64) -> bool {
        if self.preemption_window_ms == 0 {
            return false;
        }
        self.preemption_window
            .get(&(model_uid.to_string(), replica_id))
            .and_then(|e| e.value().1)
            .is_some_and(|inc_ts| now_ms.saturating_sub(inc_ts) < self.preemption_window_ms)
    }

    pub fn route_stale_stats_dropped_total(&self) -> u64 {
        self.route_stale_stats_dropped_total.load(Ordering::Relaxed)
    }

    pub fn route_circuit_skipped_total(&self) -> u64 {
        self.route_circuit_skipped_total.load(Ordering::Relaxed)
    }

    pub fn circuit_open_total(&self) -> u64 {
        self.circuit_open_total.load(Ordering::Relaxed)
    }

    pub fn hint_received_total(&self) -> u64 {
        self.hint_received_total.load(Ordering::Relaxed)
    }

    pub fn hint_adopted_total(&self) -> u64 {
        self.hint_adopted_total.load(Ordering::Relaxed)
    }

    pub fn hint_conflict_rejected_total(&self) -> u64 {
        self.hint_conflict_rejected_total.load(Ordering::Relaxed)
    }

    pub fn hint_expired_total(&self) -> u64 {
        self.hint_expired_total.load(Ordering::Relaxed)
    }

    pub fn hint_stale_degraded_total(&self) -> u64 {
        self.hint_stale_degraded_total.load(Ordering::Relaxed)
    }

    pub fn session_affinity_hit_total(&self) -> u64 {
        self.session_affinity_hit_total.load(Ordering::Relaxed)
    }

    pub fn prefix_hint_hit_total(&self) -> u64 {
        self.prefix_hint_hit_total.load(Ordering::Relaxed)
    }

    pub fn strategy_fallback_total(&self, strategy: &'static str, reason: &'static str) -> u64 {
        self.strategy_fallback
            .get(&(strategy, reason))
            .map(|c| c.value().load(Ordering::Relaxed))
            .unwrap_or(0)
    }

    pub fn prefix_index(&self) -> &Arc<kv_events::PrefixIndex> {
        &self.prefix_index
    }

    /// Live prefix-index entry count (routing hints learned from KV events).
    pub fn prefix_index_entries(&self) -> usize {
        self.prefix_index.entries()
    }

    /// Stale snapshot/delta mutations dropped by prefix-index watermark protection.
    pub fn prefix_index_stale_dropped_total(&self) -> u64 {
        self.prefix_index.stale_dropped_total()
    }

    /// Affinity lookup/hit counters per model, for /metrics and BFF.
    pub fn prefix_lookup_stats(&self) -> Vec<(String, u64, u64)> {
        self.prefix_lookup
            .iter()
            .map(|e| {
                let (l, h) = e.value();
                (
                    e.key().clone(),
                    l.load(Ordering::Relaxed),
                    h.load(Ordering::Relaxed),
                )
            })
            .collect()
    }

    pub fn stage_fallback_total(&self, stage: &'static str) -> u64 {
        match stage {
            "decode" => self.stage_decode_fallback_total.load(Ordering::Relaxed),
            _ => self.stage_prefill_fallback_total.load(Ordering::Relaxed),
        }
    }

    /// Prefill tokens saved by cache hits for `model_uid` (Batch 6.4).
    pub fn saved_prefill_tokens(&self, model_uid: &str) -> u64 {
        self.saved_prefill_tokens
            .get(model_uid)
            .map(|e| e.value().load(Ordering::Relaxed))
            .unwrap_or(0)
    }

    /// Per-model saved-token counters, for `/metrics`.
    pub fn saved_prefill_tokens_by_model(&self) -> Vec<(String, u64)> {
        self.saved_prefill_tokens
            .iter()
            .map(|e| (e.key().clone(), e.value().load(Ordering::Relaxed)))
            .collect()
    }

    fn record_saved_prefill_tokens(&self, model_uid: &str, tokens: u64) {
        if tokens == 0 {
            return;
        }
        self.saved_prefill_tokens
            .entry(model_uid.to_string())
            .or_insert_with(|| AtomicU64::new(0))
            .fetch_add(tokens, Ordering::Relaxed);
    }

    /// Tokenized prompt tokens evaluated on the routing path for `model_uid`.
    pub fn routed_prompt_tokens(&self, model_uid: &str) -> u64 {
        self.routed_prompt_tokens
            .get(model_uid)
            .map(|e| e.value().load(Ordering::Relaxed))
            .unwrap_or(0)
    }

    /// Per-model routed prompt token counters (denominator for sliding-window hit rate).
    pub fn routed_prompt_tokens_by_model(&self) -> Vec<(String, u64)> {
        self.routed_prompt_tokens
            .iter()
            .map(|e| (e.key().clone(), e.value().load(Ordering::Relaxed)))
            .collect()
    }

    fn record_routed_prompt_tokens(&self, model_uid: &str, tokens: u64) {
        if tokens == 0 {
            return;
        }
        self.routed_prompt_tokens
            .entry(model_uid.to_string())
            .or_insert_with(|| AtomicU64::new(0))
            .fetch_add(tokens, Ordering::Relaxed);
    }

    /// Sticky session turns that escaped an overloaded or congested anchor replica.
    pub fn session_affinity_spillover_total(&self) -> u64 {
        self.session_affinity_spillover_total
            .load(Ordering::Relaxed)
    }

    /// Count of stage decisions skipped for lack of fresh `/stats/` (`decision`, count).
    pub fn stage_stats_missing(&self, decision: &str) -> u64 {
        self.stage_stats_missing
            .get(decision)
            .map(|e| e.value().load(Ordering::Relaxed))
            .unwrap_or(0)
    }

    fn note_stage_stats_missing(&self, decision: &'static str) {
        self.stage_stats_missing
            .entry(decision)
            .or_insert_with(|| AtomicU64::new(0))
            .fetch_add(1, Ordering::Relaxed);
    }

    pub fn stage_prefill_spillover_total(&self) -> u64 {
        self.stage_prefill_spillover_total.load(Ordering::Relaxed)
    }

    pub fn pd_decode_local_hit_total(&self) -> u64 {
        self.pd_decode_local_hit_total.load(Ordering::Relaxed)
    }

    pub fn pd_short_bypass_total(&self) -> u64 {
        self.pd_short_bypass_total.load(Ordering::Relaxed)
    }

    pub fn tool_pause_marked_total(&self) -> u64 {
        self.tool_pause_marked_total.load(Ordering::Relaxed)
    }

    pub fn tool_continuation_hit_total(&self) -> u64 {
        self.tool_continuation_hit_total.load(Ordering::Relaxed)
    }

    pub fn set_pd_prefill_spillover_pending(&self, threshold: u64) {
        self.pd_prefill_spillover_pending
            .store(threshold, Ordering::Relaxed);
    }

    fn insert_session_affinity(&self, key: SessionKey, model_uid: String, replica_id: u32) {
        self.insert_session_affinity_at(key, model_uid, replica_id, now_ms());
    }

    fn insert_session_affinity_at(
        &self,
        key: SessionKey,
        model_uid: String,
        replica_id: u32,
        now: u64,
    ) {
        let cap = self.session_affinity_max_entries.max(1);
        if self.session_affinity.len() >= cap && !self.session_affinity.contains_key(&key) {
            if self.session_affinity_ttl_ms > 0 {
                let ttl = self.session_affinity_ttl_ms;
                let expired_keys: Vec<SessionKey> = self
                    .session_last_seen
                    .iter()
                    .filter(|e| now.saturating_sub(*e.value()) >= ttl)
                    .map(|e| e.key().clone())
                    .collect();
                for k in expired_keys {
                    self.session_affinity.remove(&k);
                    self.session_last_seen.remove(&k);
                }
            }
            while self.session_affinity.len() >= cap {
                // Evict the oldest-accessed entry (approximate LRU) rather than an
                // arbitrary DashMap shard bucket; bind `evict_key` before `remove`
                // so read guards are dropped before acquiring shard write locks.
                let evict_key = self
                    .session_affinity
                    .iter()
                    .min_by_key(|e| {
                        self.session_last_seen
                            .get(e.key())
                            .map(|ts| *ts.value())
                            .unwrap_or(0)
                    })
                    .map(|e| e.key().clone());
                let Some(evict_key) = evict_key else {
                    break;
                };
                self.session_affinity.remove(&evict_key);
                self.session_last_seen.remove(&evict_key);
            }
        }
        self.session_affinity
            .insert(key.clone(), (model_uid, replica_id));
        self.session_last_seen.insert(key, now);
    }

    /// Live index entries per model (metrics scrapes only, O(n)).
    pub fn prefix_index_entries_by_model(&self) -> std::collections::HashMap<String, usize> {
        self.prefix_index.entries_by_model()
    }

    /// True when the request asks for prompt-position logits (`echo: true` or
    /// `prompt_logprobs > 0`).
    ///
    /// Per TokenSpeed `scheduler.md` §1 ("What the probe may claim"):
    /// cached KV blocks carry no logits, so a request returning prompt logprobs
    /// must recompute prompt positions as ordinary prefill input (`max_cached_prefix_tokens = 0`),
    /// and in disaggregated `pd_split` the Decode role never computes prompt
    /// logprobs (only the Prefill node returns them).
    pub fn body_requires_prompt_logits(body: &[u8]) -> bool {
        let Ok(v) = serde_json::from_slice::<serde_json::Value>(body) else {
            return false;
        };
        let echo = v.get("echo").and_then(|e| e.as_bool()).unwrap_or(false);
        let prompt_logprobs = match v.get("prompt_logprobs") {
            Some(serde_json::Value::Bool(b)) => *b,
            Some(serde_json::Value::Number(n)) => n.as_i64().map(|k| k > 0).unwrap_or(false),
            _ => false,
        };
        echo || prompt_logprobs
    }

    /// Route hints for a request body: prefix hashes (prefix_affinity index /
    /// pd_split warm decisions) plus the pd_split controller warm signal.
    /// Tokenizes the body at most once so chat template rendering and BPE
    /// encoding are never duplicated on the request path.
    ///
    /// When a `session_id` is present this also stashes the bounded, chunk-aligned spine
    /// prefix for Tool-Pause pinning — this is the only point where the prompt is tokenized
    /// and the body still exists (see [`Self::remember_session_prefix`]).
    pub async fn body_route_hints(
        &self,
        model_uid: &str,
        body: &[u8],
        tenant_id: Option<&str>,
        session_id: Option<&str>,
    ) -> (Option<Vec<[u8; 32]>>, bool) {
        self.body_route_hints_with_agent(model_uid, body, tenant_id, session_id, false)
            .await
    }

    /// Route hints with an optional `force_prefix_hash` override (used when Agent branch
    /// lifecycle headers are present so compaction detection & retention sync remain active
    /// even under `least_pending` on non-PD replicated deployments).
    pub async fn body_route_hints_with_agent(
        &self,
        model_uid: &str,
        body: &[u8],
        tenant_id: Option<&str>,
        session_id: Option<&str>,
        force_prefix_hash: bool,
    ) -> (Option<Vec<[u8; 32]>>, bool) {
        let has_roles = self.model_has_role_pools(model_uid);
        if !self.strategy_uses_prefix_hashes() && !has_roles && !force_prefix_hash {
            return (None, false);
        }
        let model_name = self
            .model_uids_to_names
            .get(model_uid)
            .map(|e| e.value().clone());
        // Single-pass JSON parse + tokenization; offload bodies >= 4 KiB to spawn_blocking
        // behind `tokenize_sem` and drop `serde_json::Value` immediately before returning.
        let parsed = if body.len() >= 4096 {
            let permit = self.tokenize_sem.clone().acquire_owned().await.ok();
            let body_owned = body.to_vec();
            let hasher = Arc::clone(&self.prefix_hasher);
            let uid_owned = model_uid.to_string();
            let res = tokio::task::spawn_blocking(move || {
                let out = extract_body_hints_single_pass(
                    &hasher,
                    &uid_owned,
                    model_name.as_deref(),
                    &body_owned,
                );
                drop(body_owned);
                out
            })
            .await
            .ok()
            .flatten();
            drop(permit);
            res
        } else {
            extract_body_hints_single_pass(
                &self.prefix_hasher,
                model_uid,
                model_name.as_deref(),
                body,
            )
        };
        let Some((ids, cache_salt)) = parsed else {
            return (None, false);
        };
        self.record_routed_prompt_tokens(model_uid, ids.len() as u64);
        self.remember_session_prefix(tenant_id, session_id, &ids);
        let block_size = self.effective_block_size(model_uid);
        let hashes =
            kv_hash::compute_block_hashes_with_salt(&ids, block_size, cache_salt.as_deref());
        let warm = if has_roles {
            let matched = self.controller_warm_tokens(model_uid, &ids).await;
            drop(ids);
            self.evaluate_pd_warm_threshold(model_uid, hashes.first().copied(), matched)
        } else {
            drop(ids);
            false
        };
        (Some(hashes), warm)
    }

    /// Extract optional vLLM-compatible `cache_salt` from a JSON request body.
    ///
    /// When present and non-empty, `kv_hash::compute_block_hashes_with_salt`
    /// mixes `(("cache_salt", salt),)` into block 0 so Router prefix hashes
    /// remain bit-for-bit aligned with vLLM's tenant-isolated KV events.
    pub fn body_cache_salt(body: &[u8]) -> Option<String> {
        let v: serde_json::Value = serde_json::from_slice(body).ok()?;
        v.get("cache_salt")
            .and_then(|s| s.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    }

    /// Effective KV block size for `model_uid`: explicit model spec override takes
    /// precedence, followed by the engine-advertised `block_size` observed via
    /// `BlockStored` KV events (e.g. 128 for xengine DeepSeek-V4.1), falling back to
    /// `DEFAULT_BLOCK_SIZE` (16).
    pub fn effective_block_size(&self, model_uid: &str) -> usize {
        if self.prefix_hasher.has_model_block_size(model_uid) {
            return self.prefix_hasher.block_size_for(model_uid);
        }
        self.prefix_index
            .observed_block_size(model_uid)
            .unwrap_or_else(|| self.prefix_hasher.block_size_for(model_uid))
    }

    pub fn set_pd_min_cached_token_delta(&self, delta: u64) {
        self.pd_min_cached_token_delta
            .store(delta, Ordering::Relaxed);
    }

    pub fn pd_warm_gated_total(&self) -> u64 {
        self.pd_warm_gated_total.load(Ordering::Relaxed)
    }

    pub fn set_pd_lockstep_revision(&self, enabled: bool) {
        self.pd_lockstep_revision.store(enabled, Ordering::Relaxed);
    }

    pub fn pd_lockstep_fail_closed_total(&self) -> u64 {
        self.pd_lockstep_fail_closed_total.load(Ordering::Relaxed)
    }

    pub fn latency_predictor(&self) -> &latency_predictor::OnlineLatencyPredictor {
        &self.latency_predictor
    }

    pub fn record_latency_sample(
        &self,
        model_uid: &str,
        features: latency_predictor::LatencyFeatures,
        ttft_ms: Option<f64>,
        tpot_ms: Option<f64>,
    ) {
        self.latency_predictor
            .record_sample(model_uid, features, ttft_ms, tpot_ms);
    }

    /// Returns `true` when `model_uid` has at least one Ready endpoint with fresh
    /// `/stats/` and **every** such endpoint is saturated (`pending_requests >= max_pending`
    /// when `max_pending > 0`, or `kv_cache_usage >= max_kv_usage` when `max_kv_usage > 0.0`).
    /// Used by Gateway ingress backpressure to hold requests in the centralized
    /// fair queue and prevent Scheduling Regret.
    pub fn is_model_pool_saturated(
        &self,
        model_uid: &str,
        max_pending: u64,
        max_kv_usage: f64,
    ) -> bool {
        if max_pending == 0 && max_kv_usage <= 0.0 {
            return false;
        }
        let resolved = self.resolve_model(model_uid);
        let now = now_ms();
        let mut saw_fresh = false;
        for entry in self.endpoints.iter() {
            let ep = entry.value();
            if ep.model_uid != resolved || ep.status != EndpointStatus::Ready {
                continue;
            }
            let Some(st) = self.stats.get(&(ep.model_uid.clone(), ep.replica_id)) else {
                continue;
            };
            let st = st.value();
            if now.saturating_sub(st.last_updated_ms) > self.stats_max_age_ms {
                continue;
            }
            saw_fresh = true;
            let pending_sat = max_pending > 0 && st.pending_requests >= max_pending;
            let kv_sat = max_kv_usage > 0.0 && st.kv_cache_usage.unwrap_or(0.0) >= max_kv_usage;
            if !pending_sat && !kv_sat {
                return false;
            }
        }
        saw_fresh
    }

    /// Gate `pd_split` remote warm decisions on `minCachedTokenDelta` so tiny
    /// shared-store matches do not trigger cross-node KV fetch overhead.
    pub(crate) fn evaluate_pd_warm_threshold(
        &self,
        model_uid: &str,
        first_hash: Option<[u8; 32]>,
        matched: u64,
    ) -> bool {
        let min_delta = self.pd_min_cached_token_delta.load(Ordering::Relaxed);
        if matched > 0 && matched >= min_delta {
            if let Some(first_h) = first_hash {
                self.record_pd_warm_prefix_tokens(model_uid, first_h, matched);
            }
            true
        } else {
            if matched > 0 {
                self.pd_warm_gated_total.fetch_add(1, Ordering::Relaxed);
                tracing::debug!(
                    model_uid = %model_uid,
                    matched,
                    min_delta,
                    "pd_split remote warm hit below minCachedTokenDelta; treating as cold"
                );
            }
            false
        }
    }

    /// Extract token IDs for an OpenAI-style or SGLang `/v1/score` body
    /// (`/v1/completions` `prompt`, `/v1/chat/completions` `messages` rendered
    /// with the model's chat template, or `/v1/score` `query` / `text` shared
    /// context when accompanied by `items` or `label_token_ids`). `/v1/rerank`
    /// bodies (`{"query", "documents"}`) are intentionally excluded.
    pub fn body_token_ids(&self, model_uid: &str, body: &[u8]) -> Option<Vec<u32>> {
        let v: serde_json::Value = serde_json::from_slice(body).ok()?;
        let name = self
            .model_uids_to_names
            .get(model_uid)
            .map(|e| e.value().clone());
        let is_score_payload = (v.get("items").is_some() || v.get("label_token_ids").is_some())
            && v.get("documents").is_none();
        match v.get("prompt") {
            Some(serde_json::Value::String(s)) => {
                self.prefix_hasher.prompt_ids(model_uid, name.as_deref(), s)
            }
            Some(serde_json::Value::Array(a)) => a
                .first()
                .and_then(|x| x.as_str())
                .and_then(|s| self.prefix_hasher.prompt_ids(model_uid, name.as_deref(), s)),
            _ if v.get("messages").is_some() => {
                self.prefix_hasher.chat_ids(model_uid, name.as_deref(), &v)
            }
            _ if is_score_payload && v.get("query").is_some() => match v.get("query")? {
                serde_json::Value::String(s) => {
                    self.prefix_hasher.prompt_ids(model_uid, name.as_deref(), s)
                }
                serde_json::Value::Array(a) => {
                    let ids: Vec<u32> = a
                        .iter()
                        .filter_map(|x| x.as_u64().map(|n| n as u32))
                        .collect();
                    if ids.is_empty() {
                        None
                    } else {
                        Some(ids)
                    }
                }
                _ => None,
            },
            _ if is_score_payload && v.get("text").and_then(|t| t.as_str()).is_some() => {
                let s = v.get("text")?.as_str()?;
                self.prefix_hasher.prompt_ids(model_uid, name.as_deref(), s)
            }
            _ => None,
        }
    }

    pub fn record_endpoint_success(&self, model_uid: &str, replica_id: u32) {
        self.endpoint_circuit
            .remove(&(model_uid.to_string(), replica_id));
    }

    pub fn record_endpoint_failure(&self, model_uid: &str, replica_id: u32) {
        let key = (model_uid.to_string(), replica_id);
        let now = now_ms();
        let mut entry = self.endpoint_circuit.entry(key).or_default();

        if entry.open_until_ms > now {
            return;
        }

        entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
        if entry.consecutive_failures >= self.circuit_failure_threshold {
            entry.consecutive_failures = 0;
            entry.open_until_ms = now.saturating_add(self.circuit_open_ms);
            self.circuit_open_total.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn is_endpoint_circuit_open(&self, model_uid: &str, replica_id: u32) -> bool {
        let now = now_ms();
        if let Some(entry) = self
            .endpoint_circuit
            .get(&(model_uid.to_string(), replica_id))
        {
            let open = entry.open_until_ms > now;
            if !open {
                drop(entry);
                self.endpoint_circuit
                    .remove(&(model_uid.to_string(), replica_id));
            }
            return open;
        }
        false
    }

    /// Register a bidirectional model_uid ↔ model_name mapping.
    pub fn set_model_mapping(&self, model_uid: &str, model_name: &str) {
        if !common::autotune::is_experiment_uid(model_uid)
            && !self.experiment_models.contains_key(model_uid)
        {
            self.model_names
                .insert(model_name.to_string(), model_uid.to_string());
        }
        self.model_uids_to_names
            .insert(model_uid.to_string(), model_name.to_string());
        if !self.engine_model_ids.contains_key(model_uid) {
            self.engine_model_ids
                .insert(model_uid.to_string(), model_name.to_string());
        }
    }

    fn register_model_alias(&self, model_uid: &str, alias: &str) {
        if alias.is_empty()
            || alias == model_uid
            || common::autotune::is_experiment_uid(model_uid)
            || self.experiment_models.contains_key(model_uid)
        {
            return;
        }
        self.model_names
            .insert(alias.to_string(), model_uid.to_string());
        self.model_alias_keys
            .entry(model_uid.to_string())
            .or_default()
            .push(alias.to_string());
    }

    /// Sync aliases from `/models/{uid}/spec` (model_name, served_model_name, model_path).
    pub fn register_model_spec(&self, spec: &ModelSpec) {
        self.clear_model_mappings(&spec.model_uid);
        let isolated = common::autotune::is_experiment_uid(&spec.model_uid)
            || spec.labels.contains_key(common::autotune::EXPERIMENT_LABEL);
        if isolated {
            self.experiment_models.insert(spec.model_uid.clone(), ());
            // Experimental replicas share weights, never production name aliases.
            self.model_uids_to_names
                .insert(spec.model_uid.clone(), spec.model_name.clone());
        } else {
            self.set_model_mapping(&spec.model_uid, &spec.model_name);
        }

        let engine_id = spec
            .config
            .as_ref()
            .and_then(|c| c.served_model_name.as_deref())
            .unwrap_or(spec.model_name.as_str());
        self.engine_model_ids
            .insert(spec.model_uid.clone(), engine_id.to_string());
        if !isolated && engine_id != spec.model_name {
            self.register_model_alias(&spec.model_uid, engine_id);
        }

        if let Some(bs) = spec
            .config
            .as_ref()
            .and_then(|c| c.block_size)
            .filter(|&bs| bs > 0)
        {
            self.prefix_hasher
                .set_model_block_size(&spec.model_uid, bs as usize);
        }
        if let Some(mode) = spec
            .config
            .as_ref()
            .and_then(|c| c.tokenizer_mode.as_deref())
        {
            self.prefix_hasher
                .set_model_tokenizer_mode(&spec.model_uid, mode);
        }

        if let Some(path) = spec.model_path.as_deref().filter(|_| !isolated) {
            self.register_model_alias(&spec.model_uid, path);
            if let Some(base) = path.rsplit('/').next() {
                if !base.is_empty() && base != path {
                    self.register_model_alias(&spec.model_uid, base);
                }
            }
        }
    }

    /// Remove all name aliases registered for a model (spec deleted).
    pub fn clear_model_mappings(&self, model_uid: &str) {
        self.experiment_models.remove(model_uid);
        if let Some((_, keys)) = self.model_alias_keys.remove(model_uid) {
            for key in keys {
                // Compare via a cloned value so the read guard is dropped
                // before remove — get+remove on the same key deadlocks the
                // shard (this exact bug froze the router on spec update).
                let owned = self.model_names.get(&key).map(|e| e.value().clone());
                if owned.as_deref() == Some(model_uid) {
                    self.model_names.remove(&key);
                }
            }
        }
        self.model_uids_to_names.remove(model_uid);
        self.engine_model_ids.remove(model_uid);
        self.prefix_hasher.clear_model_block_size(model_uid);
        self.prefix_hasher.clear_model_tokenizer_mode(model_uid);
    }

    /// OpenAI `model` field to send to the engine after routing.
    pub fn get_engine_model_name(&self, model_uid: &str) -> Option<String> {
        self.engine_model_ids
            .get(model_uid)
            .map(|v| v.clone())
            .or_else(|| self.get_model_name(model_uid))
    }

    /// Resolve an input model string to a model_uid.
    /// If `input` is already a known model_uid, return it as-is.
    /// Otherwise, check if it's a known model_name and return the mapped model_uid.
    /// Falls back to returning the input unchanged.
    pub fn resolve_model(&self, input: &str) -> String {
        // Already a known model_uid?
        if self.model_uids_to_names.contains_key(input) {
            return input.to_string();
        }
        // Known model_name → model_uid?
        if let Some(uid) = self.model_names.get(input) {
            return uid.value().clone();
        }
        // Fallback: return as-is
        input.to_string()
    }

    /// Get the user-facing model_name for a given model_uid.
    pub fn get_model_name(&self, model_uid: &str) -> Option<String> {
        self.model_uids_to_names
            .get(model_uid)
            .map(|v| v.value().clone())
    }

    /// Record the latest placement plan version for a model.
    pub fn set_plan_version(&self, model_uid: &str, version: u64) {
        self.plan_versions.insert(model_uid.to_string(), version);
    }

    /// Clear plan version when placement is deleted.
    pub fn clear_plan_version(&self, model_uid: &str) {
        self.plan_versions.remove(model_uid);
    }

    /// Latest known plan version for a model (None if unknown / deleted).
    pub fn plan_version_for(&self, model_uid: &str) -> Option<u64> {
        self.plan_versions.get(model_uid).map(|v| *v)
    }

    /// Replace all known plan versions from a full placement snapshot.
    pub fn replace_all_plan_versions(&self, versions: impl IntoIterator<Item = (String, u64)>) {
        self.plan_versions.clear();
        for (uid, ver) in versions {
            self.plan_versions.insert(uid, ver);
        }
    }

    /// Collect all stats as a slice snapshot (for admission control, etc.).
    pub fn all_stats_for_model(&self, model_uid: &str) -> Vec<EndpointStats> {
        self.stats
            .iter()
            .filter(|e| e.key().0 == model_uid)
            .map(|e| e.value().clone())
            .collect()
    }

    fn get_fresh_stats(&self, model_uid: &str, replica_id: u32) -> Option<EndpointStats> {
        let stats = self
            .stats
            .get(&(model_uid.to_string(), replica_id))
            .map(|s| s.value().clone())?;

        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or(Duration::ZERO)
            .as_millis() as u64;
        let age_ms = now_ms.saturating_sub(stats.last_updated_ms);
        if age_ms > self.stats_max_age_ms {
            self.route_stale_stats_dropped_total
                .fetch_add(1, Ordering::Relaxed);
            tracing::debug!(
                model_uid=%model_uid,
                replica_id,
                age_ms,
                max_age_ms=self.stats_max_age_ms,
                "dropping stale routing stats"
            );
            return None;
        }

        Some(stats)
    }

    /// Increment local in-flight count for `(model_uid, replica_id)` and return an RAII
    /// guard that decrements it on response completion, retry, or client disconnect.
    pub fn acquire_replica_inflight(
        &self,
        model_uid: &str,
        replica_id: u32,
    ) -> ReplicaInflightGuard {
        let counter = self
            .replica_inflight
            .entry((model_uid.to_string(), replica_id))
            .or_insert_with(|| Arc::new(AtomicU64::new(0)))
            .value()
            .clone();
        counter.fetch_add(1, Ordering::Relaxed);
        ReplicaInflightGuard { counter }
    }

    pub fn replica_inflight_count(&self, model_uid: &str, replica_id: u32) -> u64 {
        self.replica_inflight
            .get(&(model_uid.to_string(), replica_id))
            .map(|c| c.value().load(Ordering::Relaxed))
            .unwrap_or(0)
    }

    fn get_effective_stats(&self, model_uid: &str, replica_id: u32) -> Option<EndpointStats> {
        let fresh = self.get_fresh_stats(model_uid, replica_id);
        let inflight = self.replica_inflight_count(model_uid, replica_id);
        if inflight == 0 {
            return fresh;
        }
        match fresh {
            Some(mut st) => {
                if inflight > st.pending_requests {
                    let unscraped_delta = inflight - st.pending_requests;
                    st.pending_requests = inflight;
                    st.waiting_requests = Some(
                        st.waiting_requests
                            .unwrap_or(0)
                            .saturating_add(unscraped_delta),
                    );
                }
                Some(st)
            }
            None => Some(EndpointStats {
                model_uid: model_uid.to_string(),
                replica_id,
                pending_requests: inflight,
                waiting_requests: Some(inflight),
                running_requests: Some(0),
                ..Default::default()
            }),
        }
    }

    fn route_internal(
        &self,
        ctx: &ExecutionContext,
        model_uid: &str,
        plan_version: Option<u64>,
        exclude: Option<(&str, u32)>,
        prefix_hashes: Option<&[[u8; 32]]>,
        pd_warm: bool,
    ) -> Result<EndpointInfo, RouteError> {
        if (common::autotune::is_experiment_uid(model_uid)
            || self.experiment_models.contains_key(model_uid))
            && !ctx.hint_trusted
        {
            return Err(RouteError::NoEndpoint);
        }
        if ctx.inference_hint.is_some() {
            self.hint_received_total.fetch_add(1, Ordering::Relaxed);
        }
        let now = now_ms();
        let active_hint = if let Some(h) = ctx.inference_hint.clone() {
            if h.expires_at_ms.map(|ts| ts <= now).unwrap_or(false) {
                self.hint_expired_total.fetch_add(1, Ordering::Relaxed);
                None
            } else if h.prefer_session_affinity == Some(true) && ctx.session_id.is_none() {
                self.hint_conflict_rejected_total
                    .fetch_add(1, Ordering::Relaxed);
                None
            } else {
                Some(h)
            }
        } else {
            None
        };

        // Explicit replica pin (opt-in via x-nebula-replica-id).
        if let Some(replica_id) = ctx.pinned_replica_id {
            if active_hint.is_some() {
                self.hint_conflict_rejected_total
                    .fetch_add(1, Ordering::Relaxed);
            }
            if let Some(ep) = self
                .endpoints
                .get(&(model_uid.to_string(), replica_id))
                .map(|v| v.value().clone())
            {
                let excluded = exclude
                    .map(|(m, r)| m == model_uid && r == replica_id)
                    .unwrap_or(false);
                let plan_ok = plan_version.map(|v| ep.plan_version == v).unwrap_or(true);
                if !excluded
                    && ep.status == EndpointStatus::Ready
                    && plan_ok
                    && !self.is_endpoint_circuit_open(&ep.model_uid, ep.replica_id)
                {
                    return Ok(ep);
                }
            }
            return Err(RouteError::NoEndpoint);
        }

        // Session affinity check (never lock onto a Prefill role replica in pd_split:
        // a cold first turn routes to Prefill to populate shared KV, while subsequent
        // warm turns must evaluate stage routing to land on a Decode replica).
        let mut session_escaped_from: Option<u32> = None;
        if let Some(session_id) = ctx.session_id.as_deref() {
            let key = session_key(ctx.tenant_id.as_deref(), session_id);
            if self.session_affinity_ttl_ms > 0 {
                let ttl = self.session_affinity_ttl_ms;
                let expired = self
                    .session_last_seen
                    .get(&key)
                    .is_some_and(|ts| now.saturating_sub(*ts.value()) >= ttl);
                if expired {
                    self.session_affinity.remove(&key);
                    self.session_last_seen.remove(&key);
                }
            }
            let _ = self
                .tool_pause_leases
                .remove_if(&key, |_, (_, _, exp, _)| *exp <= now);
            let consumed_lease = self
                .tool_pause_leases
                .remove_if(&key, |_, (m, _, exp, _)| *exp > now && m == model_uid)
                .map(|(_, (m, r, _, _))| (m, r));
            let tool_pause_consumed = consumed_lease.is_some();
            let target_affinity = consumed_lease.or_else(|| {
                self.session_affinity
                    .get(&key)
                    .map(|aff| aff.value().clone())
                    .filter(|(m, _)| m == model_uid)
            });
            if let Some((aff_model_uid, aff_replica_id)) = target_affinity {
                let excluded = exclude
                    .map(|(m, r)| m == aff_model_uid.as_str() && r == aff_replica_id)
                    .unwrap_or(false);
                if excluded {
                    // Retry path explicitly excludes this sticky endpoint.
                } else if let Some(ep) = self
                    .endpoints
                    .get(&(aff_model_uid, aff_replica_id))
                    .map(|v| v.value().clone())
                {
                    let plan_ok = plan_version.map(|v| ep.plan_version == v).unwrap_or(true);
                    let dynamic_role = self
                        .pd_roles
                        .get(model_uid)
                        .map(|tbl| Self::effective_dynamic_pd_role(&ep, tbl.value()))
                        .unwrap_or(Some(ep.role));
                    let sticky_role_ok =
                        matches!(dynamic_role, Some(ReplicaRole::Decode | ReplicaRole::Mixed));
                    if ep.status == EndpointStatus::Ready
                        && plan_ok
                        && !self.is_endpoint_circuit_open(&ep.model_uid, ep.replica_id)
                        && sticky_role_ok
                    {
                        let sticky_stats = self.get_fresh_stats(&ep.model_uid, ep.replica_id);
                        let kv_overloaded = sticky_stats
                            .as_ref()
                            .and_then(|s| s.kv_cache_usage)
                            .is_some_and(|u| u >= KV_CACHE_OVERLOAD_THRESHOLD);
                        let queue_congested = !tool_pause_consumed
                            && self.session_max_waiting > 0
                            && sticky_stats.as_ref().is_some_and(|st| {
                                let sticky_wait =
                                    st.waiting_requests.unwrap_or(st.pending_requests);
                                sticky_wait >= self.session_max_waiting
                                    && self.has_lighter_peer_for_session(
                                        model_uid,
                                        ep.replica_id,
                                        ep.role,
                                        plan_version,
                                        exclude,
                                        sticky_wait,
                                    )
                            });

                        if kv_overloaded || queue_congested {
                            session_escaped_from = Some(ep.replica_id);
                        } else {
                            self.session_last_seen.insert(key, now);
                            if tool_pause_consumed {
                                self.tool_continuation_hit_total
                                    .fetch_add(1, Ordering::Relaxed);
                            }
                            self.session_affinity_hit_total
                                .fetch_add(1, Ordering::Relaxed);
                            return Ok(ep);
                        }
                    }
                }
            }
        }

        // Build candidate list: filter by model_uid, Ready, optional plan_version and optional exclude
        let filtered: Vec<EndpointInfo> = self
            .endpoints
            .iter()
            .filter(|e| {
                let ep = e.value();
                if ep.model_uid != model_uid {
                    tracing::debug!(model_uid=%ep.model_uid, "endpoint filtered: uid mismatch");
                    return false;
                }
                if ep.status != EndpointStatus::Ready {
                    tracing::debug!(model_uid=%ep.model_uid, replica_id=%ep.replica_id, status=?ep.status, "endpoint filtered: not ready");
                    return false;
                }
                if self.is_endpoint_circuit_open(&ep.model_uid, ep.replica_id) {
                    tracing::debug!(model_uid=%ep.model_uid, replica_id=%ep.replica_id, "endpoint filtered: circuit open");
                    self.route_circuit_skipped_total
                        .fetch_add(1, Ordering::Relaxed);
                    return false;
                }
                if let Some(required_plan_version) = plan_version {
                    if ep.plan_version != required_plan_version {
                        tracing::debug!(model_uid=%ep.model_uid, replica_id=%ep.replica_id, plan_version=%ep.plan_version, required=%required_plan_version, "endpoint filtered: plan version mismatch");
                        return false;
                    }
                }
                if let Some((exclude_model_uid, exclude_replica_id)) = exclude {
                    if ep.model_uid == exclude_model_uid && ep.replica_id == exclude_replica_id {
                        tracing::debug!(model_uid=%ep.model_uid, replica_id=%ep.replica_id, "endpoint filtered: excluded");
                        return false;
                    }
                }
                tracing::debug!(model_uid=%ep.model_uid, replica_id=%ep.replica_id, "endpoint accepted as candidate");
                true
            })
            .map(|e| e.value().clone())
            .collect();

        if filtered.is_empty() {
            tracing::warn!(model_uid=%model_uid, total_endpoints=self.endpoints.len(), "no endpoints passed filters");
            return Err(RouteError::NoEndpoint);
        }

        // Phase 3 closed-loop dynamic P/D projection: apply `/pd_roles/{model_uid}` weights
        // so `route_internal()` immediately honors CAS role switches and excludes `D -> P`
        // draining replicas from new requests without touching worker processes.
        let dynamic_pd_table = self.pd_roles_for(model_uid);
        let has_dynamic_pd_roles = dynamic_pd_table.is_some();
        let filtered = if let Some(tbl) = dynamic_pd_table {
            let projected: Vec<EndpointInfo> = filtered
                .iter()
                .filter_map(|ep| {
                    let eff_role = Self::effective_dynamic_pd_role(ep, &tbl)?;
                    let mut cloned = ep.clone();
                    cloned.role = eff_role;
                    Some(cloned)
                })
                .collect();
            if projected.is_empty() {
                filtered
            } else {
                projected
            }
        } else {
            filtered
        };

        let stats_snapshot: Vec<Option<EndpointStats>> = filtered
            .iter()
            .map(|ep| self.get_effective_stats(&ep.model_uid, ep.replica_id))
            .collect();

        let mut candidates_data: Vec<(EndpointInfo, Option<EndpointStats>)> =
            filtered.into_iter().zip(stats_snapshot).collect();

        // Stats-missing degradation: when fresh stats exist within a role pool,
        // deprioritize stale/missing stats in that role pool without dropping
        // a different pd_split role pool whose stats have not been scraped yet.
        if candidates_data.iter().any(|(_, s)| s.is_some()) {
            let before_len = candidates_data.len();
            let with_stats: Vec<(EndpointInfo, Option<EndpointStats>)> = candidates_data
                .iter()
                .filter(|(ep, s)| {
                    s.is_some()
                        || !candidates_data
                            .iter()
                            .any(|(other, os)| other.role == ep.role && os.is_some())
                })
                .map(|(ep, s)| (ep.clone(), s.clone()))
                .collect();
            if !with_stats.is_empty() {
                if active_hint.is_some() && with_stats.len() < before_len {
                    self.hint_stale_degraded_total
                        .fetch_add(1, Ordering::Relaxed);
                }
                candidates_data = with_stats;
            }
        }

        // Candidate reduction: filter out confirmed overloaded endpoints first.
        let has_kv_data = candidates_data.iter().any(|(_, s)| {
            s.as_ref()
                .map(|st| st.kv_cache_usage.is_some())
                .unwrap_or(false)
        });

        if has_kv_data {
            let non_overloaded: Vec<(EndpointInfo, Option<EndpointStats>)> = candidates_data
                .into_iter()
                .filter(|(_, s)| {
                    if let Some(st) = s {
                        if let Some(usage) = st.kv_cache_usage {
                            return usage < KV_CACHE_OVERLOAD_THRESHOLD;
                        }
                    }
                    true
                })
                .collect();

            if non_overloaded.is_empty() {
                return Err(RouteError::Overloaded);
            }
            candidates_data = non_overloaded;
        }

        let any_prefix_owner = prefix_hashes.and_then(|hs| {
            if hs.is_empty() {
                return None;
            }
            let entry = self
                .prefix_lookup
                .entry(model_uid.to_string())
                .or_insert_with(|| (AtomicU64::new(0), AtomicU64::new(0)));
            let (l, h) = entry.value();
            l.fetch_add(1, Ordering::Relaxed);
            let owner = self.prefix_index.lookup(model_uid, hs);
            if owner.is_some() {
                h.fetch_add(1, Ordering::Relaxed);
            }
            owner
        });

        let block_size = self.effective_block_size(model_uid);
        let is_pd_split = candidates_data
            .iter()
            .any(|(ep, _)| ep.role != ReplicaRole::Mixed);
        let mut pd_warm_stage = false;

        // pd_split stage routing (pool.md §pd_split v1.1 + Batch 5.1 short-prompt bypass):
        // when any candidate declares a role, cold traffic goes to the prefill pool
        // (which writes KV into the shared store) and warm / session-continued traffic
        // to the decode pool (which retrieves or hits local VRAM). Short cold prompts
        // (< NEBULA_PD_BYPASS_TOKENS, default 256) bypass directly to an unsaturated
        // Decode pool for in-place Chunked Prefill + Decode. An empty pool falls back
        // to all candidates behind a visible counter. Replicated deployments never
        // enter this branch (all roles Mixed).
        if is_pd_split {
            // Lockstep revision gating (llm-d DisaggregatedSet rollout-screener pattern):
            // keep P and D within a single complete `plan_version` (having both Ready
            // Prefill and Ready Decode) so rolling updates never pair incompatible
            // revisions. When `NEBULA_PD_LOCKSTEP_REVISION=1`, fail closed (None → 503)
            // if no complete revision exists.
            let mut rev_counts: std::collections::HashMap<u64, (usize, usize)> =
                std::collections::HashMap::new();
            for (ep, _) in &candidates_data {
                let entry = rev_counts.entry(ep.plan_version).or_insert((0, 0));
                match ep.role {
                    ReplicaRole::Prefill => entry.0 += 1,
                    ReplicaRole::Decode => entry.1 += 1,
                    ReplicaRole::Mixed => {}
                }
            }
            let best_complete_rev = rev_counts
                .iter()
                .filter(|(_, (p, d))| *p > 0 && *d > 0)
                .max_by_key(|(rev, (p, d))| (*p + *d, *rev))
                .map(|(rev, _)| *rev);
            let lockstep_strict = self.pd_lockstep_revision.load(Ordering::Relaxed);
            if lockstep_strict {
                let Some(chosen_rev) = best_complete_rev else {
                    self.pd_lockstep_fail_closed_total
                        .fetch_add(1, Ordering::Relaxed);
                    tracing::warn!(
                        model_uid = %model_uid,
                        revisions = rev_counts.len(),
                        "pd_split lockstep revision gate: no complete (Prefill+Decode) revision Ready; failing closed"
                    );
                    return Err(RouteError::NoEndpoint);
                };
                if rev_counts.len() > 1 {
                    candidates_data.retain(|(ep, _)| ep.plan_version == chosen_rev);
                }
            } else if plan_version.is_none() && rev_counts.len() > 1 {
                if let Some(chosen_rev) = best_complete_rev {
                    candidates_data.retain(|(ep, _)| ep.plan_version == chosen_rev);
                }
            }

            let affinity_on_decode = ctx
                .session_id
                .as_deref()
                .and_then(|sid| {
                    let key = session_key(ctx.tenant_id.as_deref(), sid);
                    self.session_affinity.get(&key).map(|e| e.value().clone())
                })
                .map(|(m, r)| {
                    candidates_data.iter().any(|(ep, _)| {
                        ep.model_uid == m && ep.replica_id == r && ep.role == ReplicaRole::Decode
                    })
                })
                .unwrap_or(false);
            // Dynamic symmetric P/D preserves local HBM/L2 prefix affinity when no shared
            // cross-node KV fabric confirmed `pd_warm`: if only a Prefill replica holds the
            // prefix locally, keep routing to the Prefill pool instead of forcing a cold miss
            // on Decode. Once a Decode replica holds the prefix (or `pd_warm` is true via a
            // shared KV store), route to the Decode pool.
            let decode_has_local_prefix = has_dynamic_pd_roles
                && prefix_hashes.is_some_and(|hs| {
                    if hs.is_empty() {
                        return false;
                    }
                    let decode_ids: Vec<u32> = candidates_data
                        .iter()
                        .filter(|(ep, _)| ep.role == ReplicaRole::Decode)
                        .map(|(ep, _)| ep.replica_id)
                        .collect();
                    !decode_ids.is_empty()
                        && self
                            .prefix_index
                            .lookup_tiered(model_uid, hs, Some(&decode_ids))
                            .max_total_blocks
                            > 0
                });
            let warm = if has_dynamic_pd_roles {
                pd_warm || decode_has_local_prefix || affinity_on_decode
            } else {
                pd_warm || any_prefix_owner.is_some() || affinity_on_decode
            };
            pd_warm_stage = warm;
            let want = if warm {
                ReplicaRole::Decode
            } else {
                ReplicaRole::Prefill
            };
            let pool: Vec<(EndpointInfo, Option<EndpointStats>)> = candidates_data
                .iter()
                .filter(|(ep, _)| ep.role == want)
                .cloned()
                .collect();
            let bypass_tokens = self.pd_bypass_tokens;
            let is_short_prompt = bypass_tokens > 0
                && prefix_hashes
                    .map(|hs| hs.len().saturating_mul(block_size) < bypass_tokens)
                    .unwrap_or(false);
            let spillover_threshold = self.pd_prefill_spillover_pending.load(Ordering::Relaxed);
            if pool.is_empty() {
                let counter = if want == ReplicaRole::Decode {
                    &self.stage_decode_fallback_total
                } else {
                    &self.stage_prefill_fallback_total
                };
                counter.fetch_add(1, Ordering::Relaxed);
                tracing::debug!(
                    model_uid = %model_uid,
                    stage = ?want,
                    "pd_split role pool empty; falling back to all candidates"
                );
            } else if want == ReplicaRole::Prefill && is_short_prompt && any_prefix_owner.is_none()
            {
                // Only bypass to Decode replicas with fresh stats (`s.is_some()`)
                // whose pending_requests == 0 or <= min_prefill_pending:
                // never treat missing stats as `pending_requests = 0` or include
                // saturated Decode replicas in the bypass candidate set.
                let min_prefill_pending = pool
                    .iter()
                    .filter_map(|(_, s)| s.as_ref().map(|st| st.pending_requests))
                    .min()
                    .unwrap_or(0);
                let bypass_decode: Vec<(EndpointInfo, Option<EndpointStats>)> = candidates_data
                    .iter()
                    .filter(|(ep, s)| {
                        ep.role == ReplicaRole::Decode
                            && s.as_ref().is_some_and(|st| {
                                st.pending_requests == 0
                                    || st.pending_requests <= min_prefill_pending
                            })
                    })
                    .cloned()
                    .collect();
                if bypass_decode.is_empty()
                    && !candidates_data
                        .iter()
                        .any(|(ep, s)| ep.role == ReplicaRole::Decode && s.is_some())
                {
                    // Short prompt, but no Decode replica has fresh stats: the bypass
                    // cannot be evaluated and traffic stays on the Prefill pool.
                    self.note_stage_stats_missing("short_bypass");
                }
                if !bypass_decode.is_empty() {
                    self.pd_short_bypass_total.fetch_add(1, Ordering::Relaxed);
                    tracing::debug!(
                        model_uid = %model_uid,
                        bypass_tokens,
                        bypass_candidates = bypass_decode.len(),
                        "pd_split short prompt bypassing prefill pool to unsaturated decode pool"
                    );
                    candidates_data = bypass_decode;
                } else {
                    candidates_data = pool;
                }
            } else if want == ReplicaRole::Prefill && spillover_threshold > 0 {
                // Opt-in single-mapper bottleneck protection: when every Prefill replica
                // has fresh stats with pending_requests >= spillover_threshold and at least
                // one Decode (kv_both) replica has fresh stats with strictly lower pending
                // load, spill cold traffic over to those lighter Decode replicas.
                if !pool.iter().any(|(_, s)| s.is_some()) {
                    // Spillover opted in but the Prefill pool has no stats: nothing to
                    // compare, so cold traffic cannot be rerouted.
                    self.note_stage_stats_missing("prefill_spillover");
                }
                let min_prefill_pending = pool
                    .iter()
                    .filter_map(|(_, s)| s.as_ref().map(|st| st.pending_requests))
                    .min()
                    .unwrap_or(0);
                if min_prefill_pending >= spillover_threshold {
                    let spillover_decode: Vec<(EndpointInfo, Option<EndpointStats>)> =
                        candidates_data
                            .iter()
                            .filter(|(ep, s)| {
                                ep.role == ReplicaRole::Decode
                                    && s.as_ref()
                                        .is_some_and(|st| st.pending_requests < min_prefill_pending)
                            })
                            .cloned()
                            .collect();
                    if !spillover_decode.is_empty() {
                        self.stage_prefill_spillover_total
                            .fetch_add(1, Ordering::Relaxed);
                        tracing::debug!(
                            model_uid = %model_uid,
                            min_prefill_pending,
                            spillover_candidates = spillover_decode.len(),
                            "pd_split prefill pool saturated; spilling cold request to idle decode pool"
                        );
                        candidates_data = spillover_decode;
                    } else {
                        candidates_data = pool;
                    }
                } else {
                    candidates_data = pool;
                }
            } else {
                candidates_data = pool;
            }
        }

        // Two-tier locality (v1.1 multi-owner index + Batch 5.2 joint cost):
        // resolve prefix_owner and per-candidate matched block depth scoped to
        // the post-stage-filter candidate pool first so a Decode replica holding
        // the prefix in local GPU VRAM is preferred over remote TCP KV shuffle.
        let allowed_ids: Vec<u32> = candidates_data
            .iter()
            .map(|(ep, _)| ep.replica_id)
            .collect();
        let scoped_tiered = prefix_hashes.and_then(|hs| {
            if hs.is_empty() {
                None
            } else {
                Some(
                    self.prefix_index
                        .lookup_tiered(model_uid, hs, Some(&allowed_ids)),
                )
            }
        });
        let shared_l2_enabled = self.is_shared_l2_enabled(model_uid);
        let scoped_prefix_owner = scoped_tiered.as_ref().and_then(|t| {
            t.best_gpu
                .map(|(r, _)| r)
                .or_else(|| t.best_l2.map(|(r, _)| r))
        });
        let scoped_prefix_matches = scoped_tiered.as_ref().map(|t| t.gpu_matches.clone());
        // When cross-node Shared L2 is enabled, use unscoped cluster-wide `l2_matches` so
        // `PredictedTtft` still sees Shared L2 blocks published by peers outside `allowed_slice`
        // (e.g. Prefill replicas during `pd_split`, draining replicas, or retry-excluded owners).
        let scoped_l2_matches = if shared_l2_enabled {
            prefix_hashes.and_then(|hs| {
                if hs.is_empty() {
                    None
                } else {
                    Some(
                        self.prefix_index
                            .lookup_tiered(model_uid, hs, None)
                            .l2_matches,
                    )
                }
            })
        } else {
            scoped_tiered.as_ref().map(|t| t.l2_matches.clone())
        };
        let prefix_owner = if is_pd_split {
            scoped_prefix_owner
        } else {
            scoped_prefix_owner.or(any_prefix_owner)
        };

        if self.latency_predictor.is_enabled() && candidates_data.len() > 1 {
            if let Some(deadline_ms) = ctx.deadline_ms {
                let total_blocks = prefix_hashes.map(|hs| hs.len()).unwrap_or(0);
                let input_tokens = total_blocks.saturating_mul(block_size) as f64;
                let within_slo: Vec<(EndpointInfo, Option<EndpointStats>)> = candidates_data
                    .iter()
                    .filter(|(ep, s)| {
                        let matched_blocks = scoped_prefix_matches
                            .as_ref()
                            .and_then(|m| m.get(&ep.replica_id).copied())
                            .unwrap_or(0);
                        let prefix_match_ratio = if total_blocks > 0 {
                            (matched_blocks as f64 / total_blocks as f64).min(1.0)
                        } else {
                            0.0
                        };
                        let st = s.as_ref();
                        let features = latency_predictor::LatencyFeatures {
                            input_tokens,
                            pending_requests: st.map(|x| x.pending_requests as f64).unwrap_or(0.0),
                            running_requests: st
                                .and_then(|x| x.running_requests)
                                .map(|r| r as f64)
                                .unwrap_or(0.0),
                            kv_cache_usage: st.and_then(|x| x.kv_cache_usage).unwrap_or(0.0),
                            prefix_match_ratio,
                        };
                        self.latency_predictor
                            .predict_ttft_ms(model_uid, &features)
                            .map(|pred| pred <= deadline_ms as f64)
                            .unwrap_or(true)
                    })
                    .cloned()
                    .collect();
                if !within_slo.is_empty() && within_slo.len() < candidates_data.len() {
                    candidates_data = within_slo;
                }
            }
        }

        let candidates: Vec<Candidate> = candidates_data
            .iter()
            .map(|(ep, s)| Candidate {
                endpoint: ep,
                stats: s.as_ref(),
            })
            .collect();

        let active_preempting: std::collections::HashSet<u32> = candidates_data
            .iter()
            .filter_map(|(ep, _)| {
                self.is_actively_preempting(&ep.model_uid, ep.replica_id, now)
                    .then_some(ep.replica_id)
            })
            .collect();

        let session_seed = ctx.session_id.as_deref().map(|sid| {
            strategy::seed_from_bytes(&[
                ctx.tenant_id.as_deref().unwrap_or("").as_bytes(),
                sid.as_bytes(),
            ])
        });
        let prefix_key_seed = prefix_hashes
            .and_then(|hs| hs.first())
            .map(|h0| u64::from_be_bytes(crate::kv_hash::external(h0)))
            .or(session_seed);

        let cold_start_penalties = self.compute_cold_start_penalties(&candidates_data);

        let prompt_tokens_est = prefix_hashes
            .map(|hs| hs.len().saturating_mul(block_size))
            .unwrap_or(0);
        let roofline_cal = self.latency_predictor.roofline_calibration(model_uid);
        let sel_ctx = SelectionCtx {
            prefix_owner,
            prefix_matches: scoped_prefix_matches.as_ref(),
            l2_matches: scoped_l2_matches.as_ref(),
            shared_l2_enabled,
            roofline_prefill_rate_tok_s: roofline_cal.map(|c| c.prefill_rate_tok_s),
            roofline_l2_fetch_rate_tok_s: roofline_cal.and_then(|c| c.l2_fetch_rate_tok_s),
            prompt_tokens: prompt_tokens_est,
            block_size,
            prefix_key_seed,
            active_preemptions: Some(&active_preempting),
            cold_start_penalties: cold_start_penalties.as_ref(),
            tuning: self.prefix_tuning,
        };

        let selected = if let Some(hint) = active_hint.as_ref() {
            if let Some(idx) = self.select_hint_biased_endpoint(&candidates, &candidates_data, hint)
            {
                self.hint_adopted_total.fetch_add(1, Ordering::Relaxed);
                if hint.prefer_prefix_key.is_some() {
                    self.prefix_hint_hit_total.fetch_add(1, Ordering::Relaxed);
                }
                candidates_data[idx].0.clone()
            } else {
                self.select_by_strategy(&sel_ctx, &candidates, &candidates_data)?
            }
        } else if is_pd_split && pd_warm_stage {
            // Tier-1 vs Tier-2 locality inside the Decode pool: if a Decode
            // replica in the pool already owns the prefix in local GPU VRAM
            // (`scoped_prefix_owner`) and its pending load is no higher than the
            // least-pending candidate in the pool, route to that local owner to
            // avoid TCP KV shuffle even when the global strategy is LeastPending.
            let min_pool_pending = candidates_data
                .iter()
                .map(|(_, s)| s.as_ref().map(|st| st.pending_requests).unwrap_or(0))
                .min()
                .unwrap_or(0);
            if let Some(local_idx) = scoped_prefix_owner.and_then(|owner| {
                candidates_data.iter().position(|(ep, s)| {
                    ep.replica_id == owner
                        && s.as_ref().map(|st| st.pending_requests).unwrap_or(0) <= min_pool_pending
                })
            }) {
                candidates_data[local_idx].0.clone()
            } else {
                self.select_by_strategy(&sel_ctx, &candidates, &candidates_data)?
            }
        } else if self.strategy.name() == "least_pending"
            && session_seed.is_some()
            && session_escaped_from.is_none()
            && candidates.len() > 1
        {
            // Stateless multi-Router session home replica: when a request carries a
            // session_id and no local affinity entry matched yet, deterministically
            // map `(tenant_id, session_id)` via Bounded-Load Rendezvous so concurrent
            // or multi-Router turns agree on the same uncongested replica.
            let idx = strategy::select_bounded_rendezvous(
                &candidates,
                session_seed.unwrap_or(0),
                1,
                self.prefix_tuning.owner_load_slack,
            )
            .unwrap_or(0);
            candidates_data[idx].0.clone()
        } else {
            self.select_by_strategy(&sel_ctx, &candidates, &candidates_data)?
        };

        if let Some(escaped_rid) = session_escaped_from {
            if selected.replica_id != escaped_rid {
                self.session_affinity_spillover_total
                    .fetch_add(1, Ordering::Relaxed);
            }
        }

        if is_pd_split
            && pd_warm_stage
            && selected.role == ReplicaRole::Decode
            && scoped_prefix_owner == Some(selected.replica_id)
        {
            self.pd_decode_local_hit_total
                .fetch_add(1, Ordering::Relaxed);
        }

        // Batch 6.4 (Account): tokens the *served* replica already held = prefill work the
        // cluster did not repeat. Blocks are `block_size` tokens (the granularity the hash
        // chain is built on for this model), and only the selected replica's matched depth
        // counts - a deeper owner that we did not route to saved nothing. When `pd_split`
        // routes a controller-warm request to a Decode replica that retrieves from remote
        // remote Nebula KV store (when local ZMQ `kv-events` are absent), credit the
        // matched token count reported by Nebula KV manager `/v1/kv/lookup`.
        let local_matched_blocks = scoped_prefix_matches
            .as_ref()
            .and_then(|m| m.get(&selected.replica_id).copied())
            .unwrap_or(0);
        if local_matched_blocks > 0 {
            self.record_saved_prefill_tokens(
                &selected.model_uid,
                (local_matched_blocks as u64).saturating_mul(block_size as u64),
            );
        } else if is_pd_split && pd_warm && selected.role == ReplicaRole::Decode {
            let now = now_ms();
            let remote_saved = prefix_hashes
                .and_then(|hs| hs.first())
                .and_then(|first_h| {
                    let key = (selected.model_uid.clone(), *first_h);
                    self.pd_warm_tokens_by_prefix.remove_if(&key, |_, (_, ts)| {
                        now.saturating_sub(*ts) >= PD_WARM_CACHE_MS
                    });
                    self.pd_warm_tokens_by_prefix.get(&key).map(|e| e.value().0)
                })
                // No record means no measured depth (evicted by the cap); credit
                // nothing rather than assume the whole prompt was cached.
                .unwrap_or(0);
            if remote_saved > 0 {
                self.record_saved_prefill_tokens(&selected.model_uid, remote_saved);
            }
        }

        if selected.role != ReplicaRole::Prefill {
            if let Some(session_id) = ctx.session_id.as_deref() {
                let key = session_key(ctx.tenant_id.as_deref(), session_id);
                self.insert_session_affinity(key, selected.model_uid.clone(), selected.replica_id);
            }
        }

        Ok(selected)
    }

    pub fn route_with_plan_version(
        &self,
        ctx: &ExecutionContext,
        model_uid: &str,
        plan_version: u64,
        prefix_hashes: Option<&[[u8; 32]]>,
        pd_warm: bool,
    ) -> Result<EndpointInfo, RouteError> {
        self.route_internal(
            ctx,
            model_uid,
            Some(plan_version),
            None,
            prefix_hashes,
            pd_warm,
        )
    }

    /// Run the configured strategy and count a fallback when the primary
    /// signal was unusable, so degradation is observable instead of silent.
    fn select_by_strategy(
        &self,
        sel_ctx: &SelectionCtx<'_>,
        candidates: &[Candidate<'_>],
        candidates_data: &[(EndpointInfo, Option<EndpointStats>)],
    ) -> Result<EndpointInfo, RouteError> {
        let sel = self
            .strategy
            .select(sel_ctx, candidates)
            .ok_or(RouteError::NoEndpoint)?;
        if let Some(reason) = sel.fallback_reason {
            let name = self.strategy.name();
            self.strategy_fallback
                .entry((name, reason))
                .or_insert_with(|| AtomicU64::new(0))
                .fetch_add(1, Ordering::Relaxed);
            tracing::debug!(
                strategy = name,
                reason,
                "routing strategy fell back to least_pending"
            );
        }
        Ok(candidates_data[sel.index].0.clone())
    }

    fn has_lighter_peer_for_session(
        &self,
        model_uid: &str,
        sticky_replica_id: u32,
        sticky_role: ReplicaRole,
        plan_version: Option<u64>,
        exclude: Option<(&str, u32)>,
        sticky_wait: u64,
    ) -> bool {
        let peer_ids: Vec<u32> = self
            .endpoints
            .iter()
            .filter_map(|e| {
                let ep = e.value();
                if ep.model_uid != model_uid
                    || ep.replica_id == sticky_replica_id
                    || ep.status != EndpointStatus::Ready
                    || ep.role != sticky_role
                {
                    return None;
                }
                if let Some(pv) = plan_version {
                    if ep.plan_version != pv {
                        return None;
                    }
                }
                if let Some((ex_m, ex_r)) = exclude {
                    if ep.model_uid == ex_m && ep.replica_id == ex_r {
                        return None;
                    }
                }
                Some(ep.replica_id)
            })
            .collect();

        peer_ids.into_iter().any(|rid| {
            if self.is_endpoint_circuit_open(model_uid, rid) {
                return false;
            }
            let Some(st) = self.get_fresh_stats(model_uid, rid) else {
                return false;
            };
            if st.kv_cache_usage.unwrap_or(0.0) >= KV_CACHE_OVERLOAD_THRESHOLD {
                return false;
            }
            let peer_wait = st.waiting_requests.unwrap_or(st.pending_requests);
            peer_wait.saturating_mul(2) < sticky_wait
        })
    }

    fn select_hint_biased_endpoint(
        &self,
        candidates: &[Candidate<'_>],
        candidates_data: &[(EndpointInfo, Option<EndpointStats>)],
        hint: &InferenceHint,
    ) -> Option<usize> {
        // Explicit business prefix-key aggregation: pack onto the deterministic
        // top-K Rendezvous subset for `prefer_prefix_key` within bounded load slack.
        if let Some(ref pk) = hint.prefer_prefix_key {
            let seed = strategy::seed_from_bytes(&[pk.as_bytes()]);
            let max_owners = self.prefix_tuning.max_owners.max(1);
            if let Some(idx) = strategy::select_bounded_rendezvous(
                candidates,
                seed,
                max_owners,
                self.prefix_tuning.owner_load_slack,
            ) {
                return Some(idx);
            }
        }

        let mut best: Option<(usize, f64)> = None;
        for (idx, (_, stats)) in candidates_data.iter().enumerate() {
            let mut score = 0.0_f64;
            if let Some(st) = stats {
                if hint.prefer_low_latency.unwrap_or(false) {
                    score += 1.0 / (1.0 + st.pending_requests as f64);
                }
                if hint.prefer_low_cost.unwrap_or(false) {
                    score += 1.0 - st.kv_cache_usage.unwrap_or(0.5).clamp(0.0, 1.0);
                }
            }
            if score > 0.0 {
                if let Some((_, current)) = best {
                    if score > current {
                        best = Some((idx, score));
                    }
                } else {
                    best = Some((idx, score));
                }
            }
        }
        best.map(|(idx, _)| idx)
    }

    pub fn route_with_plan_version_excluding(
        &self,
        ctx: &ExecutionContext,
        model_uid: &str,
        plan_version: u64,
        exclude: (&str, u32),
        prefix_hashes: Option<&[[u8; 32]]>,
        pd_warm: bool,
    ) -> Result<EndpointInfo, RouteError> {
        self.route_internal(
            ctx,
            model_uid,
            Some(plan_version),
            Some(exclude),
            prefix_hashes,
            pd_warm,
        )
    }

    pub fn route(
        &self,
        ctx: &ExecutionContext,
        model_uid: &str,
        prefix_hashes: Option<&[[u8; 32]]>,
        pd_warm: bool,
    ) -> Result<EndpointInfo, RouteError> {
        self.route_internal(ctx, model_uid, None, None, prefix_hashes, pd_warm)
    }

    pub fn route_excluding(
        &self,
        ctx: &ExecutionContext,
        model_uid: &str,
        exclude: (&str, u32),
        prefix_hashes: Option<&[[u8; 32]]>,
        pd_warm: bool,
    ) -> Result<EndpointInfo, RouteError> {
        self.route_internal(ctx, model_uid, None, Some(exclude), prefix_hashes, pd_warm)
    }
}

/// Maximum buffered bytes for an incomplete SSE line in [`SseDecodeTracker`].
const SSE_DECODE_LINE_CAP: usize = 64 * 1024;

/// Stateful SSE stream token counter and decode-phase timer for TPOT (Time Per
/// Output Token).
///
/// Reassembles `data:` lines across arbitrary TCP chunk boundaries and counts
/// only frames that emit generated token content (`choices[].delta` with
/// non-empty `content`, `reasoning_content`/`reasoning`, or `tool_calls`
/// function name/arguments, or `/v1/completions` `choices[].text`), ignoring:
/// - initial role-only frames (`{"delta":{"role":"assistant","content":""}}`)
/// - empty finish frames (`{"delta":{},"finish_reason":"stop"}`)
/// - trailing usage-only frames (`{"choices":[],"usage":{"completion_tokens":...}}`)
/// - `data: [DONE]`
///
/// When the stream includes a trailing `usage.completion_tokens` (or
/// `output_tokens`) field (e.g. when the client passes
/// `stream_options: {"include_usage": true}`), `decode_tokens()` prefers
/// `completion_tokens - 1` so multi-token chunks (such as speculative decoding
/// steps) are accounted for at exact token granularity; without a `usage`
/// frame, `decode_tokens()` falls back to non-empty delta frame count.
#[derive(Debug, Default)]
pub struct SseDecodeTracker {
    buf: Vec<u8>,
    first_token_at: Option<std::time::Instant>,
    decode_token_events: u32,
    reported_completion_tokens: Option<u32>,
}

impl SseDecodeTracker {
    pub fn feed(&mut self, chunk: &[u8]) {
        self.feed_at(chunk, std::time::Instant::now());
    }

    pub fn feed_at(&mut self, chunk: &[u8], now: std::time::Instant) {
        if chunk.is_empty() {
            return;
        }
        let mut buf = std::mem::take(&mut self.buf);
        buf.extend_from_slice(chunk);
        let mut consumed = 0;
        while let Some(nl) = buf[consumed..].iter().position(|b| *b == b'\n') {
            let line = &buf[consumed..consumed + nl];
            self.inspect_line(line, now);
            consumed += nl + 1;
        }
        buf.drain(..consumed);
        if buf.len() > SSE_DECODE_LINE_CAP {
            buf.clear();
        }
        self.buf = buf;
    }

    fn inspect_line(&mut self, raw_line: &[u8], now: std::time::Instant) {
        let Ok(text) = std::str::from_utf8(raw_line) else {
            return;
        };
        let trimmed = text.trim();
        let Some(rest) = trimmed.strip_prefix("data:") else {
            return;
        };
        let payload = rest.trim();
        if payload.is_empty() || payload == "[DONE]" {
            return;
        }
        let Ok(val) = serde_json::from_str::<serde_json::Value>(payload) else {
            return;
        };
        if let Some(usage) = val.get("usage") {
            if let Some(n) = usage
                .get("completion_tokens")
                .or_else(|| usage.get("output_tokens"))
                .and_then(|v| v.as_u64())
                .filter(|&n| n > 0)
            {
                self.reported_completion_tokens = Some(n.min(u32::MAX as u64) as u32);
            }
        }
        let emitted = sse_frame_token_events(&val);
        if emitted > 0 {
            if self.first_token_at.is_none() {
                self.first_token_at = Some(now);
                let after_first = emitted - 1;
                if after_first > 0 {
                    self.decode_token_events = self.decode_token_events.saturating_add(after_first);
                }
            } else {
                self.decode_token_events = self.decode_token_events.saturating_add(emitted);
            }
        }
    }

    /// Number of generated tokens after the first token.
    pub fn decode_tokens(&self) -> u32 {
        if let Some(reported) = self.reported_completion_tokens {
            let from_usage = reported.saturating_sub(1);
            if from_usage > 0 {
                return from_usage;
            }
        }
        self.decode_token_events
    }

    pub fn finish_tpot(&self) -> Option<f64> {
        self.finish_tpot_at(std::time::Instant::now())
    }

    pub fn finish_tpot_at(&self, end: std::time::Instant) -> Option<f64> {
        let first_at = self.first_token_at?;
        let tokens = self.decode_tokens();
        if tokens == 0 {
            return None;
        }
        let decode_secs = end.saturating_duration_since(first_at).as_secs_f64();
        Some(decode_secs / (tokens as f64))
    }
}

fn sse_frame_token_events(val: &serde_json::Value) -> u32 {
    let Some(choices) = val.get("choices").and_then(|c| c.as_array()) else {
        return 0;
    };
    let mut emitted = 0u32;
    for choice in choices {
        let delta_has_token = choice.get("delta").is_some_and(|delta| {
            delta
                .get("content")
                .or_else(|| delta.get("reasoning_content"))
                .or_else(|| delta.get("reasoning"))
                .and_then(|v| v.as_str())
                .is_some_and(|s| !s.is_empty())
                || delta
                    .get("tool_calls")
                    .and_then(|v| v.as_array())
                    .is_some_and(|tcs| {
                        tcs.iter().any(|tc| {
                            tc.pointer("/function/name")
                                .and_then(|v| v.as_str())
                                .is_some_and(|s| !s.is_empty())
                                || tc
                                    .pointer("/function/arguments")
                                    .and_then(|v| v.as_str())
                                    .is_some_and(|s| !s.is_empty())
                        })
                    })
        });
        let text_has_token = choice
            .get("text")
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.is_empty());
        if delta_has_token || text_has_token {
            emitted = emitted.saturating_add(1);
        }
    }
    emitted
}

#[cfg(test)]
mod plan_version_tests {
    use super::*;
    use common::{max_matched_tokens, EndpointKind, EndpointStatus};

    fn ready_ep(model_uid: &str, replica_id: u32, plan_version: u64) -> EndpointInfo {
        EndpointInfo {
            model_uid: model_uid.into(),
            replica_id,
            plan_version,
            node_id: "n1".into(),
            endpoint_kind: EndpointKind::NativeHttp,
            api_flavor: "openai".into(),
            status: EndpointStatus::Ready,
            last_heartbeat_ms: 0,
            status_detail: None,
            grpc_target: None,
            base_url: Some(format!("http://127.0.0.1:{}", 8000 + replica_id)),
            engine_type: None,
            role: Default::default(),
        }
    }

    #[test]
    fn pinned_replica_id_selects_target() {
        let router = Router::new();
        router.upsert_endpoint(ready_ep("m1", 0, 1));
        router.upsert_endpoint(ready_ep("m1", 1, 1));
        let ctx = ExecutionContext {
            request_id: "r".into(),
            session_id: None,
            tenant_id: None,
            priority: None,
            deadline_ms: None,
            budget_tokens: None,
            pinned_replica_id: Some(1),
            inference_hint: None,
            hint_trusted: false,
        };
        let ep = router.route(&ctx, "m1", None, false).unwrap();
        assert_eq!(ep.replica_id, 1);
    }

    #[test]
    fn strategy_fallback_counted_when_signal_missing() {
        // least_kv_cache with no KV stats anywhere → falls back to
        // least_pending; the fallback must be counted, not silent.
        let router = Router::with_strategy(Box::new(strategy::LeastKvCache));
        router.upsert_endpoint(ready_ep("m1", 0, 1));
        router.upsert_endpoint(ready_ep("m1", 1, 1));
        let ctx = ExecutionContext {
            request_id: "r".into(),
            session_id: None,
            tenant_id: None,
            priority: None,
            deadline_ms: None,
            budget_tokens: None,
            pinned_replica_id: None,
            inference_hint: None,
            hint_trusted: false,
        };
        let ep = router.route(&ctx, "m1", None, false).unwrap();
        assert!(ep.replica_id <= 1);
        assert_eq!(
            router.strategy_fallback_total("least_kv_cache", "no_signal"),
            1
        );
        assert_eq!(
            router.strategy_fallback_total("least_kv_cache", "below_threshold"),
            0
        );
    }

    fn ep_with_role(model: &str, replica: u32, role: ReplicaRole) -> EndpointInfo {
        let mut ep = ready_ep(model, replica, 1);
        ep.role = role;
        ep
    }

    fn ctx_with_session(session: Option<&str>) -> ExecutionContext {
        ExecutionContext {
            request_id: "r".into(),
            session_id: session.map(|s| s.to_string()),
            tenant_id: None,
            priority: None,
            deadline_ms: None,
            budget_tokens: None,
            pinned_replica_id: None,
            inference_hint: None,
            hint_trusted: false,
        }
    }

    /// pd_split stage routing: cold traffic → prefill pool; session-continued
    /// traffic (anchored on a decode replica) -> decode pool.
    #[test]
    fn pd_split_stage_routing() {
        let router = Router::new();
        router.upsert_endpoint(ep_with_role("m1", 0, ReplicaRole::Prefill));
        router.upsert_endpoint(ep_with_role("m1", 1, ReplicaRole::Decode));

        // Cold → prefill pool (writes KV into the shared store).
        let ep = router
            .route(&ctx_with_session(None), "m1", None, false)
            .unwrap();
        assert_eq!(ep.replica_id, 0);

        // Prefix already in the shared store → decode pool (retrieves).
        let h: [u8; 32] = [9; 32];
        router.prefix_index().apply(
            "m1",
            0,
            &[kv_events::KvEvent::Stored {
                block_hashes: vec![h.to_vec()],
                medium: None,
            }],
            1,
        );
        let ep = router
            .route(
                &ctx_with_session(None),
                "m1",
                Some(std::slice::from_ref(&h)),
                false,
            )
            .unwrap();
        assert_eq!(ep.replica_id, 1, "warm prefix should go to the decode pool");

        // Session anchored on the decode replica → decode.
        router
            .session_affinity
            .insert(session_key(None, "s1"), ("m1".into(), 1));
        let ep = router
            .route(&ctx_with_session(Some("s1")), "m1", None, false)
            .unwrap();
        assert_eq!(ep.replica_id, 1);
    }

    #[test]
    fn pd_split_session_affinity_does_not_lock_onto_prefill() {
        let router = Router::new();
        router.upsert_endpoint(ep_with_role("m1", 0, ReplicaRole::Prefill));
        router.upsert_endpoint(ep_with_role("m1", 1, ReplicaRole::Decode));

        // First cold request with session_id selects Prefill (replica 0),
        // but must NOT pin the session to Prefill.
        let ep1 = router
            .route(&ctx_with_session(Some("sess-1")), "m1", None, false)
            .unwrap();
        assert_eq!(ep1.replica_id, 0);
        assert!(
            router
                .session_affinity
                .get(&session_key(None, "sess-1"))
                .is_none(),
            "cold prefill turn must not save session_affinity"
        );

        // Even if a prefill replica were somehow present in session_affinity,
        // a subsequent warm turn (controller warm = true) must bypass it and
        // select Decode (replica 1), then anchor the session on Decode.
        router
            .session_affinity
            .insert(session_key(None, "sess-1"), ("m1".into(), 0));
        let ep2 = router
            .route(&ctx_with_session(Some("sess-1")), "m1", None, true)
            .unwrap();
        assert_eq!(ep2.replica_id, 1, "warm turn must route to decode replica");
        assert_eq!(
            router
                .session_affinity
                .get(&session_key(None, "sess-1"))
                .map(|e| e.value().clone()),
            Some(("m1".to_string(), 1))
        );
    }

    #[test]
    fn warm_cache_key_distinguishes_same_first_token_different_suffix() {
        let k1 = warm_cache_key("m1", &[151644, 100, 200]);
        let k2 = warm_cache_key("m1", &[151644, 300, 400]);
        let k3 = warm_cache_key("m1", &[151644, 100, 200]);
        assert_ne!(
            k1, k2,
            "requests sharing BOS / first token must not collide in pd_warm_cache"
        );
        assert_eq!(k1, k3);
    }

    #[test]
    fn warm_cache_evicts_expired_and_caps_capacity() {
        let router = Router::new();
        // Fill to capacity with entries at t = 1_000.
        for i in 0..(PD_WARM_CACHE_MAX_ENTRIES as u32) {
            let key = warm_cache_key("m1", &[151644, i]);
            router.insert_warm_cache_at(key, 512, 1_000);
        }
        assert_eq!(router.pd_warm_cache.len(), PD_WARM_CACHE_MAX_ENTRIES);

        // Inserting one more within TTL (t = 1_500) must evict the oldest entry
        // so the cache never exceeds PD_WARM_CACHE_MAX_ENTRIES.
        let fresh_key = warm_cache_key("m1", &[999_999]);
        router.insert_warm_cache_at(fresh_key.clone(), 512, 1_500);
        assert_eq!(router.pd_warm_cache.len(), PD_WARM_CACHE_MAX_ENTRIES);
        assert!(router.pd_warm_cache.contains_key(&fresh_key));

        // Once the t=1_000 batch expires (t = 1_000 + PD_WARM_CACHE_MS + 100),
        // inserting at capacity sweeps all expired entries first.
        for i in 0..10u32 {
            let key = warm_cache_key("m1", &[888_000, i]);
            router.insert_warm_cache_at(key, 0, 1_500);
        }
        assert_eq!(router.pd_warm_cache.len(), PD_WARM_CACHE_MAX_ENTRIES);
        let after_ttl = 1_000 + PD_WARM_CACHE_MS + 100;
        let post_ttl_key = warm_cache_key("m1", &[777_777]);
        router.insert_warm_cache_at(post_ttl_key.clone(), 256, after_ttl);
        assert!(
            router.pd_warm_cache.len() < 32,
            "expired entries must be swept when inserting at capacity, got len={}",
            router.pd_warm_cache.len()
        );
        assert!(router.pd_warm_cache.contains_key(&post_ttl_key));
    }

    #[test]
    fn body_token_ids_supports_completions_and_chat_messages() {
        let tk_json = br#"{
            "version": "1.0",
            "truncation": null,
            "padding": null,
            "added_tokens": [],
            "normalizer": null,
            "pre_tokenizer": {"type": "Whitespace"},
            "post_processor": null,
            "decoder": null,
            "model": {
                "type": "WordLevel",
                "vocab": {"<unk>": 0, "user": 1, "hello": 2, "world": 3, "assistant": 4},
                "unk_token": "<unk>"
            }
        }"#;
        let tk = tokenizers::Tokenizer::from_bytes(tk_json).unwrap();

        let router = Router::new();
        router.prefix_hasher.seed_for_test(
            "m1",
            tk,
            "{% for m in messages %}{{ m.role }} {{ m.content }} {% endfor %}assistant",
        );

        let comp_body = br#"{"model":"m1","prompt":"hello world"}"#;
        assert_eq!(router.body_token_ids("m1", comp_body), Some(vec![2, 3]));

        let chat_body = br#"{"model":"m1","messages":[{"role":"user","content":"hello world"}]}"#;
        assert_eq!(
            router.body_token_ids("m1", chat_body),
            Some(vec![1, 2, 3, 4])
        );
    }

    /// Rig finding: pd_split stage routing needs prefix hashes even when the
    /// strategy is not prefix_affinity — otherwise the warm signal is always
    /// absent and the decode pool is never used.
    #[test]
    fn pd_split_model_computes_hashes_under_any_strategy() {
        let router = Router::with_strategy(Box::new(strategy::LeastPending));
        assert!(!router.model_has_role_pools("m1"));
        router.upsert_endpoint(ep_with_role("m1", 0, ReplicaRole::Prefill));
        assert!(router.model_has_role_pools("m1"));
        // Replicated model → hashing stays off for non-affinity strategies.
        router.upsert_endpoint(ready_ep("m2", 0, 1));
        assert!(!router.model_has_role_pools("m2"));
    }

    #[tokio::test]
    async fn predicted_ttft_and_agent_headers_compute_prefix_hashes_on_replicated_model() {
        let tk_json = br#"{
            "version": "1.0",
            "truncation": null,
            "padding": null,
            "added_tokens": [],
            "normalizer": null,
            "pre_tokenizer": {"type": "Whitespace"},
            "post_processor": null,
            "decoder": null,
            "model": {
                "type": "WordLevel",
                "vocab": {"<unk>": 0, "user": 1, "hello": 2, "world": 3, "assistant": 4},
                "unk_token": "<unk>"
            }
        }"#;
        let repeated = vec!["hello"; 32].join(" ");
        let body = serde_json::json!({ "model": "m-rep", "prompt": repeated })
            .to_string()
            .into_bytes();

        // 1. PredictedTtft on a replicated (non-PD) model MUST compute non-empty prefix hashes!
        let r_ttft = Router::with_strategy(Box::new(strategy::PredictedTtft));
        r_ttft.prefix_hasher.seed_for_test(
            "m-rep",
            tokenizers::Tokenizer::from_bytes(tk_json).expect("tk"),
            "{% for m in messages %}{{ m.role }} {{ m.content }} {% endfor %}assistant",
        );
        r_ttft.upsert_endpoint(ready_ep("m-rep", 0, 1));
        assert!(!r_ttft.model_has_role_pools("m-rep"));
        assert!(r_ttft.strategy_uses_prefix_hashes());
        let (hashes_ttft, _) = r_ttft
            .body_route_hints("m-rep", &body, Some("t1"), Some("s1"))
            .await;
        assert_eq!(
            hashes_ttft.as_ref().map(Vec::len),
            Some(2),
            "predicted_ttft must hash 32 tokens into 2x16-token blocks on replicated deployments"
        );

        // 2. LeastPending skips hashing by default, but computes hashes when force_prefix_hash=true
        //    (Agent branch lifecycle headers present).
        let r_lp = Router::with_strategy(Box::new(strategy::LeastPending));
        r_lp.prefix_hasher.seed_for_test(
            "m-rep",
            tokenizers::Tokenizer::from_bytes(tk_json).expect("tk"),
            "{% for m in messages %}{{ m.role }} {{ m.content }} {% endfor %}assistant",
        );
        r_lp.upsert_endpoint(ready_ep("m-rep", 0, 1));
        let (hashes_default, _) = r_lp
            .body_route_hints_with_agent("m-rep", &body, Some("t1"), Some("s1"), false)
            .await;
        assert!(hashes_default.is_none());
        let (hashes_agent, _) = r_lp
            .body_route_hints_with_agent("m-rep", &body, Some("t1"), Some("s1"), true)
            .await;
        assert_eq!(
            hashes_agent.as_ref().map(Vec::len),
            Some(2),
            "agent branch headers must enable prefix hashing even under least_pending"
        );
    }

    /// Both controller response shapes must yield the matched-token count
    /// (rig: the live controller nests it under `layout_info`; the docs show
    /// the flat form).
    #[test]
    fn controller_lookup_response_shapes() {
        let nested: serde_json::Value = serde_json::json!({
            "event_id": "Lookupff0e",
            "layout_info": { "qwen25-7b-0": ["LocalCPUBackend", 569] }
        });
        assert_eq!(max_matched_tokens(&nested), Some(569));
        let flat: serde_json::Value = serde_json::json!({
            "event_id": "x",
            "default_kv_instance": ["L1Dram", 512]
        });
        assert_eq!(max_matched_tokens(&flat), Some(512));
        // No match → 0 / absent → None
        let empty: serde_json::Value = serde_json::json!({
            "event_id": "x", "layout_info": {}
        });
        assert_eq!(max_matched_tokens(&empty), None);
        // Multiple instances → the deepest match wins
        let multi: serde_json::Value = serde_json::json!({
            "event_id": "x",
            "layout_info": { "a": ["L1Dram", 256], "b": ["L1Dram", 569] }
        });
        assert_eq!(max_matched_tokens(&multi), Some(569));

        // Router lookup filters by model prefix (`{model_uid}-*`) so a second
        // model sharing the same Nebula KV manager cannot trigger a false warm hit.
        let shared_ctrl: serde_json::Value = serde_json::json!({
            "event_id": "LookupShared",
            "layout_info": {
                "qwen25-7b-0": ["L1Dram", 512],
                "llama3-8b-0": ["L1Dram", 2048]
            }
        });
        assert_eq!(
            lookup_matched_tokens_for_router(
                &shared_ctrl,
                "qwen25-7b",
                Some("default_kv_instance")
            ),
            512
        );
        assert_eq!(
            lookup_matched_tokens_for_router(
                &shared_ctrl,
                "mistral-7b",
                Some("default_kv_instance")
            ),
            0,
            "unrelated model on shared KV manager must not inherit another model's warm tokens"
        );
        assert_eq!(
            lookup_matched_tokens_for_router(&flat, "qwen25-7b", Some("default_kv_instance")),
            512,
            "single-instance fallback key resolves when configured"
        );
    }

    #[test]
    fn pd_split_remote_warm_hit_records_saved_prefill_tokens_and_respects_model_block_size() {
        let router = Router::new();
        router.upsert_endpoint(ep_with_role("m_pd", 0, ReplicaRole::Prefill));
        router.upsert_endpoint(ep_with_role("m_pd", 1, ReplicaRole::Decode));

        // Configure model m_pd with 64-token blocks (e.g. MLA / TokenSpeed prefix_granularity)
        router.register_model_spec(&common::ModelSpec {
            model_uid: "m_pd".into(),
            model_name: "DeepSeek-R1".into(),
            model_source: common::ModelSource::Local,
            model_path: None,
            engine_type: Some("tokenspeed".into()),
            docker_image: None,
            config: Some(common::ModelConfig {
                block_size: Some(64),
                ..Default::default()
            }),
            labels: Default::default(),
            created_at_ms: 0,
            updated_at_ms: 0,
            created_by: None,
        });
        assert_eq!(router.prefix_hasher.block_size_for("m_pd"), 64);

        let h0: [u8; 32] = [0xaa; 32];
        let h1: [u8; 32] = [0xbb; 32];
        let hashes = [h0, h1];

        // Controller reported 384 matched tokens in remote lm:// (no local ZMQ kv-events).
        router.record_pd_warm_prefix_tokens("m_pd", h0, 384);
        let ep = router
            .route(&ctx_with_session(None), "m_pd", Some(&hashes), true)
            .unwrap();
        assert_eq!(ep.replica_id, 1);
        assert_eq!(ep.role, ReplicaRole::Decode);
        assert_eq!(router.saved_prefill_tokens("m_pd"), 384);
    }

    #[test]
    fn pd_split_empty_pool_falls_back_with_counter() {
        let router = Router::new();
        // Only a decode replica exists → cold traffic (wants prefill) falls back.
        router.upsert_endpoint(ep_with_role("m1", 0, ReplicaRole::Decode));
        let ep = router
            .route(&ctx_with_session(None), "m1", None, false)
            .unwrap();
        assert_eq!(ep.replica_id, 0);
        assert_eq!(router.stage_fallback_total("prefill"), 1);
        assert_eq!(router.stage_fallback_total("decode"), 0);
    }

    /// Batch 6.4 (Account): the counter only counts what the *served* replica held, and a
    /// cold request saves nothing.
    #[test]
    fn saved_prefill_tokens_counts_only_the_served_replicas_prefix() {
        let router = Router::new();
        router.upsert_endpoint(ready_ep("m1", 0, 0));
        let h: [u8; 32] = [0x77; 32];

        // Cold: nothing indexed yet -> no savings.
        let ctx = ctx_with_session(None);
        router
            .route(&ctx, "m1", Some(std::slice::from_ref(&h)), false)
            .unwrap();
        assert_eq!(
            router.saved_prefill_tokens("m1"),
            0,
            "cold request saved nothing"
        );

        // Replica 0 now holds the prefix: the next request routes there and saves
        // 1 block = 16 tokens (the block size the hash chain is built on).
        router.prefix_index().apply(
            "m1",
            0,
            &[kv_events::KvEvent::Stored {
                block_hashes: vec![h.to_vec()],
                medium: None,
            }],
            100,
        );
        router
            .route(&ctx, "m1", Some(std::slice::from_ref(&h)), false)
            .unwrap();
        assert_eq!(router.saved_prefill_tokens("m1"), 16);

        // Three matched blocks -> 48 tokens on top.
        let chain: Vec<[u8; 32]> = (0..3).map(|i| [0x80 + i as u8; 32]).collect();
        for hash in &chain {
            router.prefix_index().apply(
                "m1",
                0,
                &[kv_events::KvEvent::Stored {
                    block_hashes: vec![hash.to_vec()],
                    medium: None,
                }],
                200,
            );
        }
        router.route(&ctx, "m1", Some(&chain), false).unwrap();
        assert_eq!(router.saved_prefill_tokens("m1"), 16 + 48);
    }

    /// Silent degradation this counter exists for: with no `/stats/` the short-prompt
    /// bypass cannot be evaluated, and the A/B harness measured a single-replica pool
    /// while everything looked healthy.
    #[test]
    fn stage_decisions_report_missing_stats_instead_of_silently_degrading() {
        let router = Router::new();
        router.upsert_endpoint(ep_with_role("m1", 0, ReplicaRole::Prefill));
        router.upsert_endpoint(ep_with_role("m1", 1, ReplicaRole::Decode));

        // Short prompt, no stats anywhere: bypass impossible -> counted as stats-blind.
        let short = [[0x11u8; 32], [0x22u8; 32]];
        router
            .route(&ctx_with_session(None), "m1", Some(&short), false)
            .unwrap();
        assert_eq!(router.pd_short_bypass_total(), 0);
        assert_eq!(router.stage_stats_missing("short_bypass"), 1);

        // Once the Decode replica reports fresh stats the bypass can be evaluated and
        // the blindness counter stops moving.
        let now = now_ms();
        router.upsert_stats(EndpointStats {
            model_uid: "m1".into(),
            replica_id: 1,
            last_updated_ms: now,
            pending_requests: 0,
            kv_cache_usage: Some(0.1),
            ..Default::default()
        });
        router
            .route(&ctx_with_session(None), "m1", Some(&short), false)
            .unwrap();
        assert_eq!(router.pd_short_bypass_total(), 1);
        assert_eq!(router.stage_stats_missing("short_bypass"), 1);
    }

    #[test]
    fn pd_split_two_tier_decode_locality_prefers_local_vram_owner() {
        // 1 Prefill (r0) + 2 Decode (r1, r2).
        // Both Prefill r0 and Decode r2 have stored prefix H (e.g. r2 served an
        // earlier turn and r0 later stored H again). Under both LeastPending and
        // PrefixAffinity, a warm request for H must prefer Decode r2 (Tier-1
        // Node-local GPU hit, skipping TCP KV shuffle) over Decode r1 (which
        // would have to pull KV over HTTP from Nebula KV store), without counting
        // an owner_unavailable fallback.
        for strategy in [
            Box::new(strategy::LeastPending) as Box<dyn RoutingStrategy>,
            Box::new(strategy::PrefixAffinity) as Box<dyn RoutingStrategy>,
        ] {
            let router = Router::with_strategy(strategy);
            router.upsert_endpoint(ep_with_role("m1", 0, ReplicaRole::Prefill));
            router.upsert_endpoint(ep_with_role("m1", 1, ReplicaRole::Decode));
            router.upsert_endpoint(ep_with_role("m1", 2, ReplicaRole::Decode));

            let h: [u8; 32] = [0x42; 32];
            router.prefix_index().apply(
                "m1",
                2,
                &[kv_events::KvEvent::Stored {
                    block_hashes: vec![h.to_vec()],
                    medium: None,
                }],
                100,
            );
            router.prefix_index().apply(
                "m1",
                0,
                &[kv_events::KvEvent::Stored {
                    block_hashes: vec![h.to_vec()],
                    medium: None,
                }],
                200,
            );

            let ep = router
                .route(
                    &ctx_with_session(None),
                    "m1",
                    Some(std::slice::from_ref(&h)),
                    false,
                )
                .unwrap();
            assert_eq!(
                ep.replica_id, 2,
                "Decode replica 2 holds H in local VRAM and must be preferred over Decode replica 1"
            );
            assert_eq!(router.pd_decode_local_hit_total(), 1);
            assert_eq!(
                router.strategy_fallback_total("prefix_affinity", "owner_unavailable"),
                0,
                "multi-owner candidate-scoped lookup must not report owner_unavailable when a Decode replica holds the prefix"
            );
        }
    }

    #[test]
    fn pd_split_saturated_prefill_spills_cold_traffic_to_idle_decode() {
        let router = Router::new();
        router.upsert_endpoint(ep_with_role("m1", 0, ReplicaRole::Prefill));
        router.upsert_endpoint(ep_with_role("m1", 1, ReplicaRole::Decode));

        let now = now_ms();
        // Prefill replica 0 is busy (pending_requests = 2), while Decode replica 1
        // initially has NO stats (None): must NOT be treated as pending=0 even when
        // spillover is enabled.
        router.upsert_stats(EndpointStats {
            model_uid: "m1".into(),
            replica_id: 0,
            last_updated_ms: now,
            pending_requests: 2,
            kv_cache_usage: Some(0.2),
            ..Default::default()
        });

        // By default (DEFAULT_PD_PREFILL_SPILLOVER_PENDING = 0), spillover is off.
        router.upsert_stats(EndpointStats {
            model_uid: "m1".into(),
            replica_id: 1,
            last_updated_ms: now,
            pending_requests: 0,
            kv_cache_usage: Some(0.1),
            ..Default::default()
        });
        let ep_default = router
            .route(&ctx_with_session(None), "m1", None, false)
            .unwrap();
        assert_eq!(
            ep_default.replica_id, 0,
            "by default spillover is disabled (0) so cold traffic stays on Prefill"
        );
        assert_eq!(router.stage_prefill_spillover_total(), 0);

        // Opt in to spillover (threshold = 1), but if Decode replica 1 lacks fresh
        // stats, it must NOT be treated as pending=0.
        router.set_pd_prefill_spillover_pending(1);
        router.remove_stats("m1", 1);
        let ep_no_decode_stats = router
            .route(&ctx_with_session(None), "m1", None, false)
            .unwrap();
        assert_eq!(
            ep_no_decode_stats.replica_id, 0,
            "Decode replica without stats must not be treated as pending=0"
        );
        assert_eq!(router.stage_prefill_spillover_total(), 0);

        // Once Decode replica 1 reports fresh stats with pending_requests = 0,
        // opt-in spillover routes cold request to Decode replica 1.
        router.upsert_stats(EndpointStats {
            model_uid: "m1".into(),
            replica_id: 1,
            last_updated_ms: now,
            pending_requests: 0,
            kv_cache_usage: Some(0.1),
            ..Default::default()
        });

        let ep = router
            .route(&ctx_with_session(Some("cold-sess")), "m1", None, false)
            .unwrap();
        assert_eq!(
            ep.replica_id, 1,
            "cold request must spill over to idle Decode (kv_both) replica when opted in and Prefill replica is saturated"
        );
        assert_eq!(router.stage_prefill_spillover_total(), 1);
        assert_eq!(
            router
                .session_affinity
                .get(&session_key(None, "cold-sess"))
                .map(|e| e.value().clone()),
            Some(("m1".to_string(), 1)),
            "spilled request handled by Decode replica anchors session directly on that Decode replica"
        );
    }

    #[test]
    fn replicated_ignores_stage_filtering() {
        let router = Router::new();
        router.upsert_endpoint(ready_ep("m1", 0, 1));
        router.upsert_endpoint(ready_ep("m1", 1, 1));
        let ep = router
            .route(&ctx_with_session(None), "m1", None, false)
            .unwrap();
        assert!(ep.replica_id <= 1);
        assert_eq!(router.stage_fallback_total("prefill"), 0);
    }

    #[test]
    fn prefix_affinity_routes_to_owner_and_counts_fallback() {
        let router = Router::with_strategy(Box::new(strategy::PrefixAffinity));
        router.upsert_endpoint(ready_ep("m1", 0, 1));
        router.upsert_endpoint(ready_ep("m1", 1, 1));
        // Learn from a (synthetic) KV event: replica 1 holds hash H.
        let h: [u8; 32] = [7; 32];
        router.prefix_index().apply(
            "m1",
            1,
            &[kv_events::KvEvent::Stored {
                block_hashes: vec![h.to_vec()],
                medium: None,
            }],
            1,
        );
        let ctx = ExecutionContext {
            request_id: "r".into(),
            session_id: None,
            tenant_id: None,
            priority: None,
            deadline_ms: None,
            budget_tokens: None,
            pinned_replica_id: None,
            inference_hint: None,
            hint_trusted: false,
        };
        let ep = router
            .route(&ctx, "m1", Some(std::slice::from_ref(&h)), false)
            .unwrap();
        assert_eq!(ep.replica_id, 1);
        // Unknown prefix → least_pending fallback, counted as no_signal.
        let ep2 = router.route(&ctx, "m1", None, false).unwrap();
        assert!(ep2.replica_id <= 1);
        assert_eq!(
            router.strategy_fallback_total("prefix_affinity", "no_signal"),
            1
        );
        // Owner known but drained (not a candidate) → owner_unavailable,
        // never a hard failure.
        let mut drained = ready_ep("m1", 1, 1);
        drained.status = EndpointStatus::Draining;
        router.upsert_endpoint(drained);
        let ep3 = router
            .route(&ctx, "m1", Some(std::slice::from_ref(&h)), false)
            .unwrap();
        assert_eq!(ep3.replica_id, 0);
        assert_eq!(
            router.strategy_fallback_total("prefix_affinity", "owner_unavailable"),
            1
        );
    }

    #[test]
    fn plan_version_filters_stale_endpoints() {
        let router = Router::new();
        router.upsert_endpoint(ready_ep("m1", 0, 1));
        router.upsert_endpoint(ready_ep("m1", 1, 2));
        let ctx = ExecutionContext {
            request_id: "r1".into(),
            session_id: None,
            tenant_id: None,
            priority: None,
            deadline_ms: None,
            budget_tokens: None,
            pinned_replica_id: None,
            inference_hint: None,
            hint_trusted: false,
        };

        let ep = router
            .route_with_plan_version(&ctx, "m1", 2, None, false)
            .unwrap();
        assert_eq!(ep.replica_id, 1);
        assert_eq!(ep.plan_version, 2);

        let err = router
            .route_with_plan_version(&ctx, "m1", 99, None, false)
            .unwrap_err();
        assert!(matches!(err, RouteError::NoEndpoint));
    }

    #[test]
    fn per_model_plan_version_independent() {
        let router = Router::new();
        router.set_plan_version("m1", 3);
        router.set_plan_version("m2", 7);
        assert_eq!(router.plan_version_for("m1"), Some(3));
        assert_eq!(router.plan_version_for("m2"), Some(7));
        router.clear_plan_version("m1");
        assert_eq!(router.plan_version_for("m1"), None);
        assert_eq!(router.plan_version_for("m2"), Some(7));

        router.upsert_endpoint(ready_ep("m2", 0, 7));
        router.upsert_endpoint(ready_ep("m2", 1, 6)); // stale
        let ctx = ExecutionContext {
            request_id: "r".into(),
            session_id: None,
            tenant_id: None,
            priority: None,
            deadline_ms: None,
            budget_tokens: None,
            pinned_replica_id: None,
            inference_hint: None,
            hint_trusted: false,
        };
        let ep = router
            .route_with_plan_version(&ctx, "m2", 7, None, false)
            .unwrap();
        assert_eq!(ep.replica_id, 0);
    }

    #[test]
    fn draining_endpoints_are_not_selected() {
        let router = Router::new();
        let mut ep = ready_ep("m1", 0, 1);
        ep.status = EndpointStatus::Draining;
        router.upsert_endpoint(ep);
        let ctx = ExecutionContext {
            request_id: "r1".into(),
            session_id: None,
            tenant_id: None,
            priority: None,
            deadline_ms: None,
            budget_tokens: None,
            pinned_replica_id: None,
            inference_hint: None,
            hint_trusted: false,
        };
        assert!(matches!(
            router
                .route_with_plan_version(&ctx, "m1", 1, None, false)
                .unwrap_err(),
            RouteError::NoEndpoint
        ));
    }

    #[test]
    fn pd_split_short_prompt_bypasses_prefill_to_unsaturated_decode() {
        let router = Router::new();
        router.upsert_endpoint(ep_with_role("m1", 0, ReplicaRole::Prefill));
        router.upsert_endpoint(ep_with_role("m1", 1, ReplicaRole::Decode));

        let short_hashes = [[0x11u8; 32], [0x22u8; 32]];
        // When Decode replica 1 has NO stats (`None`), it must NOT be treated as
        // `pending_requests = 0` — short prompt stays on Prefill.
        let ep_no_stats = router
            .route(&ctx_with_session(None), "m1", Some(&short_hashes), false)
            .unwrap();
        assert_eq!(ep_no_stats.replica_id, 0);
        assert_eq!(router.pd_short_bypass_total(), 0);

        // Once Decode replica 1 reports fresh unsaturated stats (pending=0),
        // 2 blocks = 32 tokens < DEFAULT_PD_BYPASS_TOKENS (256) bypasses Prefill
        // directly to Decode.
        let now = now_ms();
        router.upsert_stats(EndpointStats {
            model_uid: "m1".into(),
            replica_id: 0,
            last_updated_ms: now,
            pending_requests: 0,
            kv_cache_usage: Some(0.1),
            ..Default::default()
        });
        router.upsert_stats(EndpointStats {
            model_uid: "m1".into(),
            replica_id: 1,
            last_updated_ms: now,
            pending_requests: 0,
            kv_cache_usage: Some(0.1),
            ..Default::default()
        });
        let ep = router
            .route(&ctx_with_session(None), "m1", Some(&short_hashes), false)
            .unwrap();
        assert_eq!(ep.replica_id, 1);
        assert_eq!(router.pd_short_bypass_total(), 1);

        // Long cold prompt (16 blocks = 256 tokens >= 256) goes to Prefill.
        let long_hashes = [[0x33u8; 32]; 16];
        let ep_long = router
            .route(&ctx_with_session(None), "m1", Some(&long_hashes), false)
            .unwrap();
        assert_eq!(ep_long.replica_id, 0);
        assert_eq!(router.pd_short_bypass_total(), 1);

        // When Decode is busy (pending=3) and Prefill is idle (pending=0),
        // short prompt does NOT bypass to saturated Decode.
        router.upsert_stats(EndpointStats {
            model_uid: "m1".into(),
            replica_id: 1,
            last_updated_ms: now,
            pending_requests: 3,
            kv_cache_usage: Some(0.4),
            ..Default::default()
        });
        let ep_busy = router
            .route(&ctx_with_session(None), "m1", Some(&short_hashes), false)
            .unwrap();
        assert_eq!(ep_busy.replica_id, 0);
        assert_eq!(router.pd_short_bypass_total(), 1);
    }

    #[test]
    fn prefix_affinity_multi_owner_joint_cost_and_congested_spillover() {
        let router = Router::with_strategy(Box::new(strategy::PrefixAffinity));
        router.upsert_endpoint(ready_ep("m1", 0, 1));
        router.upsert_endpoint(ready_ep("m1", 1, 1));

        let h: [u8; 32] = [0x55; 32];
        router.prefix_index().apply(
            "m1",
            0,
            &[kv_events::KvEvent::Stored {
                block_hashes: vec![h.to_vec()],
                medium: None,
            }],
            100,
        );

        let now = now_ms();
        // Owner replica 0 is congested (pending = 4 => cost 256 > 16 saved tokens),
        // while replica 1 is idle (pending = 0).
        router.upsert_stats(EndpointStats {
            model_uid: "m1".into(),
            replica_id: 0,
            last_updated_ms: now,
            pending_requests: 4,
            kv_cache_usage: Some(0.5),
            ..Default::default()
        });
        router.upsert_stats(EndpointStats {
            model_uid: "m1".into(),
            replica_id: 1,
            last_updated_ms: now,
            pending_requests: 0,
            kv_cache_usage: Some(0.1),
            ..Default::default()
        });

        let ep = router
            .route(
                &ctx_with_session(None),
                "m1",
                Some(std::slice::from_ref(&h)),
                false,
            )
            .unwrap();
        assert_eq!(ep.replica_id, 1);
        assert_eq!(
            router.strategy_fallback_total("prefix_affinity", "owner_congested"),
            1
        );
    }

    #[test]
    fn session_affinity_eviction_does_not_deadlock_over_max_entries() {
        let router = Router::new();
        router.upsert_endpoint(ready_ep("m1", 0, 1));
        for i in 0..=SESSION_AFFINITY_MAX_ENTRIES {
            let sid = format!("sess-{i}");
            let ep = router
                .route(&ctx_with_session(Some(&sid)), "m1", None, false)
                .unwrap();
            assert_eq!(ep.replica_id, 0);
        }
        assert_eq!(router.session_affinity.len(), SESSION_AFFINITY_MAX_ENTRIES);
    }

    #[test]
    fn pd_split_empty_decode_pool_fallback_does_not_count_decode_local_hit() {
        let router = Router::new();
        // Only a Prefill replica is Ready; Decode pool is empty.
        router.upsert_endpoint(ep_with_role("m1", 0, ReplicaRole::Prefill));
        let h: [u8; 32] = [0x99; 32];
        router.prefix_index().apply(
            "m1",
            0,
            &[kv_events::KvEvent::Stored {
                block_hashes: vec![h.to_vec()],
                medium: None,
            }],
            1,
        );

        let ep = router
            .route(
                &ctx_with_session(None),
                "m1",
                Some(std::slice::from_ref(&h)),
                true,
            )
            .unwrap();
        assert_eq!(ep.replica_id, 0);
        assert_eq!(ep.role, ReplicaRole::Prefill);
        assert_eq!(router.stage_fallback_total("decode"), 1);
        assert_eq!(
            router.pd_decode_local_hit_total(),
            0,
            "falling back to a Prefill replica when Decode pool is empty must not count as a Decode local hit"
        );
    }

    #[test]
    fn tool_pause_lease_marks_and_isolates_by_tenant_without_body_spoofing() {
        let router = Router::new();
        router.upsert_endpoint(ep_with_role("m1", 0, ReplicaRole::Prefill));
        router.upsert_endpoint(ep_with_role("m1", 1, ReplicaRole::Decode));
        router.upsert_endpoint(ep_with_role("m1", 2, ReplicaRole::Decode));

        let resp_json = br#"{"choices":[{"index":0,"finish_reason":"tool_calls","message":{"role":"assistant","tool_calls":[{"id":"call_1","type":"function","function":{"name":"bash","arguments":"{}"}}]}}]}"#;
        assert!(response_has_tool_calls(resp_json));

        // Without a server-recorded lease, no session is granted continuation
        // privilege (client-supplied `role:"tool"` cannot spoof privilege).
        assert!(!router.is_tool_continuation_for_tenant(Some("tenant-a"), Some("agent-sess-1")));
        assert!(!router.is_tool_continuation(Some("agent-sess-1")));

        // Server records a tool-pause lease for (tenant-a, agent-sess-1) on Decode replica 2.
        router.mark_tool_pause_for_tenant_at(Some("tenant-a"), "agent-sess-1", "m1", 2, now_ms());
        assert_eq!(router.tool_pause_marked_total(), 1);
        // Tenant B reusing the same x-session-id does NOT inherit Tenant A's
        // continuation privilege or replica affinity.
        assert!(!router.is_tool_continuation_for_tenant(Some("tenant-b"), Some("agent-sess-1")));
        assert!(!router.is_tool_continuation_for_tenant(None, Some("agent-sess-1")));

        // Tenant A claims queue continuation priority once; a second claim
        // without a new `tool_calls` response is rejected (single-use lease).
        assert!(router.is_tool_continuation_for_tenant(Some("tenant-a"), Some("agent-sess-1")));
        assert!(!router.is_tool_continuation_for_tenant(Some("tenant-a"), Some("agent-sess-1")));

        let mut ctx_a = ctx_with_session(Some("agent-sess-1"));
        ctx_a.tenant_id = Some("tenant-a".into());
        let ep_a = router.route(&ctx_a, "m1", None, false).unwrap();
        assert_eq!(ep_a.replica_id, 2);
        assert_eq!(router.tool_continuation_hit_total(), 1);
        assert!(
            !router.has_active_tool_pause_for_tenant(Some("tenant-a"), "agent-sess-1"),
            "lease is invalidated after being used once"
        );

        // Subsequent request on the same session still enjoys normal session
        // affinity on Decode replica 2, but does NOT count as a second tool
        // continuation hit unless a new tool_calls response marks a fresh lease.
        let ep_a2 = router.route(&ctx_a, "m1", None, false).unwrap();
        assert_eq!(ep_a2.replica_id, 2);
        assert_eq!(router.tool_continuation_hit_total(), 1);

        let mut ctx_b = ctx_with_session(Some("agent-sess-1"));
        ctx_b.tenant_id = Some("tenant-b".into());
        let ep_b = router.route(&ctx_b, "m1", None, false).unwrap();
        assert_eq!(
            ep_b.replica_id, 0,
            "tenant-b cold request with same session_id must route to Prefill, not tenant-a's Decode anchor"
        );
        assert_eq!(router.tool_continuation_hit_total(), 1);
    }

    #[test]
    fn body_token_ids_supports_score_query_and_excludes_rerank() {
        let tk_json = br#"{
            "version": "1.0",
            "truncation": null,
            "padding": null,
            "added_tokens": [],
            "normalizer": null,
            "pre_tokenizer": {"type": "Whitespace"},
            "post_processor": null,
            "decoder": null,
            "model": {
                "type": "WordLevel",
                "vocab": {"<unk>": 0, "user": 1, "hello": 2, "world": 3, "assistant": 4},
                "unk_token": "<unk>"
            }
        }"#;
        let tk = tokenizers::Tokenizer::from_bytes(tk_json).unwrap();
        let router = Router::new();
        router.prefix_hasher.seed_for_test("m1", tk, "");

        let score_query = br#"{"model":"m1","query":"hello world","items":["yes","no"]}"#;
        assert_eq!(router.body_token_ids("m1", score_query), Some(vec![2, 3]));

        let score_ids = br#"{"model":"m1","query":[2,3],"label_token_ids":[1,4]}"#;
        assert_eq!(router.body_token_ids("m1", score_ids), Some(vec![2, 3]));

        // /v1/rerank body (`{"query", "documents"}`) must NOT be tokenized as /v1/score.
        let rerank_body = br#"{"model":"m1","query":"hello world","documents":["doc1","doc2"]}"#;
        assert_eq!(router.body_token_ids("m1", rerank_body), None);

        // Requests asking for prompt logits (`echo: true` or `prompt_logprobs > 0`)
        // cannot skip prefill via cached KV pages (TokenSpeed `scheduler.md` §1).
        assert!(Router::body_requires_prompt_logits(
            br#"{"model":"m1","prompt":"hello world","echo":true}"#
        ));
        assert!(Router::body_requires_prompt_logits(
            br#"{"model":"m1","prompt":"hello world","prompt_logprobs":5}"#
        ));
        assert!(!Router::body_requires_prompt_logits(
            br#"{"model":"m1","prompt":"hello world","prompt_logprobs":0}"#
        ));
        assert!(!Router::body_requires_prompt_logits(
            br#"{"model":"m1","prompt":"hello world"}"#
        ));
    }
}

#[cfg(test)]
mod model_alias_tests {
    use super::*;
    use common::{ModelConfig, ModelSource, ModelSpec};

    fn sample_spec(uid: &str, name: &str, served: Option<&str>, path: Option<&str>) -> ModelSpec {
        ModelSpec {
            model_uid: uid.into(),
            model_name: name.into(),
            model_source: ModelSource::Local,
            model_path: path.map(|s| s.into()),
            engine_type: Some("vllm".into()),
            docker_image: None,
            config: served.map(|s| ModelConfig {
                served_model_name: Some(s.into()),
                ..Default::default()
            }),
            labels: Default::default(),
            created_at_ms: 0,
            updated_at_ms: 0,
            created_by: None,
        }
    }

    #[test]
    fn resolve_served_model_name_and_engine_rewrite() {
        let router = Router::new();
        router.register_model_spec(&sample_spec(
            "qwen15_moe_vllm",
            "Qwen/Qwen1.5-MoE-A2.7B-Chat",
            Some("qwen15-moe-vllm"),
            Some("/home/bodesi/models/Qwen1.5-MoE-A2.7B-Chat"),
        ));

        assert_eq!(router.resolve_model("qwen15-moe-vllm"), "qwen15_moe_vllm");
        assert_eq!(
            router.resolve_model("Qwen/Qwen1.5-MoE-A2.7B-Chat"),
            "qwen15_moe_vllm"
        );
        assert_eq!(
            router.get_engine_model_name("qwen15_moe_vllm").as_deref(),
            Some("qwen15-moe-vllm")
        );
    }

    #[test]
    fn experiments_cannot_steal_production_aliases_or_accept_user_traffic() {
        for trial_first in [false, true] {
            let router = Router::new();
            let stable = sample_spec(
                "stable",
                "Org/Weights",
                Some("served"),
                Some("/models/Weights"),
            );
            let mut trial = stable.clone();
            trial.model_uid = "at-experiment".into();
            trial
                .labels
                .insert(common::autotune::EXPERIMENT_LABEL.into(), "job".into());
            for spec in if trial_first {
                [&trial, &stable]
            } else {
                [&stable, &trial]
            } {
                router.register_model_spec(spec);
            }
            for name in ["Org/Weights", "served", "/models/Weights", "Weights"] {
                assert_eq!(router.resolve_model(name), "stable");
            }
            assert_eq!(
                router.get_engine_model_name("at-experiment").as_deref(),
                Some("served")
            );
            let ep: EndpointInfo = serde_json::from_value(serde_json::json!({
                "model_uid":"at-experiment", "replica_id":0, "status":"ready",
                "base_url":"http://127.0.0.1:8000", "engine_type":"vllm"
            }))
            .unwrap();
            router.upsert_endpoint(ep);
            assert!(matches!(
                router.route(&ExecutionContext::default(), "at-experiment", None, false),
                Err(RouteError::NoEndpoint)
            ));
            let privileged = ExecutionContext {
                hint_trusted: true,
                ..Default::default()
            };
            assert!(router
                .route(&privileged, "at-experiment", None, false)
                .is_ok());
            router.clear_model_mappings("at-experiment");
            assert_eq!(router.resolve_model("served"), "stable");
            assert!(!router.experiment_models.contains_key("at-experiment"));
        }
    }

    #[test]
    fn placement_first_sync_and_resync_never_register_trial_aliases() {
        let uid = "at-0123456789abcdef0123456789abcdef";
        let router = Router::new();
        // Exact entry point used by both placement snapshot and watch updates,
        // before the independent spec watch has populated experiment labels.
        router.set_model_mapping(uid, "Org/Weights");
        assert_ne!(router.resolve_model("Org/Weights"), uid);
        router.register_model_spec(&sample_spec("stable", "Org/Weights", Some("served"), None));
        let mut trial = sample_spec(uid, "Org/Weights", Some("served"), None);
        trial
            .labels
            .insert(common::autotune::EXPERIMENT_LABEL.into(), "job".into());
        router.register_model_spec(&trial);
        for _ in 0..2 {
            router.set_model_mapping(uid, "Org/Weights");
            assert_eq!(router.resolve_model("Org/Weights"), "stable");
            assert_eq!(router.resolve_model("served"), "stable");
        }
        assert_eq!(router.get_engine_model_name(uid).as_deref(), Some("served"));
    }

    #[test]
    fn routes_third_party_endpoint_without_plan_version() {
        let router = Router::new();
        // Endpoint registered by PowerLLM without scheduler plan_version (defaults to 0)
        let json = r#"{
            "model_uid": "qwen2.5-7b",
            "replica_id": 0,
            "status": "ready",
            "base_url": "http://10.99.255.102:9997",
            "engine_type": "powerllm"
        }"#;
        let ep: EndpointInfo = serde_json::from_str(json).unwrap();
        router.upsert_endpoint(ep);

        let ctx = ExecutionContext::default();
        let selected = router.route(&ctx, "qwen2.5-7b", None, false).unwrap();
        assert_eq!(selected.model_uid, "qwen2.5-7b");
        assert_eq!(selected.replica_id, 0);
        assert_eq!(
            selected.base_url.as_deref(),
            Some("http://10.99.255.102:9997")
        );
        assert_eq!(selected.engine_type.as_deref(), Some("powerllm"));
    }
}

#[cfg(test)]
mod model_spec_update_tests {
    use super::*;

    fn spec(uid: &str, name: &str, served: Option<&str>) -> ModelSpec {
        ModelSpec {
            model_uid: uid.into(),
            model_name: name.into(),
            model_source: common::ModelSource::Local,
            model_path: Some("/models/some-path".into()),
            engine_type: Some("vllm".into()),
            docker_image: None,
            config: served.map(|s| {
                serde_json::from_str(&format!(r#"{{"served_model_name":"{s}"}}"#)).unwrap()
            }),
            labels: Default::default(),
            created_at_ms: 0,
            updated_at_ms: 0,
            created_by: None,
        }
    }

    /// Regression: updating a spec re-registers mappings via
    /// clear_model_mappings, which used to get+remove the same
    /// `model_names` key under one read guard and deadlock the shard
    /// (froze the whole router on a real-machine spec update).
    #[test]
    fn spec_update_does_not_deadlock() {
        let router = Router::new();
        router.register_model_spec(&spec("m1", "Org/Model-A", Some("m1")));
        router.register_model_spec(&spec("m1", "Org/Model-B", Some("m1")));
        let (tx, rx) = std::sync::mpsc::channel();
        let r = router.clone();
        std::thread::spawn(move || {
            for _ in 0..50 {
                r.register_model_spec(&spec("m1", "Org/Model-A", Some("m1")));
                r.register_model_spec(&spec("m1", "Org/Model-B", Some("m1")));
            }
            tx.send(()).unwrap();
        });
        rx.recv_timeout(std::time::Duration::from_secs(10))
            .expect("spec re-registration deadlocked (DashMap get+remove on same key)");
        assert_eq!(router.resolve_model("Org/Model-B"), "m1");
        assert_eq!(router.resolve_model("m1"), "m1");
    }
}

#[cfg(test)]
mod tool_call_scanner_tests {
    use super::*;

    const CHUNK: &[u8] = br#"data: {"choices":[{"index":0,"delta":{"tool_calls":[{"id":"call_1","type":"function"}]}}]}
"#;

    #[test]
    fn detects_tool_calls_inside_one_chunk() {
        let mut s = ToolCallScanner::default();
        assert!(s.feed(CHUNK));
    }

    #[test]
    fn detects_tool_calls_split_across_chunk_boundaries() {
        // Every possible split point of the marker must be detected: a TCP/SSE
        // chunk boundary can land anywhere inside the literal.
        for split in 1..CHUNK.len() {
            let mut s = ToolCallScanner::default();
            let hit = s.feed(&CHUNK[..split]) || s.feed(&CHUNK[split..]);
            assert!(
                hit,
                "marker missed when the chunk boundary fell at byte {split}"
            );
        }
    }

    #[test]
    fn ignores_streams_without_tool_calls_and_binary_tails() {
        let mut s = ToolCallScanner::default();
        assert!(!s.feed(b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n"));
        assert!(!s.feed(b"data: {\"choices\":[{\"delta\":{}}]}\n"));
        // Non-UTF8 bytes must not be treated as a hit (and must not panic).
        assert!(!s.feed(&[0xff, 0xfe, 0x00]));
        assert!(!s.feed(b"data: [DONE]\n"));
    }

    #[test]
    fn finish_reason_tool_calls_is_detected() {
        let mut s = ToolCallScanner::default();
        assert!(s.feed(b"data: {\"choices\":[{\"finish_reason\":\"tool_calls\"}]}\n"));
    }

    #[test]
    fn detects_tool_calls_when_sse_line_exceeds_8kib_with_long_arguments_suffix() {
        let mut s = ToolCallScanner::default();
        let prefix = br#"data: {"choices":[{"index":0,"delta":{"tool_calls":[{"id":"call_1","function":{"arguments":""#;
        let long_args = vec![b'a'; 12 * 1024];
        let suffix = br#""}}]}}]}
"#;
        assert!(!s.feed(prefix));
        assert!(!s.feed(&long_args));
        assert!(s.feed(suffix));
    }

    #[test]
    fn tool_pause_pin_prefix_is_chunk_aligned_and_per_replica() {
        // Nebula KV keys/pins KV in 256-token chunks: a shorter prefix has nothing to pin.
        assert_eq!(pin_prefix_len(0, 4096), 0);
        assert_eq!(pin_prefix_len(255, 4096), 0);
        assert_eq!(pin_prefix_len(256, 4096), 256);
        assert_eq!(pin_prefix_len(1_000, 4096), 768);
        assert_eq!(pin_prefix_len(10_000, 4096), 4096);
        assert_eq!(pin_prefix_len(1_000, 700), 512);

        let router = Router::with_strategy(Box::new(LeastPending));
        let live = now_ms() + 60_000;
        // The stash is normally written by `body_route_hints` behind the env gate;
        // seed it directly so the claim path is tested without touching process env.
        router
            .session_prefix_ids
            .insert(session_key(None, "s1"), (vec![7u32; 1_000], live));
        let (instance, tokens) = router
            .take_pin_tokens(None, "s1", "m1", 3)
            .expect("claim chunk-aligned prefix");
        // `/pin` is addressed per replica, never the cluster-wide lookup instance id.
        assert_eq!(instance, "m1-3");
        assert_eq!(tokens.len(), 768);
        // Consumed once per pause: a stale stash must not pin a later, unrelated turn.
        assert!(router.take_pin_tokens(None, "s1", "m1", 3).is_none());

        // Sub-chunk prefixes are not addressable.
        router
            .session_prefix_ids
            .insert(session_key(None, "s2"), (vec![1u32; 200], live));
        assert!(router.take_pin_tokens(None, "s2", "m1", 3).is_none());

        // A stale stash (past the Tool-Pause TTL) must not pin an hours-old prefix.
        router.session_prefix_ids.insert(
            session_key(None, "s4"),
            (vec![3u32; 512], now_ms().saturating_sub(1)),
        );
        assert!(router.take_pin_tokens(None, "s4", "m1", 3).is_none());

        // Tenant isolation: another tenant's session id cannot claim the prefix.
        router
            .session_prefix_ids
            .insert(session_key(Some("t-a"), "s3"), (vec![2u32; 512], live));
        assert!(router.take_pin_tokens(Some("t-b"), "s3", "m1", 3).is_none());
        assert!(router.take_pin_tokens(Some("t-a"), "s3", "m1", 3).is_some());
    }

    #[test]
    fn tool_pause_pin_is_skipped_without_a_controller() {
        // No controller configured (this test never sets the env): the pin is counted as
        // skipped instead of silently pretending the prefix is protected.
        if tool_pause_pin_base_from_env().is_some() {
            return; // dev shell has a controller configured; the skip path cannot occur.
        }
        let router = Router::new();
        router.mark_tool_pause_for_tenant(Some("t1"), "pin-skip", "m1", 0);
        let (ok, failed, skipped, tokens) = router.tool_pause_pin_stats();
        assert_eq!((ok, failed, tokens), (0, 0, 0));
        assert_eq!(skipped, 1);
        // The queue/anchoring lease is unaffected by a skipped pin.
        assert!(router.has_active_tool_pause_for_tenant(Some("t1"), "pin-skip"));
    }

    #[test]
    fn tool_pause_lease_anchors_even_if_session_affinity_evicted_and_isolates_model() {
        let router = Router::new();
        let make_ep = |model_uid: &str, replica_id: u32, port: u16| EndpointInfo {
            model_uid: model_uid.into(),
            replica_id,
            plan_version: 1,
            node_id: format!("n{replica_id}"),
            endpoint_kind: common::EndpointKind::NativeHttp,
            api_flavor: "openai".into(),
            status: EndpointStatus::Ready,
            last_heartbeat_ms: 0,
            status_detail: None,
            grpc_target: None,
            base_url: Some(format!("http://127.0.0.1:{port}")),
            engine_type: Some("vllm".into()),
            role: ReplicaRole::Mixed,
        };
        router.upsert_endpoint(make_ep("m1", 0, 8000));
        router.upsert_endpoint(make_ep("m1", 1, 8001));
        router.upsert_endpoint(make_ep("m2", 0, 8002));

        router.mark_tool_pause_for_tenant(Some("tenant_a"), "sess-1", "m1", 1);
        // Simulate session_affinity eviction while tool_pause_leases still holds the lease.
        router.session_affinity.clear();

        let ctx = ExecutionContext {
            session_id: Some("sess-1".into()),
            tenant_id: Some("tenant_a".into()),
            ..Default::default()
        };

        // Routing to a DIFFERENT model ("m2") with the same session must NOT consume m1's lease.
        let ep_m2 = router.route(&ctx, "m2", None, false).unwrap();
        assert_eq!(ep_m2.model_uid, "m2");
        assert_eq!(router.tool_continuation_hit_total(), 0);
        assert!(router.has_active_tool_pause_for_tenant(Some("tenant_a"), "sess-1"));

        // Routing to "m1" consumes the lease and anchors to replica 1 even though session_affinity was empty.
        let ep_m1 = router.route(&ctx, "m1", None, false).unwrap();
        assert_eq!(ep_m1.replica_id, 1);
        assert_eq!(router.tool_continuation_hit_total(), 1);
        assert!(!router.has_active_tool_pause_for_tenant(Some("tenant_a"), "sess-1"));
    }
}

#[cfg(test)]
mod sse_decode_tracker_tests {
    use super::*;

    #[test]
    fn ignores_role_only_finish_usage_and_done_frames() {
        let t0 = std::time::Instant::now();
        let mut tracker = SseDecodeTracker::default();
        // 1. Role-only initial frame (0 tokens)
        tracker.feed_at(
            b"data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"\"}}]}\n\n",
            t0,
        );
        // 2. Three content token frames (1 first token + 2 decode tokens)
        tracker.feed_at(
            b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hello\"}}]}\n\n",
            t0 + std::time::Duration::from_millis(10),
        );
        tracker.feed_at(
            b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\" world\"}}]}\n\n",
            t0 + std::time::Duration::from_millis(30),
        );
        tracker.feed_at(
            b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"!\"}}]}\n\n",
            t0 + std::time::Duration::from_millis(50),
        );
        // 3. Finish frame with empty delta (0 tokens)
        tracker.feed_at(
            b"data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            t0 + std::time::Duration::from_millis(50),
        );
        // 4. Usage tail frame with empty choices (0 delta tokens, no completion_tokens override)
        tracker.feed_at(
            b"data: {\"choices\":[]}\n\n",
            t0 + std::time::Duration::from_millis(50),
        );
        // 5. Done marker (0 tokens)
        tracker.feed_at(
            b"data: [DONE]\n\n",
            t0 + std::time::Duration::from_millis(50),
        );

        assert_eq!(tracker.decode_tokens(), 2);
        let tpot = tracker
            .finish_tpot_at(t0 + std::time::Duration::from_millis(50))
            .unwrap();
        assert!((tpot - 0.020).abs() < 1e-6);
    }

    #[test]
    fn honors_usage_completion_tokens_and_handles_split_tcp_chunks() {
        let mut tracker = SseDecodeTracker::default();
        let stream = concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\"}}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"tok1 tok2\"}}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5,\"total_tokens\":15}}\n\n",
            "data: [DONE]\n"
        );
        for chunk in stream.as_bytes().chunks(7) {
            tracker.feed(chunk);
        }
        // completion_tokens = 5 => decode_tokens after first token = 4
        assert_eq!(tracker.decode_tokens(), 4);
    }

    #[test]
    fn counts_legacy_completions_and_tool_call_argument_deltas() {
        let mut tracker = SseDecodeTracker::default();
        tracker.feed(b"data: {\"choices\":[{\"index\":0,\"text\":\"abc\"}]}\n\n");
        tracker.feed(b"data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"name\":\"get_weather\",\"arguments\":\"\"}}]}}]}\n\n");
        tracker.feed(b"data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"city\\\":\\\"NYC\\\"}\"}}]}}]}\n\n");
        // 3 token frames total => 2 decode tokens after first token
        assert_eq!(tracker.decode_tokens(), 2);
    }
}

#[cfg(test)]
mod sse_error_frame_tests {
    use super::*;

    #[test]
    fn frame_is_valid_openai_sse_without_done() {
        let frame = sse_error_frame("upstream_stream_timeout", "upstream stalled");
        let text = std::str::from_utf8(&frame).expect("utf8");
        assert!(text.starts_with("data: "), "{text}");
        assert!(
            text.ends_with("\n\n"),
            "SSE frames must end with a blank line"
        );
        assert!(
            !text.contains("[DONE]"),
            "an error frame must not claim the stream finished"
        );
        let payload = text.trim().strip_prefix("data: ").unwrap();
        let v: serde_json::Value = serde_json::from_str(payload).expect("json payload");
        assert_eq!(v["error"]["code"], "upstream_stream_timeout");
        assert_eq!(v["error"]["message"], "upstream stalled");
        assert_eq!(
            v["error"]["type"], "upstream_error",
            "clients switch on error.type"
        );
    }

    #[test]
    fn frame_is_detected_by_the_stream_scanner_path() {
        // verify_bench.py and other clients treat a frame carrying `error` as a
        // failure; make sure the payload we emit actually carries that key.
        let frame = sse_error_frame("upstream_stream_error", "boom");
        let text = std::str::from_utf8(&frame).unwrap();
        let payload = text.trim().strip_prefix("data: ").unwrap();
        assert!(serde_json::from_str::<serde_json::Value>(payload)
            .unwrap()
            .get("error")
            .is_some());
    }
}

#[cfg(test)]
mod session_and_prefix_consolidation_tests {
    use super::*;
    use common::EndpointKind;

    fn ready_ep(model: &str, replica_id: u32) -> EndpointInfo {
        EndpointInfo {
            model_uid: model.to_string(),
            replica_id,
            plan_version: 1,
            node_id: format!("n{replica_id}"),
            endpoint_kind: EndpointKind::NativeHttp,
            api_flavor: "openai".to_string(),
            status: EndpointStatus::Ready,
            last_heartbeat_ms: 0,
            status_detail: None,
            grpc_target: None,
            base_url: Some(format!("http://127.0.0.1:{}", 8000 + replica_id)),
            engine_type: Some("vllm".to_string()),
            role: ReplicaRole::Mixed,
        }
    }

    fn session_ctx(tenant: Option<&str>, session: &str) -> ExecutionContext {
        ExecutionContext {
            request_id: "req".into(),
            session_id: Some(session.to_string()),
            tenant_id: tenant.map(str::to_string),
            priority: None,
            deadline_ms: None,
            budget_tokens: None,
            pinned_replica_id: None,
            inference_hint: None,
            hint_trusted: false,
        }
    }

    #[test]
    fn session_affinity_escapes_kv_overload_and_queue_congestion() {
        let router = Router::new();
        router.upsert_endpoint(ready_ep("ds-v41", 0));
        router.upsert_endpoint(ready_ep("ds-v41", 1));

        // Anchor `sess-1` onto replica 0.
        router.insert_session_affinity_at(
            session_key(Some("tenant-a"), "sess-1"),
            "ds-v41".into(),
            0,
            now_ms(),
        );
        let now = now_ms();
        router.upsert_stats(EndpointStats {
            model_uid: "ds-v41".into(),
            replica_id: 0,
            last_updated_ms: now,
            pending_requests: 1,
            waiting_requests: Some(0),
            running_requests: Some(1),
            kv_cache_usage: Some(0.40),
            ..Default::default()
        });
        router.upsert_stats(EndpointStats {
            model_uid: "ds-v41".into(),
            replica_id: 1,
            last_updated_ms: now,
            pending_requests: 0,
            waiting_requests: Some(0),
            running_requests: Some(0),
            kv_cache_usage: Some(0.10),
            ..Default::default()
        });

        // Healthy sticky replica 0 is honored even when replica 1 has 0 pending.
        let ctx = session_ctx(Some("tenant-a"), "sess-1");
        let ep_sticky = router.route(&ctx, "ds-v41", None, false).unwrap();
        assert_eq!(ep_sticky.replica_id, 0);
        assert_eq!(router.session_affinity_hit_total(), 1);
        assert_eq!(router.session_affinity_spillover_total(), 0);

        // Peak-hour queue congestion on replica 0 (waiting = 10 >= DEFAULT_SESSION_MAX_WAITING = 8)
        // while replica 1 is idle -> soft-escapes to replica 1 and re-anchors the session.
        router.upsert_stats(EndpointStats {
            model_uid: "ds-v41".into(),
            replica_id: 0,
            last_updated_ms: now,
            pending_requests: 14,
            waiting_requests: Some(10),
            running_requests: Some(4),
            kv_cache_usage: Some(0.80),
            ..Default::default()
        });
        let ep_escaped = router.route(&ctx, "ds-v41", None, false).unwrap();
        assert_eq!(ep_escaped.replica_id, 1);
        assert_eq!(router.session_affinity_spillover_total(), 1);

        // Next turn is now anchored on replica 1; push replica 1 over KV 95% threshold ->
        // escapes back to uncongested replica 0 rather than bypassing overload admission.
        router.upsert_stats(EndpointStats {
            model_uid: "ds-v41".into(),
            replica_id: 0,
            last_updated_ms: now,
            pending_requests: 0,
            waiting_requests: Some(0),
            running_requests: Some(0),
            kv_cache_usage: Some(0.30),
            ..Default::default()
        });
        router.upsert_stats(EndpointStats {
            model_uid: "ds-v41".into(),
            replica_id: 1,
            last_updated_ms: now,
            pending_requests: 2,
            waiting_requests: Some(0),
            running_requests: Some(2),
            kv_cache_usage: Some(0.97),
            ..Default::default()
        });
        let ep_kv_escaped = router.route(&ctx, "ds-v41", None, false).unwrap();
        assert_eq!(ep_kv_escaped.replica_id, 0);
        assert_eq!(router.session_affinity_spillover_total(), 2);
    }

    #[test]
    fn session_affinity_evicts_oldest_accessed_and_stateless_routers_agree() {
        // 1. Oldest-accessed (approximate LRU) eviction.
        let router = Router::new();
        let t0 = 1_000_000u64;
        for i in 0..SESSION_AFFINITY_MAX_ENTRIES {
            router.insert_session_affinity_at(
                session_key(None, &format!("s-{i}")),
                "ds".into(),
                0,
                t0 + (i as u64) + 10,
            );
        }
        // Overwrite `s-42` as the oldest session (`t0`), then insert one new session ->
        // `s-42` must be evicted while hot `s-4095` remains intact.
        router.insert_session_affinity_at(session_key(None, "s-42"), "ds".into(), 0, t0);
        router.insert_session_affinity_at(session_key(None, "s-new"), "ds".into(), 0, t0 + 99_999);
        assert!(router
            .session_affinity
            .get(&session_key(None, "s-42"))
            .is_none());
        assert!(router
            .session_affinity
            .get(&session_key(None, "s-4095"))
            .is_some());

        // 2. Two independent stateless Router instances route the same `(tenant, session)`
        // to the exact same replica on cold start.
        let r_a = Router::new();
        let r_b = Router::new();
        for rid in 0..8 {
            r_a.upsert_endpoint(ready_ep("ds", rid));
            r_b.upsert_endpoint(ready_ep("ds", rid));
        }
        for s in 0..20 {
            let ctx = session_ctx(Some("tenant-x"), &format!("conv-{s}"));
            let a = r_a.route(&ctx, "ds", None, false).unwrap().replica_id;
            let b = r_b.route(&ctx, "ds", None, false).unwrap().replica_id;
            assert_eq!(a, b, "stateless routers disagreed on conv-{s}");
        }
    }

    #[test]
    fn sliding_window_preemption_penalty_recovers_after_window() {
        let router = Router::with_strategy(Box::new(strategy::PrefixAffinity));
        router.upsert_endpoint(ready_ep("ds", 0));
        router.upsert_endpoint(ready_ep("ds", 1));

        let h: [u8; 32] = [0xAB; 32];
        let chain = vec![h.to_vec(); 4];
        for rid in [0u32, 1u32] {
            router.prefix_index().apply(
                "ds",
                rid,
                &[kv_events::KvEvent::Stored {
                    block_hashes: chain.clone(),
                    medium: None,
                }],
                100,
            );
        }
        let hashes: Vec<[u8; 32]> = vec![h; 4];
        let ctx = ExecutionContext {
            request_id: "r".into(),
            ..Default::default()
        };

        let base_now = now_ms();
        for rid in [0u32, 1u32] {
            router.upsert_stats(EndpointStats {
                model_uid: "ds".into(),
                replica_id: rid,
                last_updated_ms: base_now,
                pending_requests: 0,
                kv_cache_usage: Some(0.20),
                num_preemptions_total: Some(0),
                ..Default::default()
            });
        }
        let primary = router
            .route(&ctx, "ds", Some(&hashes), false)
            .unwrap()
            .replica_id;
        let peer = 1 - primary;

        // 1. Fresh baseline observation with historical `num_preemptions_total = 15`
        // from yesterday must NOT permanently penalize `primary`.
        router.remove_stats("ds", primary);
        router.upsert_stats(EndpointStats {
            model_uid: "ds".into(),
            replica_id: primary,
            last_updated_ms: base_now,
            pending_requests: 0,
            kv_cache_usage: Some(0.20),
            num_preemptions_total: Some(15),
            ..Default::default()
        });
        assert_eq!(
            router
                .route(&ctx, "ds", Some(&hashes), false)
                .unwrap()
                .replica_id,
            primary,
            "historical lifetime preemptions on initial scrape must not penalize primary"
        );

        // 2. Active preemption increase (15 -> 17) within the 30s window penalizes `primary`
        // (-32 tokens > 12-token Rendezvous rank gap) and routes to `peer`.
        router.upsert_stats(EndpointStats {
            model_uid: "ds".into(),
            replica_id: primary,
            last_updated_ms: base_now,
            pending_requests: 0,
            kv_cache_usage: Some(0.20),
            num_preemptions_total: Some(17),
            ..Default::default()
        });
        assert_eq!(
            router
                .route(&ctx, "ds", Some(&hashes), false)
                .unwrap()
                .replica_id,
            peer,
            "active preemption delta must divert traffic to non-preempting peer"
        );

        // 3. Once the spike is older than `DEFAULT_PREEMPTION_WINDOW_MS` (30s) and the
        // counter stays flat at 17, the penalty lifts and traffic returns to `primary`.
        router.remove_stats("ds", primary);
        router.upsert_stats(EndpointStats {
            model_uid: "ds".into(),
            replica_id: primary,
            last_updated_ms: base_now.saturating_sub(40_000),
            pending_requests: 0,
            kv_cache_usage: Some(0.20),
            num_preemptions_total: Some(15),
            ..Default::default()
        });
        router.upsert_stats(EndpointStats {
            model_uid: "ds".into(),
            replica_id: primary,
            last_updated_ms: base_now.saturating_sub(35_000),
            pending_requests: 0,
            kv_cache_usage: Some(0.20),
            num_preemptions_total: Some(17),
            ..Default::default()
        });
        router.upsert_stats(EndpointStats {
            model_uid: "ds".into(),
            replica_id: primary,
            last_updated_ms: base_now,
            pending_requests: 0,
            kv_cache_usage: Some(0.20),
            num_preemptions_total: Some(17),
            ..Default::default()
        });
        assert_eq!(
            router
                .route(&ctx, "ds", Some(&hashes), false)
                .unwrap()
                .replica_id,
            primary,
            "preemption penalty must lift once sliding window expires with flat counter"
        );
    }

    #[test]
    fn prefer_prefix_key_hint_aggregates_onto_bounded_subset() {
        let router = Router::new();
        let now = now_ms();
        for rid in 0..8 {
            router.upsert_endpoint(ready_ep("ds", rid));
            router.upsert_stats(EndpointStats {
                model_uid: "ds".into(),
                replica_id: rid,
                last_updated_ms: now,
                pending_requests: 0,
                kv_cache_usage: Some(0.20),
                ..Default::default()
            });
        }
        let ctx = ExecutionContext {
            request_id: "r".into(),
            inference_hint: Some(InferenceHint {
                prefer_prefix_key: Some("shared-system-v2".into()),
                ..Default::default()
            }),
            hint_trusted: true,
            ..Default::default()
        };
        let first = router.route(&ctx, "ds", None, false).unwrap().replica_id;
        for _ in 0..10 {
            let next = router.route(&ctx, "ds", None, false).unwrap().replica_id;
            assert_eq!(next, first);
        }
        assert_eq!(router.prefix_hint_hit_total(), 11);
    }

    #[test]
    fn pd_split_min_cached_token_delta_gates_small_warm_hits() {
        let router = Router::new();
        router.set_pd_min_cached_token_delta(256);
        let h = [1u8; 32];
        assert!(!router.evaluate_pd_warm_threshold("m1", Some(h), 128));
        assert_eq!(router.pd_warm_gated_total(), 1);
        assert!(router.evaluate_pd_warm_threshold("m1", Some(h), 256));
        assert_eq!(router.pd_warm_gated_total(), 1);
    }

    #[test]
    fn pd_split_mixed_revisions_selects_complete_revision() {
        let router = Router::new();
        let mut p_v1 = ready_ep("m1", 0);
        p_v1.plan_version = 1;
        p_v1.role = ReplicaRole::Prefill;
        let mut d_v1 = ready_ep("m1", 1);
        d_v1.plan_version = 1;
        d_v1.role = ReplicaRole::Decode;
        // v2 only has Prefill Ready (Decode v2 not Ready yet)
        let mut p_v2 = ready_ep("m1", 2);
        p_v2.plan_version = 2;
        p_v2.role = ReplicaRole::Prefill;
        router.replace_all_endpoints(vec![p_v1, d_v1, p_v2]);

        let ctx = ExecutionContext::default();
        // Cold request should route to v1 Prefill (replica 0), never v2 Prefill (replica 2)
        let cold = router.route(&ctx, "m1", None, false).unwrap();
        assert_eq!(cold.plan_version, 1);
        assert_eq!(cold.role, ReplicaRole::Prefill);
        // Warm request should route to v1 Decode (replica 1)
        let warm = router.route(&ctx, "m1", None, true).unwrap();
        assert_eq!(warm.plan_version, 1);
        assert_eq!(warm.role, ReplicaRole::Decode);
    }

    #[test]
    fn pd_split_lockstep_revision_fails_closed_when_incomplete() {
        let router = Router::new();
        router.set_pd_lockstep_revision(true);
        let mut p_v2 = ready_ep("m1", 0);
        p_v2.plan_version = 2;
        p_v2.role = ReplicaRole::Prefill;
        router.replace_all_endpoints(vec![p_v2]);

        let ctx = ExecutionContext::default();
        assert!(matches!(
            router.route(&ctx, "m1", None, false),
            Err(RouteError::NoEndpoint)
        ));
        assert!(matches!(
            router.route(&ctx, "m1", None, true),
            Err(RouteError::NoEndpoint)
        ));
        assert_eq!(router.pd_lockstep_fail_closed_total(), 2);
    }

    #[test]
    fn model_pool_saturation_requires_all_fresh_ready_endpoints_saturated() {
        let router = Router::new();
        router.replace_all_endpoints(vec![ready_ep("m1", 0), ready_ep("m1", 1)]);
        let now = now_ms();
        router.upsert_stats(EndpointStats {
            model_uid: "m1".into(),
            replica_id: 0,
            last_updated_ms: now,
            pending_requests: 16,
            kv_cache_usage: Some(0.95),
            ..Default::default()
        });
        router.upsert_stats(EndpointStats {
            model_uid: "m1".into(),
            replica_id: 1,
            last_updated_ms: now,
            pending_requests: 2,
            kv_cache_usage: Some(0.40),
            ..Default::default()
        });
        // Replica 1 is still unsaturated
        assert!(!router.is_model_pool_saturated("m1", 10, 0.9));

        // Saturate replica 1 as well
        router.upsert_stats(EndpointStats {
            model_uid: "m1".into(),
            replica_id: 1,
            last_updated_ms: now,
            pending_requests: 10,
            kv_cache_usage: Some(0.50),
            ..Default::default()
        });
        assert!(router.is_model_pool_saturated("m1", 10, 0.9));
    }

    #[test]
    fn effective_block_size_auto_aligns_from_kv_events_and_respects_explicit_override() {
        let router = Router::new();
        assert_eq!(
            router.effective_block_size("deepseek-v41-coding"),
            kv_hash::DEFAULT_BLOCK_SIZE
        );

        router
            .prefix_index()
            .record_observed_block_size("deepseek-v41-coding", 128);
        assert_eq!(router.effective_block_size("deepseek-v41-coding"), 128);

        // Explicit model spec override takes precedence over observed KV events.
        router
            .prefix_hasher
            .set_model_block_size("deepseek-v41-coding", 64);
        assert_eq!(router.effective_block_size("deepseek-v41-coding"), 64);
    }

    #[test]
    fn body_cache_salt_extracts_non_empty_salt_and_isolates_hashes() {
        assert_eq!(
            Router::body_cache_salt(br#"{"prompt":"hi","cache_salt":"tenant-a"}"#).as_deref(),
            Some("tenant-a")
        );
        assert_eq!(
            Router::body_cache_salt(br#"{"prompt":"hi","cache_salt":""}"#),
            None
        );
        assert_eq!(Router::body_cache_salt(br#"{"prompt":"hi"}"#), None);

        let toks: Vec<u32> = (100..132).collect();
        let unsalted = kv_hash::compute_block_hashes_with_salt(&toks, 16, None);
        let salt_a = kv_hash::compute_block_hashes_with_salt(&toks, 16, Some("tenant-a"));
        let salt_b = kv_hash::compute_block_hashes_with_salt(&toks, 16, Some("tenant-b"));
        assert_ne!(unsalted[0], salt_a[0]);
        assert_ne!(salt_a[0], salt_b[0]);
        assert_ne!(salt_a[1], salt_b[1]);
    }

    #[test]
    fn cold_start_ramp_protects_newly_joined_replica_until_peers_busy() {
        let router = Router::with_strategy(Box::new(LeastPending));
        router.set_endpoint_warmup_ms(60_000);
        let now = now_ms();

        // Replica 0 is already established (backdate ready_since past warmup window).
        router.upsert_endpoint(ready_ep("m1", 0));
        router.endpoint_ready_since.insert(
            ("m1".to_string(), 0),
            std::time::Instant::now() - std::time::Duration::from_secs(120),
        );
        router.upsert_stats(EndpointStats {
            model_uid: "m1".into(),
            replica_id: 0,
            last_updated_ms: now,
            pending_requests: 1,
            ..Default::default()
        });

        // Replica 1 just joined with 0 pending.
        router.upsert_endpoint(ready_ep("m1", 1));
        router.upsert_stats(EndpointStats {
            model_uid: "m1".into(),
            replica_id: 1,
            last_updated_ms: now,
            pending_requests: 0,
            ..Default::default()
        });

        let ctx = ExecutionContext::default();
        // With warmup penalty (~4.0 > 1.0), established Replica 0 handles the request.
        let chosen = router.route(&ctx, "m1", None, false).unwrap();
        assert_eq!(chosen.replica_id, 0);
        assert_eq!(router.cold_start_ramp_applied_total(), 1);

        // Once Replica 0 gets busy (pending=6 > 0 + 4.0), traffic spills to Replica 1.
        router.upsert_stats(EndpointStats {
            model_uid: "m1".into(),
            replica_id: 0,
            last_updated_ms: now,
            pending_requests: 6,
            ..Default::default()
        });
        let spilled = router.route(&ctx, "m1", None, false).unwrap();
        assert_eq!(spilled.replica_id, 1);
    }

    #[test]
    fn select_late_decode_respects_dynamic_pd_drain_and_picks_lowest_load_decode() {
        let router = Router::new();
        let now = now_ms();
        for rid in 0..4 {
            router.upsert_endpoint(ready_ep("dsv41", rid));
        }

        // Initial dynamic role table: R0=P, R1=D, R2=D, R3=D.
        let mut init = std::collections::BTreeMap::new();
        init.insert(0, common::WorkerPdWeight::prefill_only());
        init.insert(1, common::WorkerPdWeight::decode_only());
        init.insert(2, common::WorkerPdWeight::decode_only());
        init.insert(3, common::WorkerPdWeight::decode_only());
        let mut tbl = common::PdRoleTable::new("dsv41", init, true, now);

        // Transition R1 from D -> P via CAS (R1 enters non-destructive draining_decode).
        let mut desired = tbl.worker_weights.clone();
        desired.insert(1, common::WorkerPdWeight::prefill_only());
        tbl.apply_cas(1, desired, now + 10).expect("cas ok");
        router.upsert_pd_roles("dsv41", tbl);

        // R1 has 0 load (but is draining D -> P so MUST be excluded);
        // R2 is busier (pending=5, kv=0.60); R3 is lightest (pending=1, kv=0.20).
        router.upsert_stats(EndpointStats {
            model_uid: "dsv41".into(),
            replica_id: 1,
            last_updated_ms: now,
            pending_requests: 0,
            kv_cache_usage: Some(0.05),
            ..Default::default()
        });
        router.upsert_stats(EndpointStats {
            model_uid: "dsv41".into(),
            replica_id: 2,
            last_updated_ms: now,
            pending_requests: 5,
            kv_cache_usage: Some(0.60),
            ..Default::default()
        });
        router.upsert_stats(EndpointStats {
            model_uid: "dsv41".into(),
            replica_id: 3,
            last_updated_ms: now,
            pending_requests: 1,
            kv_cache_usage: Some(0.20),
            ..Default::default()
        });

        let (ep, kv, pending) = router
            .select_late_decode("dsv41", 16_384, Some(0))
            .expect("decode replica selected");
        assert_eq!(ep.replica_id, 3);
        assert_eq!(pending, 1);
        assert_eq!(kv, Some(0.20));

        // Overload both eligible Decode replicas (R2, R3) -> must fail closed with Overloaded.
        for rid in [2, 3] {
            router.upsert_stats(EndpointStats {
                model_uid: "dsv41".into(),
                replica_id: rid,
                last_updated_ms: now,
                pending_requests: 1,
                kv_cache_usage: Some(0.98),
                ..Default::default()
            });
        }
        assert!(matches!(
            router.select_late_decode("dsv41", 16_384, Some(0)),
            Err(RouteError::Overloaded)
        ));
    }

    #[test]
    fn route_internal_projects_dynamic_pd_roles_and_excludes_draining_replica() {
        let router = Router::new();
        let now = now_ms();
        for rid in 0..3 {
            router.upsert_endpoint(ready_ep("dsv41", rid));
            router.upsert_stats(EndpointStats {
                model_uid: "dsv41".into(),
                replica_id: rid,
                last_updated_ms: now,
                pending_requests: 0,
                kv_cache_usage: Some(0.1),
                ..Default::default()
            });
        }

        // Dynamic PdRoleTable: R0=P, R1=D, R2=D; then CAS shift R1 from D -> P (draining).
        let mut init = std::collections::BTreeMap::new();
        init.insert(0, common::WorkerPdWeight::prefill_only());
        init.insert(1, common::WorkerPdWeight::decode_only());
        init.insert(2, common::WorkerPdWeight::decode_only());
        let mut tbl = common::PdRoleTable::new("dsv41", init, true, now);
        let mut desired = tbl.worker_weights.clone();
        desired.insert(1, common::WorkerPdWeight::prefill_only());
        tbl.apply_cas(1, desired, now + 10).expect("cas ok");
        router.upsert_pd_roles("dsv41", tbl.clone());

        assert!(router.model_has_role_pools("dsv41"));
        let ctx = ExecutionContext::default();
        // 24 blocks * 16 tokens = 384 tokens (> DEFAULT_PD_BYPASS_TOKENS=256) so cold
        // traffic enters the Prefill pool rather than short-prompt bypass.
        let long_hashes = vec![[1u8; 32]; 24];

        // Cold long request -> must route ONLY to active Prefill replica R0 (R1 is draining_decode).
        let cold = router
            .route(&ctx, "dsv41", Some(&long_hashes), false)
            .expect("cold route");
        assert_eq!(cold.replica_id, 0);

        // Warm request -> must route ONLY to active Decode replica R2 (R1 is draining_decode).
        let warm = router
            .route(&ctx, "dsv41", Some(&long_hashes), true)
            .expect("warm route");
        assert_eq!(warm.replica_id, 2);

        // Finish drain on R1 -> R1 becomes active Prefill; saturating R0 spills cold traffic to R1.
        tbl.finish_drain(1, now + 20);
        router.upsert_pd_roles("dsv41", tbl);
        router.upsert_stats(EndpointStats {
            model_uid: "dsv41".into(),
            replica_id: 0,
            last_updated_ms: now,
            pending_requests: 5,
            kv_cache_usage: Some(0.2),
            ..Default::default()
        });
        let cold_after = router
            .route(&ctx, "dsv41", Some(&long_hashes), false)
            .expect("cold route after drain");
        assert_eq!(cold_after.replica_id, 1);
    }

    #[test]
    fn dynamic_pd_roles_preserves_prefill_local_kv_when_no_shared_kv_fabric() {
        let router = Router::with_strategy(Box::new(strategy::PredictedTtft));
        for rid in 0..3u32 {
            router.upsert_endpoint(ready_ep("m1", rid));
        }
        let mut weights = std::collections::BTreeMap::new();
        weights.insert(0, common::WorkerPdWeight::prefill_only());
        weights.insert(1, common::WorkerPdWeight::decode_only());
        weights.insert(2, common::WorkerPdWeight::decode_only());
        let tbl = common::PdRoleTable::new("m1", weights, true, 1_000);
        router.upsert_pd_roles("m1", tbl);

        let h: [u8; 32] = [0xAB; 32];
        // Prefix stored ONLY in Prefill replica 0's local HBM (no shared KV fabric -> pd_warm=false).
        router.prefix_index().apply(
            "m1",
            0,
            &[kv_events::KvEvent::Stored {
                block_hashes: vec![h.to_vec()],
                medium: None,
            }],
            100,
        );
        let ep = router
            .route(
                &ExecutionContext::default(),
                "m1",
                Some(std::slice::from_ref(&h)),
                false,
            )
            .unwrap();
        assert_eq!(
            ep.replica_id, 0,
            "without shared KV fabric, repeated prefix owned only by Prefill r0 must hit r0 instead of missing on Decode"
        );

        // With shared KV fabric confirming `pd_warm=true`, Decode pool is selected.
        let ep_shared = router
            .route(
                &ExecutionContext::default(),
                "m1",
                Some(std::slice::from_ref(&h)),
                true,
            )
            .unwrap();
        assert!(matches!(ep_shared.replica_id, 1 | 2));

        // Once Decode replica 2 also caches the prefix locally, Decode r2 is selected even with pd_warm=false.
        router.prefix_index().apply(
            "m1",
            2,
            &[kv_events::KvEvent::Stored {
                block_hashes: vec![h.to_vec()],
                medium: None,
            }],
            200,
        );
        let ep_dec = router
            .route(
                &ExecutionContext::default(),
                "m1",
                Some(std::slice::from_ref(&h)),
                false,
            )
            .unwrap();
        assert_eq!(ep_dec.replica_id, 2);
    }

    #[test]
    fn shared_l2_pull_hint_exposes_peer_l2_blocks_to_target_replica() {
        let router = Router::with_strategy(Box::new(strategy::PredictedTtft));
        router.prefix_hasher.set_model_block_size("dsv41", 128);
        let hashes: Vec<[u8; 32]> = (0..32u8).map(|i| [i.wrapping_add(1); 32]).collect();
        let raw_hashes: Vec<Vec<u8>> = hashes.iter().map(|h| h.to_vec()).collect();
        router.prefix_index().apply(
            "dsv41",
            0,
            &[kv_events::KvEvent::Stored {
                block_hashes: raw_hashes,
                medium: Some("L2".to_string()),
            }],
            100,
        );

        // Local-L2 mode: replica 1 has no local L2 blocks -> None.
        assert_eq!(router.l2_pull_hint_header("dsv41", 1, &hashes), None);
        assert_eq!(
            router.l2_pull_hint_header("dsv41", 0, &hashes).as_deref(),
            Some("4096")
        );

        // Shared-L2 mode: replica 1 sees cluster-wide L2 blocks published by replica 0.
        router.set_model_shared_l2("dsv41", true);
        assert_eq!(
            router.l2_pull_hint_header("dsv41", 1, &hashes).as_deref(),
            Some("tokens=4096;source=shared_l2")
        );

        // Even when replica 0 is excluded (e.g. retry or circuit-open), route_excluding
        // must still see replica 0's cluster-wide Shared L2 blocks instead of falling back
        // to `no_signal`.
        router.upsert_endpoint(ready_ep("dsv41", 0));
        router.upsert_endpoint(ready_ep("dsv41", 1));
        router.upsert_endpoint(ready_ep("dsv41", 2));
        let ep = router
            .route_excluding(
                &ExecutionContext::default(),
                "dsv41",
                ("dsv41", 0),
                Some(&hashes),
                false,
            )
            .expect("route excluding r0");
        assert!(matches!(ep.replica_id, 1 | 2));
        assert_eq!(
            router.strategy_fallback_total("predicted_ttft", "no_signal"),
            0,
            "shared_l2_enabled must preserve cluster-wide L2 signal when publisher r0 is excluded"
        );
    }

    #[test]
    fn late_decode_target_header_picks_freshest_decode_when_late_decode_enabled() {
        let router = Router::new();
        let now = now_ms();
        for rid in 0..3u32 {
            let mut ep = ready_ep("dsv41", rid);
            ep.base_url = Some(format!("http://127.0.0.1:{}", 8000 + rid));
            router.upsert_endpoint(ep);
        }
        let mut weights = std::collections::BTreeMap::new();
        weights.insert(0, common::WorkerPdWeight::prefill_only());
        weights.insert(1, common::WorkerPdWeight::decode_only());
        weights.insert(2, common::WorkerPdWeight::decode_only());
        let tbl = common::PdRoleTable::new("dsv41", weights, true, now);
        router.upsert_pd_roles("dsv41", tbl);

        router.upsert_stats(EndpointStats {
            model_uid: "dsv41".into(),
            replica_id: 1,
            last_updated_ms: now,
            pending_requests: 6,
            kv_cache_usage: Some(0.7),
            ..Default::default()
        });
        router.upsert_stats(EndpointStats {
            model_uid: "dsv41".into(),
            replica_id: 2,
            last_updated_ms: now,
            pending_requests: 0,
            kv_cache_usage: Some(0.1),
            ..Default::default()
        });

        let hdr = router
            .late_decode_target_header("dsv41", 8192, 0)
            .expect("late decode header");
        assert_eq!(hdr, "replica_id=2;url=http://127.0.0.1:8002");

        // replace_all_pd_roles retains updated tables and removes dropped models cleanly.
        router.replace_all_pd_roles(Vec::new());
        assert!(router.pd_roles_for("dsv41").is_none());
    }

    #[test]
    fn replica_inflight_guard_overlays_pending_and_waiting_immediately() {
        let router =
            Router::with_strategy(crate::strategy::parse_strategy("predicted_ttft").unwrap());
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        router.upsert_stats(EndpointStats {
            model_uid: "dsv41".into(),
            replica_id: 0,
            last_updated_ms: now,
            pending_requests: 1,
            waiting_requests: Some(0),
            running_requests: Some(1),
            ..Default::default()
        });

        let g1 = router.acquire_replica_inflight("dsv41", 0);
        let g2 = router.acquire_replica_inflight("dsv41", 0);
        let g3 = router.acquire_replica_inflight("dsv41", 0);
        let eff = router
            .get_effective_stats("dsv41", 0)
            .expect("effective stats");
        assert_eq!(eff.pending_requests, 3);
        assert_eq!(eff.waiting_requests, Some(2));
        assert_eq!(eff.running_requests, Some(1));

        drop(g1);
        drop(g2);
        drop(g3);
        assert_eq!(router.replica_inflight_count("dsv41", 0), 0);
        let eff_after = router.get_effective_stats("dsv41", 0).expect("after drop");
        assert_eq!(eff_after.pending_requests, 1);
        assert_eq!(eff_after.waiting_requests, Some(0));
    }
}
