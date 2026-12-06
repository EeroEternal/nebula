use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;
use nebula_common::{EndpointInfo, EndpointStats, EndpointStatus, NodeDiskStatus, NodeStatus};
use nebula_meta::{MetaStore, MetaStoreHandle};
use serde::Serialize;

use crate::args::{EndpointCommand, NodeCommand, OutputFormat};

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub async fn load_nodes(store: &dyn MetaStore) -> Result<Vec<NodeStatus>> {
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
}

pub async fn load_endpoints_with_stats(store: &dyn MetaStore) -> Result<Vec<EndpointView>> {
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

pub async fn run_node_command(
    subcommand: NodeCommand,
    endpoints: &[String],
    output: OutputFormat,
) -> Result<()> {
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
                if output == OutputFormat::Json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "found": false,
                            "node_id": node_id,
                        }))?
                    );
                } else {
                    eprintln!("Node not found: {node_id}");
                }
                std::process::exit(1);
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
) -> Result<()> {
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
