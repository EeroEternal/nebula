use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;

use common::{EndpointInfo, EndpointStats, ModelSpec, PlacementPlan};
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

        let snapshot: Vec<EndpointInfo> = items
            .into_iter()
            .filter_map(|(_, v, _)| serde_json::from_slice::<EndpointInfo>(&v).ok())
            .collect();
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
                    if let Ok(plan) = serde_json::from_slice::<PlacementPlan>(&v) {
                        router.set_model_mapping(&plan.model_uid, &plan.model_name);
                        router.set_plan_version(&plan.model_uid, plan.version);
                    }
                }
                None => {
                    if let Some(uid) = ev.key.strip_prefix("/placements/") {
                        router.remove_plan_version(uid);
                    }
                }
            }
        }

        tracing::warn!("placements watch stream ended, full resync");
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

pub async fn models_sync_loop(
    store: MetaStoreHandle,
    router: Arc<crate::Router>,
) -> anyhow::Result<()> {
    loop {
        let (items, snap_rev) = match store.list_prefix_snapshot("/models/").await {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!(error=%e, "failed to list model specs, will retry");
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
        };

        for (k, v, _rev) in items {
            if k.ends_with("/spec") {
                if let Ok(spec) = serde_json::from_slice::<ModelSpec>(&v) {
                    router.set_model_mapping(&spec.model_uid, &spec.model_name);
                }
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
            if ev.key.ends_with("/spec") {
                if let Some(v) = ev.value {
                    if let Ok(spec) = serde_json::from_slice::<ModelSpec>(&v) {
                        router.set_model_mapping(&spec.model_uid, &spec.model_name);
                    }
                }
            }
        }

        tracing::warn!("models watch stream ended, full resync");
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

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

        let snapshot: Vec<EndpointStats> = items
            .into_iter()
            .filter_map(|(_, v, _)| serde_json::from_slice::<EndpointStats>(&v).ok())
            .collect();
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
