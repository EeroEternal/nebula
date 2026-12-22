use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use common::{
    DiskAlert, EndpointInfo, EndpointStats, EndpointStatus, HardwarePool, ModelCacheEntry,
    ModelDeployment, ModelSpec, NodeDiskStatus, NodeStatus, PlacementPlan,
};
use meta::{MetaStore, MetaStoreHandle};
use serde::Serialize;

use crate::args::{CacheCommand, DiskCommand, EndpointCommand, NodeCommand, OutputFormat};
use crate::error::{CliError, CliResult};

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub async fn load_nodes(store: &dyn MetaStore) -> anyhow::Result<Vec<NodeStatus>> {
    let items = store.list_prefix("/nodes/").await?;
    let mut nodes = Vec::new();
    for (k, v, _) in items {
        if k.ends_with("/status") {
            if let Ok(ns) = serde_json::from_slice::<NodeStatus>(&v) {
                nodes.push(ns);
            }
        }
    }
    nodes.sort_by(|a, b| a.node_id.cmp(&b.node_id));
    Ok(nodes)
}

#[derive(Debug, Clone, Serialize)]
pub struct EndpointView {
    pub model_uid: String,
    pub replica_id: u32,
    pub node_id: String,
    pub status: EndpointStatus,
    pub role: String,
    pub engine_type: Option<String>,
    pub base_url: Option<String>,
    pub status_detail: Option<String>,
    pub pending_requests: Option<u64>,
    pub running_requests: Option<u64>,
    pub waiting_requests: Option<u64>,
    pub kv_cache_usage: Option<f64>,
    pub prefix_cache_hit_rate: Option<f64>,
    pub stats_updated_ms: Option<u64>,
}

pub async fn load_endpoints_with_stats(store: &dyn MetaStore) -> anyhow::Result<Vec<EndpointView>> {
    let ep_items = store.list_prefix("/endpoints/").await?;
    let stats_items = store.list_prefix("/stats/").await?;

    let mut stats_map: HashMap<(String, u32), EndpointStats> = HashMap::new();
    for (_k, v, _) in stats_items {
        if let Ok(st) = serde_json::from_slice::<EndpointStats>(&v) {
            stats_map.insert((st.model_uid.clone(), st.replica_id), st);
        }
    }

    let mut views = Vec::new();
    for (_k, v, _) in ep_items {
        if let Ok(ep) = serde_json::from_slice::<EndpointInfo>(&v) {
            let st = stats_map.get(&(ep.model_uid.clone(), ep.replica_id));
            views.push(EndpointView {
                model_uid: ep.model_uid,
                replica_id: ep.replica_id,
                node_id: ep.node_id,
                status: ep.status,
                role: format!("{:?}", ep.role),
                engine_type: ep.engine_type,
                base_url: ep.base_url,
                status_detail: ep.status_detail,
                pending_requests: st.map(|s| s.pending_requests),
                running_requests: st.and_then(|s| s.running_requests),
                waiting_requests: st.and_then(|s| s.waiting_requests),
                kv_cache_usage: st.and_then(|s| s.kv_cache_usage),
                prefix_cache_hit_rate: st.and_then(|s| s.prefix_cache_hit_rate),
                stats_updated_ms: st.map(|s| s.last_updated_ms),
            });
        }
    }
    views.sort_by(|a, b| {
        a.model_uid
            .cmp(&b.model_uid)
            .then_with(|| a.replica_id.cmp(&b.replica_id))
    });
    Ok(views)
}

/// Poll MetaStore until `model_uid` reaches at least `target_ready` Ready endpoints.
pub async fn wait_for_ready_replicas(
    meta_endpoints: &[String],
    model_uid: &str,
    target_ready: u32,
    timeout_secs: u64,
) -> CliResult<usize> {
    let store = MetaStoreHandle::connect(meta_endpoints).await?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_secs.max(1));
    loop {
        let eps = load_endpoints_with_stats(&store).await?;
        let ready = eps
            .iter()
            .filter(|e| e.model_uid == model_uid && e.status == EndpointStatus::Ready)
            .count();
        if ready >= target_ready as usize {
            return Ok(ready);
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(CliError::timeout(
                format!(
                    "timed out waiting for '{model_uid}' to reach {target_ready} Ready replica(s) (currently {ready})"
                ),
                Some(format!(
                    "Run `nebula endpoint list --model {model_uid} --json` and `nebula observe doctor --json`."
                )),
            ));
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

pub async fn run_node_command(
    subcommand: NodeCommand,
    endpoints: &[String],
    output: OutputFormat,
) -> CliResult {
    let store = MetaStoreHandle::connect(endpoints).await?;
    match subcommand {
        NodeCommand::List => {
            let nodes = load_nodes(&store).await?;
            if output == OutputFormat::Json {
                println!("{}", serde_json::to_string_pretty(&nodes)?);
                return Ok(());
            }
            let now = now_ms();
            println!("\n=== Nebula GPU Nodes ({}) ===\n", nodes.len());
            if nodes.is_empty() {
                println!("No registered nodes found in MetaStore.");
                return Ok(());
            }
            println!(
                "{:<22} {:<14} {:<6} {:<24} {:<16} {:<12}",
                "Node ID", "Platform", "GPUs", "VRAM (Used/Total MB)", "Avg GPU Util", "Heartbeat"
            );
            println!("{:-<98}", "");
            for n in &nodes {
                let total_mb: u64 = n.gpus.iter().map(|g| g.memory_total_mb).sum();
                let used_mb: u64 = n.gpus.iter().map(|g| g.memory_used_mb).sum();
                let utils: Vec<u32> = n.gpus.iter().filter_map(|g| g.utilization_gpu).collect();
                let util_str = if utils.is_empty() {
                    "-".to_string()
                } else {
                    let avg = utils.iter().map(|&u| u as u64).sum::<u64>() / utils.len() as u64;
                    format!("{avg}%")
                };
                let age_ms = now.saturating_sub(n.last_heartbeat_ms);
                println!(
                    "{:<22} {:<14} {:<6} {:<24} {:<16} {:>7}ms ago",
                    n.node_id,
                    n.platform.as_deref().unwrap_or("nvidia-cuda"),
                    n.gpus.len(),
                    format!("{used_mb} / {total_mb}"),
                    util_str,
                    age_ms
                );
            }
            println!();
        }
        NodeCommand::Get { node_id } => {
            let key = format!("/nodes/{node_id}/status");
            let Some((bytes, _)) = store.get(&key).await? else {
                return Err(CliError::not_found(
                    format!("node not found: {node_id}"),
                    Some("Run `nebula node list --json` to inspect registered nodes.".into()),
                ));
            };
            let node: NodeStatus = serde_json::from_slice(&bytes)?;
            let disk: Option<NodeDiskStatus> = store
                .get(&format!("/node_disk/{node_id}"))
                .await?
                .and_then(|(b, _)| serde_json::from_slice(&b).ok());

            if output == OutputFormat::Json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "node": node,
                        "disk": disk,
                    }))?
                );
                return Ok(());
            }

            println!("\n=== Node: {} ===", node.node_id);
            println!(
                "Platform:  {}",
                node.platform.as_deref().unwrap_or("nvidia-cuda")
            );
            println!("API Addr:  {}", node.api_addr.as_deref().unwrap_or("-"));
            if let (Some(total), Some(avail)) =
                (node.host_memory_total_mb, node.host_memory_available_mb)
            {
                println!("Host DRAM: {} MB available / {} MB total", avail, total);
            }
            if let Some(d) = &disk {
                println!(
                    "Disk:      {:.1} GB used / {:.1} GB total ({:.1}%)",
                    d.used_bytes as f64 / 1e9,
                    d.total_bytes as f64 / 1e9,
                    d.usage_pct
                );
            }
            println!("\n[GPUs ({})]", node.gpus.len());
            println!(
                "  {:<5} {:<28} {:<20} {:<8} {:<8}",
                "Idx", "Name", "VRAM (Used/Total)", "Util", "Temp"
            );
            for g in &node.gpus {
                println!(
                    "  {:<5} {:<28} {:<20} {:<8} {:<8}",
                    g.index,
                    g.name.as_deref().unwrap_or("-"),
                    format!("{}/{} MB", g.memory_used_mb, g.memory_total_mb),
                    g.utilization_gpu
                        .map(|u| format!("{u}%"))
                        .unwrap_or_else(|| "-".into()),
                    g.temperature_c
                        .map(|t| format!("{t}C"))
                        .unwrap_or_else(|| "-".into()),
                );
            }
            println!();
        }
    }
    Ok(())
}

pub async fn run_endpoint_command(
    subcommand: EndpointCommand,
    endpoints: &[String],
    output: OutputFormat,
) -> CliResult {
    let store = MetaStoreHandle::connect(endpoints).await?;
    match subcommand {
        EndpointCommand::List { model } => {
            let mut views = load_endpoints_with_stats(&store).await?;
            if let Some(m) = &model {
                views.retain(|e| e.model_uid == *m);
            }
            if output == OutputFormat::Json {
                println!("{}", serde_json::to_string_pretty(&views)?);
                return Ok(());
            }
            println!("\n=== Nebula Endpoints ({}) ===\n", views.len());
            if views.is_empty() {
                println!("No active endpoints found.");
                return Ok(());
            }
            println!(
                "{:<22} {:<4} {:<10} {:<16} {:<24} {:<10} {:<8} {:<8}",
                "Model UID", "Rep", "Status", "Node", "URL", "Run/Wait", "KV%", "Hit%"
            );
            println!("{:-<108}", "");
            for e in &views {
                let rw = match (e.running_requests, e.waiting_requests) {
                    (Some(r), Some(w)) => format!("{r}/{w}"),
                    _ => e
                        .pending_requests
                        .map(|p| format!("p={p}"))
                        .unwrap_or_else(|| "-".into()),
                };
                let kv = e
                    .kv_cache_usage
                    .map(|v| format!("{:.0}%", v * 100.0))
                    .unwrap_or_else(|| "-".into());
                let hit = e
                    .prefix_cache_hit_rate
                    .map(|v| format!("{:.0}%", v * 100.0))
                    .unwrap_or_else(|| "-".into());
                println!(
                    "{:<22} {:<4} {:<10} {:<16} {:<24} {:<10} {:<8} {:<8}",
                    e.model_uid,
                    e.replica_id,
                    format!("{:?}", e.status),
                    e.node_id,
                    e.base_url.as_deref().unwrap_or("-"),
                    rw,
                    kv,
                    hit,
                );
            }
            println!();
        }
    }
    Ok(())
}

/// Zero-BFF model list directly aggregated from MetaStore (`/models/`, `/deployments/`, `/endpoints/`).
pub async fn run_model_list_direct(endpoints: &[String], output: OutputFormat) -> CliResult {
    let store = MetaStoreHandle::connect(endpoints).await?;
    let specs_raw = store.list_prefix("/models/").await?;
    let deps_raw = store.list_prefix("/deployments/").await?;
    let ep_views = load_endpoints_with_stats(&store).await?;

    let mut specs: HashMap<String, ModelSpec> = HashMap::new();
    for (k, v, _) in specs_raw {
        if k.ends_with("/spec") {
            if let Ok(s) = serde_json::from_slice::<ModelSpec>(&v) {
                specs.insert(s.model_uid.clone(), s);
            }
        }
    }
    let mut deps: HashMap<String, ModelDeployment> = HashMap::new();
    for (_k, v, _) in deps_raw {
        if let Ok(d) = serde_json::from_slice::<ModelDeployment>(&v) {
            deps.insert(d.model_uid.clone(), d);
        }
    }

    let mut uids: Vec<String> = specs
        .keys()
        .chain(deps.keys())
        .cloned()
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    uids.sort();

    let mut rows = Vec::new();
    for uid in uids {
        let spec = specs.get(&uid);
        let dep = deps.get(&uid);
        let ready = ep_views
            .iter()
            .filter(|e| e.model_uid == uid && e.status == EndpointStatus::Ready)
            .count();
        let total = ep_views.iter().filter(|e| e.model_uid == uid).count();
        let desired = dep.map(|d| d.replicas).unwrap_or(0);
        let state = dep
            .map(|d| format!("{:?}", d.desired_state))
            .unwrap_or_else(|| "Registered".into());
        rows.push(serde_json::json!({
            "model_uid": uid,
            "model_name": spec.map(|s| s.model_name.as_str()).unwrap_or("-"),
            "engine_type": spec.and_then(|s| s.engine_type.as_deref()).unwrap_or("xengine"),
            "desired_state": state,
            "replicas": { "ready": ready, "total": total, "desired": desired },
        }));
    }

    if output == OutputFormat::Json {
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }

    println!("\n=== Nebula Models ({}) ===\n", rows.len());
    if rows.is_empty() {
        println!("No models found.");
        return Ok(());
    }
    println!(
        "{:<24} {:<32} {:<12} {:<10} {:<12}",
        "UID", "Name", "State", "Engine", "Ready/Des"
    );
    println!("{:-<94}", "");
    for r in &rows {
        println!(
            "{:<24} {:<32} {:<12} {:<10} {}/{}",
            r["model_uid"].as_str().unwrap_or(""),
            r["model_name"].as_str().unwrap_or(""),
            r["desired_state"].as_str().unwrap_or(""),
            r["engine_type"].as_str().unwrap_or(""),
            r["replicas"]["ready"].as_u64().unwrap_or(0),
            r["replicas"]["desired"].as_u64().unwrap_or(0),
        );
    }
    println!();
    Ok(())
}

/// Zero-BFF model detail directly from MetaStore.
pub async fn run_model_get_direct(
    endpoints: &[String],
    model_uid: &str,
    output: OutputFormat,
) -> CliResult {
    let store = MetaStoreHandle::connect(endpoints).await?;
    let spec: Option<ModelSpec> = store
        .get(&format!("/models/{model_uid}/spec"))
        .await?
        .and_then(|(b, _)| serde_json::from_slice(&b).ok());
    let dep: Option<ModelDeployment> = store
        .get(&format!("/deployments/{model_uid}"))
        .await?
        .and_then(|(b, _)| serde_json::from_slice(&b).ok());
    let plan: Option<PlacementPlan> = store
        .get(&format!("/placements/{model_uid}"))
        .await?
        .and_then(|(b, _)| serde_json::from_slice(&b).ok());
    let eps: Vec<EndpointView> = load_endpoints_with_stats(&store)
        .await?
        .into_iter()
        .filter(|e| e.model_uid == model_uid)
        .collect();

    if spec.is_none() && dep.is_none() && eps.is_empty() {
        return Err(CliError::not_found(
            format!("model not found: {model_uid}"),
            Some("Run `nebula model list --json` to inspect deployed models.".into()),
        ));
    }

    let detail = serde_json::json!({
        "model_uid": model_uid,
        "spec": spec,
        "deployment": dep,
        "placement": plan,
        "endpoints": eps,
    });

    if output == OutputFormat::Json {
        println!("{}", serde_json::to_string_pretty(&detail)?);
    } else {
        println!("\n=== Model: {model_uid} ===");
        if let Some(s) = &spec {
            println!("Name:       {}", s.model_name);
            println!(
                "Engine:     {}",
                s.engine_type.as_deref().unwrap_or("xengine")
            );
        }
        if let Some(d) = &dep {
            println!(
                "State:      {:?} (replicas={})",
                d.desired_state, d.replicas
            );
        }
        println!("Endpoints:  {}", eps.len());
        for e in &eps {
            println!(
                "  replica={} node={} status={:?} url={}",
                e.replica_id,
                e.node_id,
                e.status,
                e.base_url.as_deref().unwrap_or("-")
            );
        }
        println!();
    }
    Ok(())
}

/// Zero-BFF cache inspection directly from MetaStore `/model_cache/`.
pub async fn run_cache_command(
    subcommand: CacheCommand,
    endpoints: &[String],
    output: OutputFormat,
) -> CliResult {
    let store = MetaStoreHandle::connect(endpoints).await?;
    let CacheCommand::List { node } = subcommand;
    let prefix = match &node {
        Some(n) => format!("/model_cache/{n}/"),
        None => "/model_cache/".to_string(),
    };
    let raw = store.list_prefix(&prefix).await?;
    let mut entries = Vec::new();
    for (_k, v, _) in raw {
        if let Ok(e) = serde_json::from_slice::<ModelCacheEntry>(&v) {
            entries.push(e);
        }
    }
    if output == OutputFormat::Json {
        println!("{}", serde_json::to_string_pretty(&entries)?);
        return Ok(());
    }
    println!("\n=== Cached Models ({}) ===\n", entries.len());
    if entries.is_empty() {
        println!("No cached models found.");
        return Ok(());
    }
    println!(
        "{:<18} {:<36} {:<12} {:<12}",
        "Node", "Model", "Size GB", "Complete"
    );
    println!("{:-<82}", "");
    for e in &entries {
        println!(
            "{:<18} {:<36} {:<12.2} {}",
            e.node_id,
            e.model_name,
            e.size_bytes as f64 / 1e9,
            e.complete
        );
    }
    println!();
    Ok(())
}

/// Zero-BFF disk & alert inspection directly from MetaStore (`/node_disk/`, `/alerts/`).
pub async fn run_disk_command(
    subcommand: DiskCommand,
    endpoints: &[String],
    output: OutputFormat,
) -> CliResult {
    let DiskCommand::Status = subcommand;
    let store = MetaStoreHandle::connect(endpoints).await?;
    let disks: Vec<NodeDiskStatus> = store
        .list_prefix("/node_disk/")
        .await?
        .into_iter()
        .filter_map(|(_, v, _)| serde_json::from_slice(&v).ok())
        .collect();
    let alerts: Vec<DiskAlert> = store
        .list_prefix("/alerts/")
        .await?
        .into_iter()
        .filter_map(|(_, v, _)| serde_json::from_slice(&v).ok())
        .collect();

    if output == OutputFormat::Json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "disks": disks,
                "alerts": alerts,
            }))?
        );
        return Ok(());
    }
    println!(
        "\n=== Node Disk Status ({} nodes, {} alerts) ===\n",
        disks.len(),
        alerts.len()
    );
    for d in &disks {
        println!(
            "  {:<20} {:.1}/{:.1} GB ({:.1}%)",
            d.node_id,
            d.used_bytes as f64 / 1e9,
            d.total_bytes as f64 / 1e9,
            d.usage_pct
        );
    }
    for a in &alerts {
        println!(
            "  [ALERT] node={} {:?}: {}",
            a.node_id, a.alert_type, a.message
        );
    }
    println!();
    Ok(())
}

/// Compute cluster GPU/VRAM capacity and pool allocation headroom directly from MetaStore.
pub async fn run_capacity_command(endpoints: &[String], output: OutputFormat) -> CliResult {
    let store = MetaStoreHandle::connect(endpoints).await?;
    let nodes = load_nodes(&store).await?;
    let pools: Vec<HardwarePool> = store
        .list_prefix("/pools/")
        .await?
        .into_iter()
        .filter_map(|(_, v, _)| serde_json::from_slice(&v).ok())
        .collect();
    let placements: Vec<PlacementPlan> = store
        .list_prefix("/placements/")
        .await?
        .into_iter()
        .filter_map(|(_, v, _)| serde_json::from_slice(&v).ok())
        .collect();

    let total_gpus: usize = nodes.iter().map(|n| n.gpus.len()).sum();
    let total_vram_mb: u64 = nodes
        .iter()
        .flat_map(|n| n.gpus.iter())
        .map(|g| g.memory_total_mb)
        .sum();
    let used_vram_mb: u64 = nodes
        .iter()
        .flat_map(|n| n.gpus.iter())
        .map(|g| g.memory_used_mb)
        .sum();
    let free_vram_mb = total_vram_mb.saturating_sub(used_vram_mb);
    let active_assignments: usize = placements.iter().map(|p| p.assignments.len()).sum();

    let per_node: Vec<serde_json::Value> = nodes
        .iter()
        .map(|n| {
            let t: u64 = n.gpus.iter().map(|g| g.memory_total_mb).sum();
            let u: u64 = n.gpus.iter().map(|g| g.memory_used_mb).sum();
            let assigned = placements
                .iter()
                .flat_map(|p| p.assignments.iter())
                .filter(|a| a.node_id == n.node_id)
                .count();
            serde_json::json!({
                "node_id": n.node_id,
                "platform": n.platform.as_deref().unwrap_or("nvidia-cuda"),
                "gpus": n.gpus.len(),
                "vram_used_mb": u,
                "vram_free_mb": t.saturating_sub(u),
                "vram_total_mb": t,
                "placed_replicas": assigned,
            })
        })
        .collect();

    let report = serde_json::json!({
        "summary": {
            "nodes": nodes.len(),
            "pools": pools.len(),
            "total_gpus": total_gpus,
            "vram_used_mb": used_vram_mb,
            "vram_free_mb": free_vram_mb,
            "vram_total_mb": total_vram_mb,
            "active_assignments": active_assignments,
        },
        "nodes": per_node,
        "pools": pools,
    });

    if output == OutputFormat::Json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }

    println!("\n=== Nebula Cluster Capacity ===\n");
    println!(
        "Total: {} nodes | {} pools | {} GPUs | VRAM Free/Total: {}/{} MB | Placed Replicas: {}\n",
        nodes.len(),
        pools.len(),
        total_gpus,
        free_vram_mb,
        total_vram_mb,
        active_assignments
    );
    println!(
        "{:<22} {:<14} {:<6} {:<24} {:<10}",
        "Node ID", "Platform", "GPUs", "VRAM Free/Total (MB)", "Replicas"
    );
    println!("{:-<80}", "");
    for r in &per_node {
        println!(
            "{:<22} {:<14} {:<6} {:<24} {:<10}",
            r["node_id"].as_str().unwrap_or(""),
            r["platform"].as_str().unwrap_or(""),
            r["gpus"].as_u64().unwrap_or(0),
            format!(
                "{} / {}",
                r["vram_free_mb"].as_u64().unwrap_or(0),
                r["vram_total_mb"].as_u64().unwrap_or(0)
            ),
            r["placed_replicas"].as_u64().unwrap_or(0),
        );
    }
    println!();
    Ok(())
}
