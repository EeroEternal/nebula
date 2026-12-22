use std::time::{Duration, SystemTime, UNIX_EPOCH};

use common::EndpointStatus;
use meta::{MetaStore, MetaStoreHandle, SCHEDULER_ELECTION_KEY};
use reqwest::Client;
use serde::Serialize;
use tokio_stream::StreamExt;

use crate::args::{ObserveCommand, OutputFormat};
use crate::error::{CliError, CliResult};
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
    pub status: &'static str,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ClusterOverview {
    pub meta_endpoints: Vec<String>,
    pub components: Vec<ComponentHealth>,
    pub scheduler_leader: Option<serde_json::Value>,
    pub node_count: usize,
    pub total_gpus: usize,
    pub total_vram_mb: u64,
    pub used_vram_mb: u64,
    pub deployment_count: usize,
    pub endpoint_summary: EndpointSummary,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub endpoints: Option<Vec<EndpointView>>,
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

pub async fn probe_http(client: &Client, name: &str, url: &str) -> ComponentHealth {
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

pub fn parse_prometheus_text(
    component: &str,
    text: &str,
    filter: Option<&str>,
) -> Vec<ParsedMetric> {
    let mut out = Vec::new();
    let filter_lc = filter.map(|f| f.to_ascii_lowercase());
    for line in text.lines() {
        let line = line.trim();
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
        let (name, labels) = if let Some(b) = lhs.find('{') {
            let end = lhs.rfind('}').unwrap_or(lhs.len());
            (&lhs[..b], &lhs[b + 1..end])
        } else {
            (lhs, "")
        };
        if let Some(ref flt) = filter_lc {
            if !name.to_ascii_lowercase().contains(flt)
                && !labels.to_ascii_lowercase().contains(flt)
            {
                continue;
            }
        }
        out.push(ParsedMetric {
            component: component.to_string(),
            name: name.to_string(),
            labels: labels.to_string(),
            value,
        });
    }
    out
}

#[allow(clippy::too_many_arguments)]
pub async fn run_observe_command(
    subcommand: ObserveCommand,
    meta_endpoints: &[String],
    gateway_url: &str,
    router_url: &str,
    scheduler_url: &str,
    client: &Client,
    output: OutputFormat,
) -> CliResult {
    match subcommand {
        ObserveCommand::Overview { summary } => {
            run_overview(
                meta_endpoints,
                gateway_url,
                router_url,
                scheduler_url,
                client,
                summary,
                output,
            )
            .await
        }
        ObserveCommand::Doctor { meta_only } => {
            run_doctor(
                meta_endpoints,
                gateway_url,
                router_url,
                scheduler_url,
                client,
                meta_only,
                output,
            )
            .await
        }
        ObserveCommand::Metrics { component, filter } => {
            run_metrics(
                meta_endpoints,
                gateway_url,
                router_url,
                scheduler_url,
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

#[allow(clippy::too_many_arguments)]
async fn run_overview(
    meta_endpoints: &[String],
    gateway_url: &str,
    router_url: &str,
    scheduler_url: &str,
    client: &Client,
    summary_only: bool,
    output: OutputFormat,
) -> CliResult {
    let store = MetaStoreHandle::connect(meta_endpoints).await?;
    let nodes = load_nodes(&store).await?;
    let endpoints = load_endpoints_with_stats(&store).await?;
    let deployments = store.list_prefix("/deployments/").await?;
    let scheduler_leader = store
        .get(SCHEDULER_ELECTION_KEY)
        .await?
        .and_then(|(v, _)| serde_json::from_slice::<serde_json::Value>(&v).ok());

    let components = vec![
        probe_http(
            client,
            "gateway",
            &format!("{}/healthz", gateway_url.trim_end_matches('/')),
        )
        .await,
        probe_http(
            client,
            "router",
            &format!("{}/healthz", router_url.trim_end_matches('/')),
        )
        .await,
        probe_http(
            client,
            "scheduler",
            &format!("{}/healthz", scheduler_url.trim_end_matches('/')),
        )
        .await,
    ];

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

    let overview = ClusterOverview {
        meta_endpoints: meta_endpoints.to_vec(),
        components,
        scheduler_leader,
        node_count: nodes.len(),
        total_gpus,
        total_vram_mb,
        used_vram_mb,
        deployment_count: deployments.len(),
        endpoint_summary: ep_sum,
        endpoints: if summary_only { None } else { Some(endpoints) },
    };

    if output == OutputFormat::Json {
        println!("{}", serde_json::to_string_pretty(&overview)?);
        return Ok(());
    }

    println!("\n=== Nebula v3 Cluster Overview ===\n");
    println!("Meta Endpoints: {:?}", overview.meta_endpoints);
    println!(
        "Nodes: {} | GPUs: {} | VRAM: {}/{} MB | Deployments: {}",
        overview.node_count,
        overview.total_gpus,
        overview.used_vram_mb,
        overview.total_vram_mb,
        overview.deployment_count
    );
    println!(
        "Endpoints: total={} ready={} starting={} unhealthy={} draining={} failed={}",
        overview.endpoint_summary.total,
        overview.endpoint_summary.ready,
        overview.endpoint_summary.starting,
        overview.endpoint_summary.unhealthy,
        overview.endpoint_summary.draining,
        overview.endpoint_summary.failed
    );
    for c in &overview.components {
        println!(
            "  {:<12} {} ({})",
            c.name,
            if c.healthy { "OK" } else { "DOWN" },
            c.url
        );
    }
    println!();
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn run_doctor(
    meta_endpoints: &[String],
    gateway_url: &str,
    router_url: &str,
    scheduler_url: &str,
    client: &Client,
    meta_only: bool,
    output: OutputFormat,
) -> CliResult {
    let mut checks: Vec<DoctorCheck> = Vec::new();

    let store = match MetaStoreHandle::connect(meta_endpoints).await {
        Ok(s) => match s.list_prefix_snapshot("/").await {
            Ok((items, rev)) => {
                checks.push(DoctorCheck {
                    check: "meta.connectivity".into(),
                    status: "pass",
                    detail: format!(
                        "connected to {:?} ({} keys, rev={})",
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
                    hint: Some("Verify NEBULA_META_ENDPOINT and metad health.".into()),
                });
                None
            }
        },
        Err(e) => {
            checks.push(DoctorCheck {
                check: "meta.connectivity".into(),
                status: "fail",
                detail: format!("cannot connect to {:?}: {e}", meta_endpoints),
                hint: Some("Start `nebula serve meta` or pass --meta-endpoint.".into()),
            });
            None
        }
    };

    if let Some(store) = &store {
        match store.get(SCHEDULER_ELECTION_KEY).await {
            Ok(Some((bytes, _))) => {
                if let Ok(rec) = serde_json::from_slice::<serde_json::Value>(&bytes) {
                    let holder = rec["holder_id"].as_str().unwrap_or("unknown");
                    let exp = rec["expires_at_ms"].as_u64().unwrap_or(0);
                    checks.push(DoctorCheck {
                        check: "scheduler.leader".into(),
                        status: if exp > now_ms() { "pass" } else { "warn" },
                        detail: format!("leader '{holder}'"),
                        hint: None,
                    });
                }
            }
            _ => checks.push(DoctorCheck {
                check: "scheduler.leader".into(),
                status: "warn",
                detail: "no scheduler leader key found".into(),
                hint: Some("Ensure at least one scheduler instance is running.".into()),
            }),
        }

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
                    detail: "0 GPU/NPU nodes registered".into(),
                    hint: Some("Start `nebula serve node` on accelerator hosts.".into()),
                });
            } else if !stale.is_empty() {
                checks.push(DoctorCheck {
                    check: "nodes.heartbeats".into(),
                    status: "warn",
                    detail: format!("stale heartbeats (>30s) on nodes: {:?}", stale),
                    hint: None,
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
                    hint: Some("Run `nebula endpoint list --json`.".into()),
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

    if !meta_only {
        for (name, base) in [
            ("scheduler", scheduler_url),
            ("router", router_url),
            ("gateway", gateway_url),
        ] {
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
                hint: None,
            });
        }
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
        }
        println!();
    }

    if has_fail {
        return Err(CliError::unhealthy(
            "doctor reported one or more FAIL checks",
            None,
        ));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn run_metrics(
    meta_endpoints: &[String],
    gateway_url: &str,
    router_url: &str,
    scheduler_url: &str,
    client: &Client,
    component: &str,
    filter: Option<&str>,
    output: OutputFormat,
) -> CliResult {
    let mut targets: Vec<(String, String)> = match component {
        "gateway" => vec![(
            "gateway".into(),
            format!("{}/metrics", gateway_url.trim_end_matches('/')),
        )],
        "router" => vec![(
            "router".into(),
            format!("{}/metrics", router_url.trim_end_matches('/')),
        )],
        "scheduler" => vec![(
            "scheduler".into(),
            format!("{}/metrics", scheduler_url.trim_end_matches('/')),
        )],
        "nodes" => Vec::new(),
        "all" => vec![
            (
                "gateway".into(),
                format!("{}/metrics", gateway_url.trim_end_matches('/')),
            ),
            (
                "router".into(),
                format!("{}/metrics", router_url.trim_end_matches('/')),
            ),
            (
                "scheduler".into(),
                format!("{}/metrics", scheduler_url.trim_end_matches('/')),
            ),
        ],
        other => {
            return Err(CliError::general(format!(
                "unknown --component '{other}'; expected gateway, router, scheduler, nodes, or all"
            )));
        }
    };

    if component == "nodes" || component == "all" {
        if let Ok(store) = MetaStoreHandle::connect(meta_endpoints).await {
            if let Ok(nodes) = load_nodes(&store).await {
                for n in nodes {
                    if let Some(api) = n.api_addr {
                        targets.push((
                            format!("node:{}", n.node_id),
                            format!("{}/metrics", api.trim_end_matches('/')),
                        ));
                    }
                }
            }
        }
    }

    let mut all_metrics = Vec::new();
    let mut succeeded = 0usize;
    let mut errors = Vec::new();
    for (name, url) in &targets {
        match client.get(url).timeout(Duration::from_secs(5)).send().await {
            Ok(resp) if resp.status().is_success() => {
                succeeded += 1;
                let text = resp.text().await?;
                all_metrics.extend(parse_prometheus_text(name, &text, filter));
            }
            Ok(resp) => errors.push(format!("{name} ({url}): HTTP {}", resp.status())),
            Err(e) => errors.push(format!("{name} ({url}): {e}")),
        }
    }

    if succeeded == 0 && !targets.is_empty() {
        return Err(CliError::general(format!(
            "all metrics scrape targets failed: {}",
            errors.join("; ")
        )));
    }

    if output == OutputFormat::Json {
        println!("{}", serde_json::to_string_pretty(&all_metrics)?);
        return Ok(());
    }

    for err in &errors {
        eprintln!("WARN: {err}");
    }
    println!("\n=== Nebula Metrics ({} samples) ===\n", all_metrics.len());
    for m in &all_metrics {
        println!(
            "{:<14} {:<45} {:<16} {}",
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
) -> CliResult {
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
            println!("[rev={}] {:<6} {}", ev.revision, kind, ev.key);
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
        let sample = "\
# HELP nebula_router_requests_total Total\n\
nebula_router_requests_total 42\n\
nebula_router_ttft_seconds_bucket{model_uid=\"qwen\",le=\"0.1\"} 10\n";
        let all = parse_prometheus_text("router", sample, None);
        assert_eq!(all.len(), 2);
        let filtered = parse_prometheus_text("router", sample, Some("ttft"));
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].value, 10.0);
    }
}
