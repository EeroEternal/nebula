//! Phase 3 closed-loop dynamic Prefill/Decode rebalancer for `nebula-scheduler`.
//!
//! Runs exclusively on the elected scheduler leader (`LeaderGate`):
//! 1. Completes active non-destructive `D -> P` drains when inflight decode legs hit 0
//!    (or `drain_timeout_secs` elapses), committing `/pd_roles/{model_uid}` via CAS and
//!    notifying the replica via `POST /admin/pd-role` (`finish_drain: true`).
//! 2. Scrapes `GET /admin/step-stats` from Ready `xengine` replicas to build Roofline
//!    `PdThroughputSlice` windows.
//! 3. Evaluates `OnlinePdPlanner` ($\bar{g} > z \cdot \sigma_g / \sqrt{m}$ + cooldown),
//!    commits CAS role switches to `/pd_roles/{model_uid}`, and dispatches
//!    `POST /admin/pd-role` to switched replicas with zero process restarts.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use common::{
    pd_roles_meta_key, EndpointInfo, EndpointStats, EndpointStatus, PdRoleTable, WorkerPdWeight,
};
use meta::{LeaderGate, MetaStore, MetaStoreHandle};
use serde::Deserialize;
use tracing::{info, warn};

use crate::metrics::SharedMetrics;
use crate::online_pd_planner::{OnlinePdPlanner, OnlinePdPlannerConfig, PdThroughputSlice};

const DEFAULT_FALLBACK_PREFILL_CAP_TOK_S: f64 = 12_000.0;
const DEFAULT_FALLBACK_DECODE_CAP_TOK_S: f64 = 400.0;

#[derive(Debug, Clone)]
pub struct PdRebalanceLoopConfig {
    pub enabled: bool,
    pub tick_interval: Duration,
    pub planner: OnlinePdPlannerConfig,
    pub api_key: Option<String>,
}

impl PdRebalanceLoopConfig {
    pub fn from_env() -> Self {
        let enabled = std::env::var("NEBULA_PD_AUTO_REBALANCE")
            .map(|v| {
                matches!(
                    v.trim().to_ascii_lowercase().as_str(),
                    "1" | "true" | "yes" | "on"
                )
            })
            .unwrap_or(false);
        let tick_secs = std::env::var("NEBULA_PD_PLANNER_TICK_SECS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(10)
            .max(1);
        let mut planner = OnlinePdPlannerConfig::default();
        if let Some(w) = std::env::var("NEBULA_PD_PLANNER_WINDOW_SLICES")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .filter(|&w| w >= 2)
        {
            planner.window_slices = w;
        }
        if let Some(z) = std::env::var("NEBULA_PD_PLANNER_Z_THRESHOLD")
            .ok()
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|z| z.is_finite() && *z > 0.0)
        {
            planner.z_threshold = z;
        }
        if let Some(cd) = std::env::var("NEBULA_PD_PLANNER_COOLDOWN_MS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
        {
            planner.cooldown_ms = cd;
        }
        if let Some(mg) = std::env::var("NEBULA_PD_PLANNER_MIN_GAIN")
            .ok()
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|g| g.is_finite() && *g >= 0.0)
        {
            planner.min_mean_gain = mg;
        }
        let api_key = std::env::var("NEBULA_AGENT_RETENTION_API_KEY")
            .or_else(|_| std::env::var("NEBULA_XENGINE_API_KEY"))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        Self {
            enabled,
            tick_interval: Duration::from_secs(tick_secs),
            planner,
            api_key,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
struct XEngineStepStatsPayload {
    #[serde(default)]
    prefill_uncached_tokens_total: u64,
    #[serde(default)]
    decode_tokens_total: u64,
    #[serde(default)]
    samples: Vec<XEngineStepSamplePayload>,
}

#[derive(Debug, Default, Deserialize)]
struct XEngineStepSamplePayload {
    #[serde(default)]
    is_decode: bool,
    #[serde(default)]
    uncached_tokens: u64,
    #[serde(default)]
    batch_size: u64,
    #[serde(default)]
    step_ms: f64,
}

#[derive(Debug, Clone, Copy)]
struct PrevCounters {
    prefill_uncached_total: u64,
    decode_total: u64,
    ts_ms: u64,
}

struct ModelPlannerState {
    planner: OnlinePdPlanner,
    slices: VecDeque<PdThroughputSlice>,
    prev_counters: HashMap<u32, PrevCounters>,
}

pub struct PdAutoRebalancer {
    config: PdRebalanceLoopConfig,
    http: reqwest::Client,
    models: HashMap<String, ModelPlannerState>,
}

struct ModelReconcileCtx<'a> {
    model_uid: &'a str,
    meta_rev: u64,
    endpoints: &'a BTreeMap<u32, EndpointInfo>,
    stats_by_key: &'a HashMap<(String, u32), EndpointStats>,
    now_ms: u64,
}

impl PdAutoRebalancer {
    pub fn new(config: PdRebalanceLoopConfig) -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(3))
            .build()
            .unwrap_or_default();
        Self {
            config,
            http,
            models: HashMap::new(),
        }
    }

    /// Execute one leader-fenced tick across all models with active `/pd_roles/{model_uid}`.
    pub async fn tick_once(
        &mut self,
        store: &MetaStoreHandle,
        metrics: &SharedMetrics,
        leader: &LeaderGate,
        now_ms: u64,
    ) {
        if !leader.is_leader() {
            return;
        }
        let pd_entries = match store.list_prefix("/pd_roles/").await {
            Ok(v) => v,
            Err(e) => {
                warn!(error=%e, "pd_rebalance: failed to list /pd_roles/");
                return;
            }
        };
        if pd_entries.is_empty() {
            return;
        }

        let endpoints_raw = store.list_prefix("/endpoints/").await.unwrap_or_default();
        let mut endpoints_by_model: HashMap<String, BTreeMap<u32, EndpointInfo>> = HashMap::new();
        for (_, val, _) in endpoints_raw {
            if let Ok(ep) = serde_json::from_slice::<EndpointInfo>(&val) {
                if ep.status == EndpointStatus::Ready {
                    endpoints_by_model
                        .entry(ep.model_uid.clone())
                        .or_default()
                        .insert(ep.replica_id, ep);
                }
            }
        }

        let stats_raw = store.list_prefix("/stats/").await.unwrap_or_default();
        let mut stats_by_key: HashMap<(String, u32), EndpointStats> = HashMap::new();
        for (_, val, _) in stats_raw {
            if let Ok(st) = serde_json::from_slice::<EndpointStats>(&val) {
                stats_by_key.insert((st.model_uid.clone(), st.replica_id), st);
            }
        }

        for (key, val, meta_rev) in pd_entries {
            let Ok(mut table) = serde_json::from_slice::<PdRoleTable>(&val) else {
                continue;
            };
            let model_uid = key
                .strip_prefix("/pd_roles/")
                .filter(|s| !s.is_empty())
                .unwrap_or(&table.deployment_id)
                .to_string();
            let Some(model_eps) = endpoints_by_model.get(&model_uid) else {
                continue;
            };
            if model_eps.len() < 2 {
                continue;
            }

            let ctx = ModelReconcileCtx {
                model_uid: &model_uid,
                meta_rev,
                endpoints: model_eps,
                stats_by_key: &stats_by_key,
                now_ms,
            };
            self.reconcile_model(store, metrics, &mut table, &ctx).await;
        }
    }

    async fn reconcile_model(
        &mut self,
        store: &MetaStoreHandle,
        metrics: &SharedMetrics,
        table: &mut PdRoleTable,
        ctx: &ModelReconcileCtx<'_>,
    ) {
        let model_uid = ctx.model_uid;
        let meta_rev = ctx.meta_rev;
        let endpoints = ctx.endpoints;
        let stats_by_key = ctx.stats_by_key;
        let now_ms = ctx.now_ms;
        // Phase A: finalize any draining D -> P replicas before considering new switches.
        let draining_ids: Vec<u32> = table
            .worker_weights
            .iter()
            .filter(|(_, w)| w.draining_decode)
            .map(|(rid, _)| *rid)
            .collect();
        if !draining_ids.is_empty() {
            let mut finished_ids = Vec::new();
            for rid in &draining_ids {
                // Conservative when `/stats/` has not reported yet: treat missing stats as
                // 1 in-flight decode so drain waits for either an explicit 0-inflight report
                // or `drain_timeout_secs` instead of completing prematurely.
                let inflight = stats_by_key
                    .get(&(model_uid.to_string(), *rid))
                    .map(|s| s.running_requests.unwrap_or(s.pending_requests))
                    .unwrap_or(1);
                if table.is_drain_complete(*rid, inflight, now_ms)
                    && table.finish_drain(*rid, now_ms)
                {
                    finished_ids.push(*rid);
                }
            }
            if !finished_ids.is_empty() {
                let meta_key = pd_roles_meta_key(model_uid);
                let Ok(bytes) = serde_json::to_vec(table) else {
                    return;
                };
                match store.compare_and_swap(&meta_key, meta_rev, bytes).await {
                    Ok((true, _)) => {
                        for rid in finished_ids {
                            metrics
                                .pd_drain_completed_total
                                .fetch_add(1, Ordering::Relaxed);
                            if let Some(ep) = endpoints.get(&rid) {
                                self.push_xengine_pd_role(
                                    ep,
                                    "prefill",
                                    table.epoch,
                                    table.drain_timeout_secs,
                                    true,
                                    metrics,
                                )
                                .await;
                            }
                            info!(
                                model_uid,
                                replica_id = rid,
                                epoch = table.epoch,
                                "pd_rebalance: completed non-destructive D->P drain"
                            );
                        }
                    }
                    Ok((false, cur_rev)) => {
                        metrics
                            .placement_cas_conflict_total
                            .fetch_add(1, Ordering::Relaxed);
                        warn!(
                            model_uid,
                            expected = meta_rev,
                            actual = cur_rev,
                            "pd_rebalance: CAS conflict finishing drain"
                        );
                    }
                    Err(e) => {
                        warn!(model_uid, error=%e, "pd_rebalance: MetaStore error finishing drain");
                    }
                }
            }
            return;
        }

        // Phase B: scrape Roofline step-stats from Ready replicas and build PdThroughputSlice.
        let mut delta_prefill_tok: f64 = 0.0;
        let mut delta_decode_tok: f64 = 0.0;
        let mut sample_prefill_tok: f64 = 0.0;
        let mut sample_prefill_s: f64 = 0.0;
        let mut sample_decode_tok: f64 = 0.0;
        let mut sample_decode_s: f64 = 0.0;
        let mut elapsed_s_acc: f64 = 0.0;
        let mut elapsed_count: usize = 0;

        let mut scraped: Vec<(u32, XEngineStepStatsPayload)> = Vec::new();
        for (rid, ep) in endpoints {
            if let Some(payload) = self.fetch_xengine_step_stats(ep).await {
                scraped.push((*rid, payload));
            }
        }

        let state = self
            .models
            .entry(model_uid.to_string())
            .or_insert_with(|| ModelPlannerState {
                planner: OnlinePdPlanner::new(self.config.planner),
                slices: VecDeque::with_capacity(self.config.planner.window_slices + 1),
                prev_counters: HashMap::new(),
            });

        for (rid, payload) in scraped {
            if let Some(prev) = state.prev_counters.get(&rid).copied() {
                let dt_ms = now_ms.saturating_sub(prev.ts_ms);
                if dt_ms > 0 {
                    let dp = payload
                        .prefill_uncached_tokens_total
                        .saturating_sub(prev.prefill_uncached_total);
                    let dd = payload
                        .decode_tokens_total
                        .saturating_sub(prev.decode_total);
                    delta_prefill_tok += dp as f64;
                    delta_decode_tok += dd as f64;
                    elapsed_s_acc += dt_ms as f64 / 1000.0;
                    elapsed_count += 1;
                }
            }
            state.prev_counters.insert(
                rid,
                PrevCounters {
                    prefill_uncached_total: payload.prefill_uncached_tokens_total,
                    decode_total: payload.decode_tokens_total,
                    ts_ms: now_ms,
                },
            );
            for s in &payload.samples {
                if s.step_ms <= 0.0 || !s.step_ms.is_finite() {
                    continue;
                }
                if s.is_decode {
                    sample_decode_tok += s.batch_size.max(1) as f64;
                    sample_decode_s += s.step_ms / 1000.0;
                } else if s.uncached_tokens > 0 {
                    sample_prefill_tok += s.uncached_tokens as f64;
                    sample_prefill_s += s.step_ms / 1000.0;
                }
            }
        }

        if elapsed_count == 0 || (delta_prefill_tok <= 0.0 && delta_decode_tok <= 0.0) {
            return;
        }
        let avg_elapsed_s = (elapsed_s_acc / elapsed_count as f64).max(0.1);
        let prefill_cap_tok_s = if sample_prefill_s > 1e-4 && sample_prefill_tok > 0.0 {
            (sample_prefill_tok / sample_prefill_s).clamp(500.0, 500_000.0)
        } else {
            DEFAULT_FALLBACK_PREFILL_CAP_TOK_S
        };
        let decode_cap_tok_s = if sample_decode_s > 1e-4 && sample_decode_tok > 0.0 {
            (sample_decode_tok / sample_decode_s).clamp(10.0, 50_000.0)
        } else {
            DEFAULT_FALLBACK_DECODE_CAP_TOK_S
        };
        let slice = PdThroughputSlice {
            prefill_cap_tok_s,
            decode_cap_tok_s,
            prefill_demand_tok_s: (delta_prefill_tok / avg_elapsed_s).max(1.0),
            decode_demand_tok_s: (delta_decode_tok / avg_elapsed_s).max(1.0),
        };
        if state.slices.len() >= self.config.planner.window_slices {
            state.slices.pop_front();
        }
        state.slices.push_back(slice);

        // Phase C: evaluate OnlinePdPlanner when window is full.
        let active_p_ids: Vec<u32> = table
            .worker_weights
            .iter()
            .filter(|(rid, w)| endpoints.contains_key(rid) && w.p_weight > 0 && w.d_weight == 0)
            .map(|(rid, _)| *rid)
            .collect();
        let active_d_ids: Vec<u32> = table
            .worker_weights
            .iter()
            .filter(|(rid, w)| endpoints.contains_key(rid) && w.d_weight > 0 && w.p_weight == 0)
            .map(|(rid, _)| *rid)
            .collect();
        let total_workers = active_p_ids.len() + active_d_ids.len();
        if total_workers < 2 || active_p_ids.is_empty() || active_d_ids.is_empty() {
            return;
        }
        let slice_vec: Vec<PdThroughputSlice> = state.slices.iter().copied().collect();
        let Some(decision) =
            state
                .planner
                .evaluate(total_workers, active_p_ids.len(), &slice_vec, now_ms)
        else {
            return;
        };

        let mut desired = table.worker_weights.clone();
        let mut flipped: Vec<(u32, &'static str)> = Vec::new();
        if decision.to_prefill > decision.from_prefill {
            let need = decision.to_prefill - decision.from_prefill;
            let mut sorted_d = active_d_ids;
            sorted_d.sort_by_key(|rid| {
                let pend = stats_by_key
                    .get(&(model_uid.to_string(), *rid))
                    .map(|s| s.pending_requests)
                    .unwrap_or(0);
                (pend, *rid)
            });
            for rid in sorted_d.into_iter().take(need) {
                desired.insert(rid, WorkerPdWeight::prefill_only());
                flipped.push((rid, "prefill"));
            }
        } else if decision.to_decode > decision.from_decode {
            let need = decision.to_decode - decision.from_decode;
            let mut sorted_p = active_p_ids;
            sorted_p.sort_by_key(|rid| {
                let pend = stats_by_key
                    .get(&(model_uid.to_string(), *rid))
                    .map(|s| s.pending_requests)
                    .unwrap_or(0);
                (pend, *rid)
            });
            for rid in sorted_p.into_iter().take(need) {
                desired.insert(rid, WorkerPdWeight::decode_only());
                flipped.push((rid, "decode"));
            }
        }
        if flipped.is_empty() {
            return;
        }

        let expected_tbl_rev = table.revision;
        let Ok(transition) = table.apply_cas(expected_tbl_rev, desired, now_ms) else {
            return;
        };
        let meta_key = pd_roles_meta_key(model_uid);
        let Ok(bytes) = serde_json::to_vec(table) else {
            return;
        };
        match store.compare_and_swap(&meta_key, meta_rev, bytes).await {
            Ok((true, _)) => {
                if let Some(st) = self.models.get_mut(model_uid) {
                    st.planner.record_switch(now_ms);
                    st.slices.clear();
                }
                metrics
                    .pd_role_switches_total
                    .fetch_add(1, Ordering::Relaxed);
                info!(
                    model_uid,
                    from_p = decision.from_prefill,
                    from_d = decision.from_decode,
                    to_p = decision.to_prefill,
                    to_d = decision.to_decode,
                    mean_gain = decision.mean_relative_gain,
                    z_score = decision.z_score,
                    epoch = transition.new_epoch,
                    "pd_rebalance: committed dynamic P/D role switch via CAS"
                );
                for (rid, role_str) in flipped {
                    if let Some(ep) = endpoints.get(&rid) {
                        self.push_xengine_pd_role(
                            ep,
                            role_str,
                            transition.new_epoch,
                            table.drain_timeout_secs,
                            false,
                            metrics,
                        )
                        .await;
                    }
                }
            }
            Ok((false, cur_rev)) => {
                metrics
                    .placement_cas_conflict_total
                    .fetch_add(1, Ordering::Relaxed);
                warn!(
                    model_uid,
                    expected = meta_rev,
                    actual = cur_rev,
                    "pd_rebalance: CAS conflict committing role switch"
                );
            }
            Err(e) => {
                warn!(model_uid, error=%e, "pd_rebalance: MetaStore error committing role switch");
            }
        }
    }

    async fn fetch_xengine_step_stats(&self, ep: &EndpointInfo) -> Option<XEngineStepStatsPayload> {
        let base = ep.base_url.as_deref()?.trim_end_matches('/');
        let url = format!("{base}/admin/step-stats");
        let mut req = self.http.get(&url);
        if let Some(ref key) = self.config.api_key {
            req = req.header("authorization", format!("Bearer {key}"));
        }
        let resp = req.send().await.ok()?;
        if !resp.status().is_success() {
            return None;
        }
        resp.json::<XEngineStepStatsPayload>().await.ok()
    }

    async fn push_xengine_pd_role(
        &self,
        ep: &EndpointInfo,
        role: &str,
        epoch: u64,
        drain_timeout_secs: u64,
        finish_drain: bool,
        metrics: &SharedMetrics,
    ) {
        let Some(base) = ep.base_url.as_deref() else {
            return;
        };
        let url = format!("{}/admin/pd-role", base.trim_end_matches('/'));
        let payload = serde_json::json!({
            "role": role,
            "epoch": epoch,
            "drain_timeout_secs": drain_timeout_secs,
            "finish_drain": finish_drain,
        });
        let mut req = self.http.post(&url).json(&payload);
        if let Some(ref key) = self.config.api_key {
            req = req.header("authorization", format!("Bearer {key}"));
        }
        match req.send().await {
            Ok(resp) if resp.status().is_success() => {}
            Ok(resp) => {
                metrics
                    .pd_role_sync_errors_total
                    .fetch_add(1, Ordering::Relaxed);
                warn!(
                    replica_id = ep.replica_id,
                    url = %url,
                    status = %resp.status(),
                    epoch,
                    role,
                    "pd_rebalance: xengine /admin/pd-role returned non-2xx"
                );
            }
            Err(err) => {
                metrics
                    .pd_role_sync_errors_total
                    .fetch_add(1, Ordering::Relaxed);
                warn!(
                    replica_id = ep.replica_id,
                    url = %url,
                    error = %err,
                    epoch,
                    role,
                    "pd_rebalance: failed to dispatch xengine /admin/pd-role"
                );
            }
        }
    }
}

/// Long-running background loop spawned by `nebula-scheduler` when `NEBULA_PD_AUTO_REBALANCE=1`.
pub async fn pd_rebalance_loop(
    store: MetaStoreHandle,
    metrics: Arc<SharedMetrics>,
    leader: LeaderGate,
) {
    let config = PdRebalanceLoopConfig::from_env();
    if !config.enabled {
        info!("pd_rebalance_loop disabled (set NEBULA_PD_AUTO_REBALANCE=1 to enable)");
        return;
    }
    let tick_interval = config.tick_interval;
    info!(
        tick_secs = tick_interval.as_secs(),
        window_slices = config.planner.window_slices,
        z_threshold = config.planner.z_threshold,
        cooldown_ms = config.planner.cooldown_ms,
        "starting Phase 3 closed-loop dynamic P/D rebalancer"
    );
    let mut rebalancer = PdAutoRebalancer::new(config);
    loop {
        tokio::time::sleep(tick_interval).await;
        rebalancer
            .tick_once(&store, &metrics, &leader, crate::util::now_ms())
            .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::State;
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use common::EndpointKind;
    use std::sync::Mutex;

    #[derive(Default)]
    struct MockXEngineState {
        prefill_total: u64,
        decode_total: u64,
        pd_role_calls: Vec<serde_json::Value>,
    }

    #[tokio::test]
    async fn closed_loop_rebalancer_switches_d_to_p_notifies_xengine_and_finishes_drain() {
        let mock = Arc::new(Mutex::new(MockXEngineState::default()));
        let app = Router::new()
            .route(
                "/admin/step-stats",
                get(|State(st): State<Arc<Mutex<MockXEngineState>>>| async move {
                    let g = st.lock().unwrap();
                    Json(serde_json::json!({
                        "prefill_uncached_tokens_total": g.prefill_total,
                        "decode_tokens_total": g.decode_total,
                        "samples": [
                            {"is_decode": false, "uncached_tokens": 1000, "batch_size": 1, "step_ms": 100.0},
                            {"is_decode": true, "uncached_tokens": 0, "batch_size": 10, "step_ms": 20.0}
                        ]
                    }))
                }),
            )
            .route(
                "/admin/pd-role",
                post(
                    |State(st): State<Arc<Mutex<MockXEngineState>>>,
                     Json(body): Json<serde_json::Value>| async move {
                        st.lock().unwrap().pd_role_calls.push(body);
                        Json(serde_json::json!({"ok": true}))
                    },
                ),
            )
            .with_state(Arc::clone(&mock));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let store = MetaStoreHandle::in_memory();
        let leader = LeaderGate::new();
        leader.force_leader(1);
        let metrics = SharedMetrics::default();

        let model = "dsv41";
        let mut init_weights = BTreeMap::new();
        for rid in 0..3u32 {
            let ep = EndpointInfo {
                model_uid: model.to_string(),
                replica_id: rid,
                plan_version: 0,
                node_id: format!("node-{rid}"),
                endpoint_kind: EndpointKind::NativeHttp,
                api_flavor: "openai".to_string(),
                status: EndpointStatus::Ready,
                last_heartbeat_ms: 1_000,
                status_detail: None,
                grpc_target: None,
                base_url: Some(format!("http://{addr}")),
                engine_type: Some("xengine".to_string()),
                role: common::ReplicaRole::Mixed,
            };
            store
                .put(
                    &format!("/endpoints/{model}/{rid}"),
                    serde_json::to_vec(&ep).unwrap(),
                    None,
                )
                .await
                .unwrap();
            let w = if rid == 0 {
                WorkerPdWeight::prefill_only()
            } else {
                WorkerPdWeight::decode_only()
            };
            init_weights.insert(rid, w);
        }
        let tbl = PdRoleTable::new(model, init_weights, true, 1_000);
        store
            .put(
                &pd_roles_meta_key(model),
                serde_json::to_vec(&tbl).unwrap(),
                None,
            )
            .await
            .unwrap();

        let cfg = PdRebalanceLoopConfig {
            enabled: true,
            tick_interval: Duration::from_secs(1),
            planner: OnlinePdPlannerConfig {
                window_slices: 3,
                z_threshold: 1.5,
                cooldown_ms: 60_000,
                min_prefill: 1,
                min_decode: 1,
                min_mean_gain: 0.05,
            },
            api_key: None,
        };
        let mut rebalancer = PdAutoRebalancer::new(cfg);

        // Prime baseline counters at t=10_000, then drive 3 slices of heavy prefill demand
        // (prefill bottleneck under P=1, D=2 -> should switch to P=2, D=1).
        rebalancer
            .tick_once(&store, &metrics, &leader, 10_000)
            .await;
        for step in 1..=3u64 {
            {
                let mut g = mock.lock().unwrap();
                g.prefill_total += 25_000 + step * 500;
                g.decode_total += 80;
            }
            rebalancer
                .tick_once(&store, &metrics, &leader, 10_000 + step * 1_000)
                .await;
        }

        assert_eq!(metrics.pd_role_switches_total.load(Ordering::Relaxed), 1);
        let (raw, _) = store.get(&pd_roles_meta_key(model)).await.unwrap().unwrap();
        let after_switch: PdRoleTable = serde_json::from_slice(&raw).unwrap();
        assert_eq!(after_switch.epoch, 2);
        assert!(after_switch.worker_weights[&1].draining_decode);

        // Missing stats for R1 must keep R1 draining conservatively (until timeout or explicit 0-inflight).
        rebalancer
            .tick_once(&store, &metrics, &leader, 14_000)
            .await;
        assert_eq!(metrics.pd_drain_completed_total.load(Ordering::Relaxed), 0);

        // Once R1 reports 0 inflight decode in `/stats/`, drain completes & notifies xengine.
        let zero_stat = EndpointStats {
            model_uid: model.to_string(),
            replica_id: 1,
            last_updated_ms: 14_500,
            pending_requests: 0,
            running_requests: Some(0),
            ..Default::default()
        };
        store
            .put(
                &format!("/stats/{model}/1"),
                serde_json::to_vec(&zero_stat).unwrap(),
                None,
            )
            .await
            .unwrap();
        rebalancer
            .tick_once(&store, &metrics, &leader, 15_000)
            .await;
        assert_eq!(metrics.pd_drain_completed_total.load(Ordering::Relaxed), 1);
        let (raw2, _) = store.get(&pd_roles_meta_key(model)).await.unwrap().unwrap();
        let after_drain: PdRoleTable = serde_json::from_slice(&raw2).unwrap();
        assert!(!after_drain.worker_weights[&1].draining_decode);
        assert!(after_drain.worker_weights[&1].accepts_prefill());

        let calls = mock.lock().unwrap().pd_role_calls.clone();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0]["role"], "prefill");
        assert_eq!(calls[0]["epoch"], 2);
        assert_eq!(calls[0]["finish_drain"], false);
        assert_eq!(calls[1]["role"], "prefill");
        assert_eq!(calls[1]["epoch"], 2);
        assert_eq!(calls[1]["finish_drain"], true);
    }
}
