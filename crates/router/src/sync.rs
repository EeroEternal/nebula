use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;

use common::{EndpointInfo, EndpointStats, PlacementPlan};
use meta::{MetaStore, MetaStoreHandle};

pub async fn endpoints_sync_loop(
    store: MetaStoreHandle,
    router: Arc<crate::Router>,
) -> anyhow::Result<()> {
    loop {
        let (items, snap_rev) = match store.list_prefix_snapshot("/endpoints/").await {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!(error=%e, "failed to list endpoints, will retry");
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
        };

        let mut snapshot: Vec<EndpointInfo> = Vec::new();
        for (_k, v, _rev) in items {
            if let Ok(info) = serde_json::from_slice::<EndpointInfo>(&v) {
                snapshot.push(info);
            }
        }
        router.replace_all_endpoints(snapshot);

        let mut stream = match store.watch_prefix("/endpoints/", Some(snap_rev)).await {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(error=%e, "failed to watch endpoints, will resync");
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
        };

        while let Some(ev) = stream.next().await {
            if let Some(v) = ev.value {
                if let Ok(info) = serde_json::from_slice::<EndpointInfo>(&v) {
                    router.upsert_endpoint(info);
                }
            } else {
                let parts: Vec<&str> = ev.key.split('/').collect();
                if parts.len() >= 4 {
                    if let Ok(replica_id) = parts[3].parse::<u32>() {
                        router.remove_endpoint(parts[2], replica_id);
                    }
                }
            }
        }

        tracing::warn!("endpoints watch stream ended, full resync");
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

fn placement_has_shared_l2(plan: &PlacementPlan) -> bool {
    plan.assignments.iter().any(|a| {
        a.kv_sharing
            .as_ref()
            .and_then(|kv| kv.shared_l2.as_ref())
            .is_some_and(|s| !common::xengine_shared_l2_env(s).is_empty())
    })
}

pub async fn placement_sync_loop(
    store: MetaStoreHandle,
    router: Arc<crate::Router>,
) -> anyhow::Result<()> {
    loop {
        let (items, snap_rev) = match store.list_prefix_snapshot("/placements/").await {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!(error=%e, "failed to list placements, will retry");
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
        };

        let mut versions = Vec::new();
        for (_k, v, _rev) in items {
            if let Ok(plan) = serde_json::from_slice::<PlacementPlan>(&v) {
                router.set_model_mapping(&plan.model_uid, &plan.model_name);
                if placement_has_shared_l2(&plan) {
                    router.set_model_shared_l2(&plan.model_uid, true);
                } else {
                    router.clear_model_shared_l2(&plan.model_uid);
                }
                versions.push((plan.model_uid, plan.version));
            }
        }
        router.replace_all_plan_versions(versions);

        let mut stream = match store.watch_prefix("/placements/", Some(snap_rev)).await {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(error=%e, "failed to watch placements, will resync");
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
        };

        while let Some(ev) = stream.next().await {
            match ev.value {
                Some(v) => {
                    let Ok(plan) = serde_json::from_slice::<PlacementPlan>(&v) else {
                        continue;
                    };
                    router.set_model_mapping(&plan.model_uid, &plan.model_name);
                    if placement_has_shared_l2(&plan) {
                        router.set_model_shared_l2(&plan.model_uid, true);
                    } else {
                        router.clear_model_shared_l2(&plan.model_uid);
                    }
                    router.set_plan_version(&plan.model_uid, plan.version);
                }
                None => {
                    // /placements/{model_uid}
                    let model_uid = ev
                        .key
                        .strip_prefix("/placements/")
                        .unwrap_or(&ev.key)
                        .to_string();
                    if !model_uid.is_empty() {
                        router.clear_plan_version(&model_uid);
                        router.clear_model_shared_l2(&model_uid);
                    }
                }
            }
        }

        tracing::warn!("placements watch stream ended, full resync");
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// P0-2: control-plane hot path — watch MetaStore `/stats/` (not xtrace).
pub async fn stats_sync_loop(
    store: MetaStoreHandle,
    router: Arc<crate::Router>,
) -> anyhow::Result<()> {
    loop {
        let (items, snap_rev) = match store.list_prefix_snapshot("/stats/").await {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!(error=%e, "failed to list stats, will retry");
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
        };

        let mut snapshot: Vec<EndpointStats> = Vec::new();
        for (_k, v, _rev) in items {
            if let Ok(stats) = serde_json::from_slice::<EndpointStats>(&v) {
                snapshot.push(stats);
            }
        }
        router.replace_all_stats(snapshot);

        let mut stream = match store.watch_prefix("/stats/", Some(snap_rev)).await {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(error=%e, "failed to watch stats, will resync");
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
        };

        while let Some(ev) = stream.next().await {
            if let Some(v) = ev.value {
                if let Ok(stats) = serde_json::from_slice::<EndpointStats>(&v) {
                    router.upsert_stats(stats);
                }
            } else {
                // /stats/{model_uid}/{replica_id}
                let parts: Vec<&str> = ev.key.split('/').collect();
                if parts.len() >= 4 {
                    if let Ok(replica_id) = parts[3].parse::<u32>() {
                        router.remove_stats(parts[2], replica_id);
                    }
                }
            }
        }

        tracing::warn!("stats watch stream ended, full resync");
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

pub async fn models_sync_loop(
    store: MetaStoreHandle,
    router: Arc<crate::Router>,
) -> anyhow::Result<()> {
    use common::ModelSpec;

    loop {
        let (items, snap_rev) = match store.list_prefix_snapshot("/models/").await {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!(error=%e, "failed to list model specs, will retry");
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
        };

        for (key, v, _rev) in &items {
            if !key.ends_with("/spec") {
                continue;
            }
            if let Ok(spec) = serde_json::from_slice::<ModelSpec>(v) {
                router.register_model_spec(&spec);
            }
        }

        let mut stream = match store.watch_prefix("/models/", Some(snap_rev)).await {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(error=%e, "failed to watch model specs, will resync");
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
        };

        while let Some(ev) = stream.next().await {
            if !ev.key.ends_with("/spec") {
                continue;
            }
            let model_uid = ev
                .key
                .strip_prefix("/models/")
                .and_then(|rest| rest.strip_suffix("/spec"))
                .unwrap_or("")
                .to_string();
            match ev.value {
                Some(v) => {
                    if let Ok(spec) = serde_json::from_slice::<ModelSpec>(&v) {
                        router.register_model_spec(&spec);
                    }
                }
                None => {
                    if !model_uid.is_empty() {
                        router.clear_model_mappings(&model_uid);
                    }
                }
            }
        }

        tracing::warn!("model specs watch stream ended, full resync");
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// Phase 3 (Dynamic Symmetric P/D): watch `/pd_roles/` in MetaStore and mirror CAS
/// role tables into `Router` so `route_internal()` and `/internal/pd/select-decode`
/// immediately honor live P/D role transitions and `D -> P` drain exclusions.
pub async fn pd_roles_sync_loop(
    store: MetaStoreHandle,
    router: Arc<crate::Router>,
) -> anyhow::Result<()> {
    use common::PdRoleTable;

    loop {
        let (items, snap_rev) = match store.list_prefix_snapshot("/pd_roles/").await {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!(error=%e, "failed to list pd_roles, will retry");
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
        };

        let mut snapshot: Vec<(String, PdRoleTable)> = Vec::new();
        for (key, v, _rev) in &items {
            if let Ok(table) = serde_json::from_slice::<PdRoleTable>(v) {
                let id = key
                    .strip_prefix("/pd_roles/")
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&table.deployment_id)
                    .to_string();
                snapshot.push((id, table));
            }
        }
        router.replace_all_pd_roles(snapshot);

        let mut stream = match store.watch_prefix("/pd_roles/", Some(snap_rev)).await {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(error=%e, "failed to watch pd_roles, will resync");
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
        };

        while let Some(ev) = stream.next().await {
            let model_uid = ev
                .key
                .strip_prefix("/pd_roles/")
                .unwrap_or("")
                .trim()
                .to_string();
            match ev.value {
                Some(v) => {
                    if let Ok(table) = serde_json::from_slice::<PdRoleTable>(&v) {
                        let key_id = if model_uid.is_empty() {
                            table.deployment_id.clone()
                        } else {
                            model_uid
                        };
                        router.upsert_pd_roles(key_id, table);
                    }
                }
                None => {
                    if !model_uid.is_empty() {
                        router.remove_pd_roles(&model_uid);
                    }
                }
            }
        }

        tracing::warn!("pd_roles watch stream ended, full resync");
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

#[derive(Debug, Default, serde::Deserialize)]
struct StepStatsScrapePayload {
    #[serde(default)]
    samples: Vec<StepStatsScrapeSample>,
}

#[derive(Debug, Default, serde::Deserialize)]
struct StepStatsScrapeSample {
    #[serde(default)]
    ts_ms: u64,
    #[serde(default)]
    is_decode: bool,
    #[serde(default)]
    batch_size: u32,
    #[serde(default)]
    uncached_tokens: u32,
    #[serde(default)]
    cached_tokens: u32,
    #[serde(default)]
    restored_tokens: u32,
    #[serde(default)]
    step_ms: f64,
}

/// Background Roofline NNLS calibration loop: periodically scrapes `GET /admin/step-stats`
/// from Ready `xengine` endpoints and feeds new samples into `OnlineLatencyPredictor` so
/// `PredictedTtft` uses hardware-calibrated prefill & L2 fetch rates.
pub async fn roofline_step_stats_loop(router: Arc<crate::Router>) {
    let interval_secs = std::env::var("NEBULA_ROOFLINE_SCRAPE_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&s| s >= 2)
        .unwrap_or(15);
    let api_key = std::env::var("NEBULA_AGENT_RETENTION_API_KEY")
        .or_else(|_| std::env::var("NEBULA_XENGINE_API_KEY"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .build()
        .unwrap_or_default();
    let mut last_ts_by_ep: std::collections::HashMap<(String, u32), u64> =
        std::collections::HashMap::new();

    loop {
        tokio::time::sleep(Duration::from_secs(interval_secs)).await;
        if router.strategy_name() != "predicted_ttft" {
            continue;
        }
        let eps = router.ready_endpoints_snapshot();
        for ep in eps {
            let Some(base) = ep.base_url.as_deref() else {
                continue;
            };
            let url = format!("{}/admin/step-stats", base.trim_end_matches('/'));
            let mut req = http.get(&url);
            if let Some(ref key) = api_key {
                req = req.header(reqwest::header::AUTHORIZATION, format!("Bearer {key}"));
            }
            let Ok(resp) = req.send().await else {
                continue;
            };
            if !resp.status().is_success() {
                continue;
            }
            let Ok(payload) = resp.json::<StepStatsScrapePayload>().await else {
                continue;
            };
            let ep_key = (ep.model_uid.clone(), ep.replica_id);
            let last_seen = last_ts_by_ep.get(&ep_key).copied().unwrap_or(0);
            let mut max_ts = last_seen;
            let mut prefill_samples = Vec::new();
            let mut decode_samples = Vec::new();
            for s in payload.samples {
                if s.ts_ms <= last_seen || !s.step_ms.is_finite() || s.step_ms <= 0.0 {
                    continue;
                }
                max_ts = max_ts.max(s.ts_ms);
                if s.is_decode {
                    decode_samples.push(crate::latency_predictor::RooflineDecodeSample {
                        batch_size: s.batch_size.max(1) as f64,
                        expert_activation_ratio: 8.0 / 256.0,
                        tokens_per_seq: 1.0,
                        step_ms: s.step_ms,
                    });
                } else if s.uncached_tokens > 0 || s.restored_tokens > 0 {
                    prefill_samples.push(
                        crate::latency_predictor::RooflinePrefillSample::from_single_seq(
                            s.uncached_tokens as f64,
                            s.cached_tokens as f64,
                            s.restored_tokens as f64,
                            s.step_ms,
                        ),
                    );
                }
            }
            if max_ts > last_seen {
                last_ts_by_ep.insert(ep_key, max_ts);
                router.ingest_roofline_step_samples(
                    &ep.model_uid,
                    &prefill_samples,
                    &decode_samples,
                );
            }
        }
    }
}
