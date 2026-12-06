use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use nebula_common::EndpointStatus;
use nebula_meta::{MetaStore, MetaStoreHandle, SCHEDULER_ELECTION_KEY};
use reqwest::Client;
use serde::Serialize;
use tokio_stream::StreamExt;

use crate::args::{ObserveCommand, OutputFormat};
use crate::meta_cmd::{query_raft_status, RaftPeerStatus};
use crate::node_cmd::{load_endpoints_with_stats, load_nodes, EndpointView};

#[derive(Debug, Clone, Serialize)]
pub struct ComponentHealth {
    pub name: String,
    pub url: String,
    pub healthy: bool,
    pub status_code: Option<u16>,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ParsedMetric {
    pub component: String,
    pub name: String,
    pub labels: String,
    pub value: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct DoctorCheck {
    pub check: String,
    pub status: &'static str, // "pass" | "warn" | "fail"
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ClusterOverview {
    pub meta_endpoints: Vec<String>,
    pub raft_peers: Vec<RaftPeerStatus>,
    pub components: Vec<ComponentHealth>,
    pub scheduler_leader: Option<serde_json::Value>,
    pub node_count: usize,
    pub total_gpus: usize,
    pub total_vram_mb: u64,
    pub used_vram_mb: u64,
    pub deployment_count: usize,
    pub endpoint_summary: EndpointSummary,
    pub endpoints: Vec<EndpointView>,
}

#[derive(Debug, Default, Serialize)]
pub struct EndpointSummary {
    pub total: usize,
    pub ready: usize,
    pub starting: usize,
    pub unhealthy: usize,
    pub draining: usize,
    pub failed: usize,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

async fn probe_http(client: &Client, name: &str, url: &str) -> ComponentHealth {
    match client.get(url).timeout(Duration::from_secs(3)).send().await {
        Ok(resp) => {
            let code = resp.status().as_u16();
            let healthy = resp.status().is_success();
            ComponentHealth {
                name: name.to_string(),
                url: url.to_string(),
                healthy,
                status_code: Some(code),
                detail: if healthy {
                    None
                } else {
                    Some(format!("HTTP {code}"))
                },
            }
        }
        Err(e) => ComponentHealth {
            name: name.to_string(),
            url: url.to_string(),
            healthy: false,
            status_code: None,
            detail: Some(e.to_string()),
        },
    }
}

/// Parse standard Prometheus exposition text into structured metric samples.
pub fn parse_prometheus_text(
    component: &str,
    text: &str,
    filter: Option<&str>,
) -> Vec<ParsedMetric> {
    let mut out = Vec::new();
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((lhs, val_str)) = line.rsplit_once(char::is_whitespace) else {
            continue;
        };
        let Ok(value) = val_str.trim().parse::<f64>() else {
            continue;
        };
        let lhs = lhs.trim();
        let (name, labels) = match lhs.find('{') {
            Some(idx) => (&lhs[..idx], lhs[idx..].to_string()),
            None => (lhs, String::new()),
        };
        if let Some(f) = filter {
            if !name.contains(f) && !labels.contains(f) {
                continue;
            }
        }
        out.push(ParsedMetric {
            component: component.to_string(),
            name: name.to_string(),
            labels,
            value,
        });
    }
    out
}

pub async fn run_observe_command(
    subcommand: ObserveCommand,
    meta_endpoints: &[String],
    gateway_url: &str,
    router_url: &str,
    client: &Client,
    output: OutputFormat,
) -> Result<()> {
    match subcommand {
        ObserveCommand::Overview => {
            run_overview(meta_endpoints, gateway_url, router_url, client, output).await
        }
        ObserveCommand::Doctor => {
            run_doctor(meta_endpoints, gateway_url, router_url, client, output).await
        }
        ObserveCommand::Metrics { component, filter } => {
            run_metrics(
                gateway_url,
                router_url,
                client,
                &component,
                filter.as_deref(),
                output,
            )
            .await
        }
        ObserveCommand::Watch { prefix, limit } => {
            run_watch(meta_endpoints, &prefix, limit, output).await
        }
    }
}

async fn run_overview(
    meta_endpoints: &[String],
    gateway_url: &str,
    router_url: &str,
    client: &Client,
    output: OutputFormat,
) -> Result<()> {
    let store = MetaStoreHandle::connect(meta_endpoints).await?;
    let nodes = load_nodes(&store).await?;
    let endpoints = load_endpoints_with_stats(&store).await?;
    let deployments = store.list_prefix("/deployments/").await?;
    let scheduler_leader = store
        .get(SCHEDULER_ELECTION_KEY)
        .await?
        .and_then(|(b, _)| serde_json::from_slice::<serde_json::Value>(&b).ok());

    let raft_peers = query_raft_status(client, meta_endpoints).await;
    let gw_health = probe_http(
        client,
        "gateway",
        &format!("{}/healthz", gateway_url.trim_end_matches('/')),
    )
    .await;
    let router_health = probe_http(
        client,
        "router",
        &format!("{}/healthz", router_url.trim_end_matches('/')),
    )
    .await;

    let mut ep_sum = EndpointSummary {
        total: endpoints.len(),
        ..Default::default()
    };
    for e in &endpoints {
        match e.status {
            EndpointStatus::Ready => ep_sum.ready += 1,
            EndpointStatus::Starting => ep_sum.starting += 1,
            EndpointStatus::Unhealthy => ep_sum.unhealthy += 1,
            EndpointStatus::Draining => ep_sum.draining += 1,
            EndpointStatus::Failed => ep_sum.failed += 1,
        }
    }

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

    let overview = ClusterOverview {
        meta_endpoints: meta_endpoints.to_vec(),
        raft_peers,
        components: vec![gw_health, router_health],
        scheduler_leader,
        node_count: nodes.len(),
        total_gpus,
        total_vram_mb,
        used_vram_mb,
        deployment_count: deployments.len(),
        endpoint_summary: ep_sum,
        endpoints,
    };

    if output == OutputFormat::Json {
        println!("{}", serde_json::to_string_pretty(&overview)?);
        return Ok(());
    }

    println!("\n=== Nebula Cluster Overview ===\n");
    println!("Meta Endpoints: {}", overview.meta_endpoints.join(", "));
    if let Some(leader) = &overview.scheduler_leader {
        println!(
            "Scheduler:      leader={} epoch={}",
            leader["holder_id"].as_str().unwrap_or("?"),
            leader["epoch"].as_u64().unwrap_or(0)
        );
    } else {
        println!("Scheduler:      (no active leader elected)");
    }
    println!(
        "Capacity:       {} nodes | {} GPUs | VRAM {}/{} MB",
        overview.node_count, overview.total_gpus, overview.used_vram_mb, overview.total_vram_mb
    );
    println!(
        "Workloads:      {} deployments | {} endpoints (ready={}, starting={}, unhealthy={}, failed={})",
        overview.deployment_count,
        overview.endpoint_summary.total,
        overview.endpoint_summary.ready,
        overview.endpoint_summary.starting,
        overview.endpoint_summary.unhealthy,
        overview.endpoint_summary.failed
    );

    println!("\n[Components]");
    for c in &overview.components {
        println!(
            "  {:<10} {:<8} {}",
            c.name,
            if c.healthy { "OK" } else { "DOWN" },
            c.url
        );
    }

    if !overview.raft_peers.is_empty() {
        println!("\n[Meta Raft Peers]");
        for p in &overview.raft_peers {
            println!(
                "  {:<28} reachable={} state={} leader={}",
                p.endpoint,
                p.reachable,
                p.state.as_deref().unwrap_or("-"),
                p.current_leader
                    .map(|l| l.to_string())
                    .unwrap_or_else(|| "-".into())
            );
        }
    }
    println!();
    Ok(())
}

async fn run_doctor(
    meta_endpoints: &[String],
    gateway_url: &str,
    router_url: &str,
    client: &Client,
    output: OutputFormat,
) -> Result<()> {
    let mut checks = Vec::new();

    // 1. MetaStore connectivity
    let store = match MetaStoreHandle::connect(meta_endpoints).await {
        Ok(s) => match s.list_prefix_snapshot("/").await {
            Ok((items, rev)) => {
                checks.push(DoctorCheck {
                    check: "meta.connectivity".into(),
                    status: "pass",
                    detail: format!(
                        "connected to {:?} (keys={}, revision={})",
                        meta_endpoints,
                        items.len(),
                        rev
                    ),
                    hint: None,
                });
                Some(s)
            }
            Err(e) => {
                checks.push(DoctorCheck {
                    check: "meta.connectivity".into(),
                    status: "fail",
                    detail: format!("meta read failed: {e}"),
                    hint: Some("Verify NEBULA_META_ENDPOINT and nebula-metad/etcd health.".into()),
                });
                None
            }
        },
        Err(e) => {
            checks.push(DoctorCheck {
                check: "meta.connectivity".into(),
                status: "fail",
                detail: format!("cannot connect to {:?}: {e}", meta_endpoints),
                hint: Some("Start nebula-metad or pass --meta-endpoint nebula://host:2380.".into()),
            });
            None
        }
    };

    // 2. Raft quorum check (when using nebula:// endpoints)
    let raft_peers = query_raft_status(client, meta_endpoints).await;
    if !raft_peers.is_empty() {
        let reachable = raft_peers.iter().filter(|p| p.reachable).count();
        let raft_nodes: Vec<&RaftPeerStatus> = raft_peers
            .iter()
            .filter(|p| p.current_term.is_some())
            .collect();
        if !raft_nodes.is_empty() {
            let leaders: std::collections::HashSet<u64> =
                raft_nodes.iter().filter_map(|p| p.current_leader).collect();
            let quorum = (raft_peers.len() / 2) + 1;
            if reachable >= quorum && leaders.len() == 1 {
                checks.push(DoctorCheck {
                    check: "meta.raft_quorum".into(),
                    status: "pass",
                    detail: format!(
                        "{}/{} peers reachable, single leader node {:?}",
                        reachable,
                        raft_peers.len(),
                        leaders.iter().next().unwrap()
                    ),
                    hint: None,
                });
            } else {
                checks.push(DoctorCheck {
                    check: "meta.raft_quorum".into(),
                    status: "fail",
                    detail: format!(
                        "reachable={}/{}, distinct leaders={:?}",
                        reachable,
                        raft_peers.len(),
                        leaders
                    ),
                    hint: Some("Run `nebula meta raft-status` and inspect down peers.".into()),
                });
            }
        }
    }

    if let Some(store) = &store {
        // 3. Scheduler leadership
        match store.get(SCHEDULER_ELECTION_KEY).await {
            Ok(Some((bytes, _))) => {
                if let Ok(rec) = serde_json::from_slice::<serde_json::Value>(&bytes) {
                    let holder = rec["holder_id"].as_str().unwrap_or("unknown");
                    let exp = rec["expires_at_ms"].as_u64().unwrap_or(0);
                    if exp > now_ms() {
                        checks.push(DoctorCheck {
                            check: "scheduler.leader".into(),
                            status: "pass",
                            detail: format!("active leader '{holder}'"),
                            hint: None,
                        });
                    } else {
                        checks.push(DoctorCheck {
                            check: "scheduler.leader".into(),
                            status: "warn",
                            detail: format!("leader record for '{holder}' appears expired"),
                            hint: Some("Check nebula-scheduler process and clock sync.".into()),
                        });
                    }
                }
            }
            _ => checks.push(DoctorCheck {
                check: "scheduler.leader".into(),
                status: "warn",
                detail: "no scheduler leader key found".into(),
                hint: Some("Ensure at least one nebula-scheduler instance is running.".into()),
            }),
        }

        // 4. Node heartbeats
        if let Ok(nodes) = load_nodes(store).await {
            let now = now_ms();
            let stale: Vec<String> = nodes
                .iter()
                .filter(|n| now.saturating_sub(n.last_heartbeat_ms) > 30_000)
                .map(|n| n.node_id.clone())
                .collect();
            if nodes.is_empty() {
                checks.push(DoctorCheck {
                    check: "nodes.registered".into(),
                    status: "warn",
                    detail: "0 GPU nodes registered".into(),
                    hint: Some("Start nebula-node on GPU hosts.".into()),
                });
            } else if !stale.is_empty() {
                checks.push(DoctorCheck {
                    check: "nodes.heartbeats".into(),
                    status: "warn",
                    detail: format!("stale heartbeats (>30s) on nodes: {:?}", stale),
                    hint: Some("Inspect nebula-node logs and lease keepalive.".into()),
                });
            } else {
                checks.push(DoctorCheck {
                    check: "nodes.heartbeats".into(),
                    status: "pass",
                    detail: format!("{} node(s) reporting fresh heartbeats", nodes.len()),
                    hint: None,
                });
            }
        }

        // 5. Endpoint health
        if let Ok(eps) = load_endpoints_with_stats(store).await {
            let bad: Vec<String> = eps
                .iter()
                .filter(|e| matches!(e.status, EndpointStatus::Unhealthy | EndpointStatus::Failed))
                .map(|e| format!("{}/{} ({:?})", e.model_uid, e.replica_id, e.status))
                .collect();
            if !bad.is_empty() {
                checks.push(DoctorCheck {
                    check: "endpoints.health".into(),
                    status: "fail",
                    detail: format!("unhealthy/failed endpoints: {}", bad.join(", ")),
                    hint: Some(
                        "Run `nebula endpoint list --json` and inspect status_detail.".into(),
                    ),
                });
            } else {
                checks.push(DoctorCheck {
                    check: "endpoints.health".into(),
                    status: "pass",
                    detail: format!("{} endpoint(s), none unhealthy/failed", eps.len()),
                    hint: None,
                });
            }
        }
    }

    // 6. Router & Gateway HTTP health probes
    for (name, base) in [("router", router_url), ("gateway", gateway_url)] {
        let h = probe_http(
            client,
            name,
            &format!("{}/healthz", base.trim_end_matches('/')),
        )
        .await;
        checks.push(DoctorCheck {
            check: format!("{name}.healthz"),
            status: if h.healthy { "pass" } else { "warn" },
            detail: if h.healthy {
                format!("{} OK", h.url)
            } else {
                format!("{} unreachable ({})", h.url, h.detail.unwrap_or_default())
            },
            hint: if h.healthy {
                None
            } else {
                Some(format!(
                    "Pass --{name}-url if running on a non-default address."
                ))
            },
        });
    }

    let has_fail = checks.iter().any(|c| c.status == "fail");
    if output == OutputFormat::Json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "healthy": !has_fail,
                "checks": checks,
            }))?
        );
    } else {
        println!("\n=== Nebula Cluster Doctor ===\n");
        for c in &checks {
            let badge = match c.status {
                "pass" => "[PASS]",
                "warn" => "[WARN]",
                _ => "[FAIL]",
            };
            println!("{badge} {:<22} {}", c.check, c.detail);
            if let Some(h) = &c.hint {
                println!("       hint: {h}");
            }
        }
        println!();
    }

    if has_fail {
        std::process::exit(2);
    }
    Ok(())
}

async fn run_metrics(
    gateway_url: &str,
    router_url: &str,
    client: &Client,
    component: &str,
    filter: Option<&str>,
    output: OutputFormat,
) -> Result<()> {
    let targets: Vec<(&str, String)> = match component {
        "gateway" => vec![(
            "gateway",
            format!("{}/metrics", gateway_url.trim_end_matches('/')),
        )],
        "router" => vec![(
            "router",
            format!("{}/metrics", router_url.trim_end_matches('/')),
        )],
        "all" => vec![
            (
                "gateway",
                format!("{}/metrics", gateway_url.trim_end_matches('/')),
            ),
            (
                "router",
                format!("{}/metrics", router_url.trim_end_matches('/')),
            ),
        ],
        other => anyhow::bail!("unknown --component '{other}'; expected gateway, router, or all"),
    };

    let mut all_metrics = Vec::new();
    for (name, url) in targets {
        match client
            .get(&url)
            .timeout(Duration::from_secs(5))
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => {
                let text = resp.text().await?;
                all_metrics.extend(parse_prometheus_text(name, &text, filter));
            }
            Ok(resp) => {
                eprintln!(
                    "WARN: {name} metrics returned HTTP {} ({url})",
                    resp.status()
                );
            }
            Err(e) => {
                eprintln!("WARN: failed to scrape {name} metrics ({url}): {e}");
            }
        }
    }

    if output == OutputFormat::Json {
        println!("{}", serde_json::to_string_pretty(&all_metrics)?);
        return Ok(());
    }

    println!("\n=== Nebula Metrics ({} samples) ===\n", all_metrics.len());
    println!(
        "{:<10} {:<45} {:<16} Labels",
        "Component", "Metric", "Value"
    );
    println!("{:-<96}", "");
    for m in &all_metrics {
        println!(
            "{:<10} {:<45} {:<16} {}",
            m.component, m.name, m.value, m.labels
        );
    }
    println!();
    Ok(())
}

async fn run_watch(
    meta_endpoints: &[String],
    prefix: &str,
    limit: Option<usize>,
    output: OutputFormat,
) -> Result<()> {
    let store = MetaStoreHandle::connect(meta_endpoints).await?;
    let (_snap, snap_rev) = store.list_prefix_snapshot(prefix).await?;
    let mut stream = store.watch_prefix(prefix, Some(snap_rev)).await?;

    if output == OutputFormat::Table {
        eprintln!(
            "Watching prefix '{}' from revision {} (Ctrl-C to stop)...",
            prefix, snap_rev
        );
    }

    let mut seen = 0usize;
    while let Some(ev) = stream.next().await {
        let kind = if ev.value.is_some() { "put" } else { "delete" };
        if output == OutputFormat::Json {
            let val = ev.value.as_ref().map(|b| {
                serde_json::from_slice::<serde_json::Value>(b).unwrap_or_else(|_| {
                    serde_json::Value::String(String::from_utf8_lossy(b).into())
                })
            });
            println!(
                "{}",
                serde_json::to_string(&serde_json::json!({
                    "event": kind,
                    "key": ev.key,
                    "revision": ev.revision,
                    "value": val,
                }))?
            );
        } else {
            let preview = ev
                .value
                .as_ref()
                .map(|b| {
                    let s = String::from_utf8_lossy(b);
                    if s.len() > 120 {
                        format!("{}...", &s[..120])
                    } else {
                        s.to_string()
                    }
                })
                .unwrap_or_default();
            println!(
                "[rev={}] {:<6} {} {}",
                ev.revision,
                kind.to_uppercase(),
                ev.key,
                preview
            );
        }

        seen += 1;
        if let Some(max) = limit {
            if seen >= max {
                break;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_prometheus_text_with_and_without_filter() {
        let sample = r#"
# HELP nebula_router_requests_total Total routed requests
# TYPE nebula_router_requests_total counter
nebula_router_requests_total{model="qwen",status="200"} 42
nebula_router_kv_prefix_hit_ratio{model="qwen"} 0.875
nebula_gateway_inflight 3
"#;
        let all = parse_prometheus_text("router", sample, None);
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].name, "nebula_router_requests_total");
        assert_eq!(all[0].value, 42.0);
        assert_eq!(all[1].value, 0.875);

        let kv_only = parse_prometheus_text("router", sample, Some("kv"));
        assert_eq!(kv_only.len(), 1);
        assert_eq!(kv_only[0].name, "nebula_router_kv_prefix_hit_ratio");
    }
}
