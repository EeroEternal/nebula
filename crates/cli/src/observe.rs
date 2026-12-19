use std::collections::BTreeMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use common::EndpointStatus;
use meta::{MetaStore, MetaStoreHandle, SCHEDULER_ELECTION_KEY};
use reqwest::Client;
use serde::Serialize;
use tokio_stream::StreamExt;

use crate::args::{ObserveCommand, OutputFormat};
use crate::error::{CliError, CliResult};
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

/// Compute a quantile (e.g. `q = 0.95`) from cumulative Prometheus histogram buckets `(le, count)`.
pub fn histogram_quantile(buckets: &[(f64, f64)], q: f64) -> Option<f64> {
    if buckets.is_empty() {
        return None;
    }
    let mut sorted = buckets.to_vec();
    sorted.sort_by(|a, b| a.0.total_cmp(&b.0));
    let total = sorted.last()?.1;
    if total <= 0.0 {
        return None;
    }
    let rank = q * total;
    let mut prev_le = 0.0;
    let mut prev_count = 0.0;
    for (le, count) in sorted {
        if count >= rank {
            if le.is_infinite() {
                return Some(prev_le);
            }
            let delta = count - prev_count;
            if delta <= 0.0 {
                return Some(le);
            }
            return Some(prev_le + (le - prev_le) * ((rank - prev_count) / delta));
        }
        prev_le = le;
        prev_count = count;
    }
    None
}

fn extract_label(labels: &str, key: &str) -> Option<String> {
    let needle = format!("{key}=\"");
    let start = labels.find(&needle)? + needle.len();
    let rest = &labels[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

#[allow(clippy::too_many_arguments)]
pub async fn run_observe_command(
    subcommand: ObserveCommand,
    meta_endpoints: &[String],
    gateway_url: &str,
    router_url: &str,
    scheduler_url: &str,
    observe_url: &str,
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
        ObserveCommand::Kv => run_kv_observe(meta_endpoints, router_url, client, output).await,
        ObserveCommand::Latency { component } => {
            run_latency_observe(gateway_url, router_url, client, &component, output).await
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
        ObserveCommand::Traces {
            trace_id,
            model,
            limit,
        } => {
            run_traces_observe(
                observe_url,
                client,
                trace_id.as_deref(),
                model.as_deref(),
                limit,
                output,
            )
            .await
        }
        ObserveCommand::ShadowShapes { file } => run_shadow_shapes_observe(&file, output),
    }
}

fn run_shadow_shapes_observe(file: &std::path::Path, output: OutputFormat) -> CliResult {
    let raw = std::fs::read_to_string(file)?;
    let mut samples = Vec::new();
    for (idx, line) in raw.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let sample: common::ShadowShapeSample = serde_json::from_str(trimmed).map_err(|e| {
            crate::error::CliError::general(format!(
                "invalid shadow shape JSON on line {}: {e}",
                idx + 1
            ))
        })?;
        samples.push(sample);
    }
    let summary = common::summarize_shadow_shapes(&samples);
    if output == OutputFormat::Json {
        println!("{}", serde_json::to_string_pretty(&summary)?);
    } else {
        println!(
            "Shadow Shape Summary ({}): {} sample(s)",
            file.display(),
            summary.sample_count
        );
        println!(
            "  Input tokens:  p50={}  p90={}  p95={}",
            summary.input_len_p50, summary.input_len_p90, summary.input_len_p95
        );
        println!(
            "  Output tokens: p50={}  p95={}",
            summary.output_len_p50, summary.output_len_p95
        );
        println!(
            "  Concurrency:   p50={}  p95={}",
            summary.concurrency_p50, summary.concurrency_p95
        );
        println!(
            "  Prefix hit p50: {:.1}%",
            summary.cache_hit_ratio_p50 * 100.0
        );
    }
    Ok(())
}

async fn run_traces_observe(
    observe_url: &str,
    client: &Client,
    trace_id: Option<&str>,
    model: Option<&str>,
    limit: usize,
    output: OutputFormat,
) -> CliResult {
    let base = observe_url.trim_end_matches('/');
    let url = match trace_id {
        Some(tid) => format!("{base}/api/public/traces/{tid}"),
        None => format!("{base}/api/public/traces"),
    };
    let mut req = client.get(&url).timeout(Duration::from_secs(5));
    if trace_id.is_none() {
        let mut q: Vec<(&str, String)> = vec![("limit", limit.to_string())];
        if let Some(m) = model {
            q.push(("name", m.to_string()));
        }
        req = req.query(&q);
    }
    if let Ok(tok) = std::env::var("OBSERVE_TOKEN") {
        if !tok.trim().is_empty() {
            req = req.bearer_auth(tok);
        }
    }
    let resp = crate::error::ensure_success(req.send().await?).await?;
    let val: serde_json::Value = resp.json().await?;
    if output == OutputFormat::Json {
        println!("{}", serde_json::to_string_pretty(&val)?);
    } else {
        println!("\n=== Nebula Traces ({base}) ===\n");
        println!("{}", serde_json::to_string_pretty(&val)?);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub async fn run_top_command(
    meta_endpoints: &[String],
    gateway_url: &str,
    router_url: &str,
    scheduler_url: &str,
    client: &Client,
    interval_secs: u64,
    once: bool,
    output: OutputFormat,
) -> CliResult {
    let interval = Duration::from_secs(interval_secs.max(1));
    loop {
        if !once && output == OutputFormat::Table {
            print!("\x1B[2J\x1B[1;1H");
        }
        run_overview(
            meta_endpoints,
            gateway_url,
            router_url,
            scheduler_url,
            client,
            false,
            output,
        )
        .await?;
        if once {
            return Ok(());
        }
        tokio::select! {
            _ = tokio::signal::ctrl_c() => return Ok(()),
            _ = tokio::time::sleep(interval) => {}
        }
    }
}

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
    let sched_health = probe_http(
        client,
        "scheduler",
        &format!("{}/healthz", scheduler_url.trim_end_matches('/')),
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
        components: vec![gw_health, router_health, sched_health],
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

    if let Some(eps) = &overview.endpoints {
        if !eps.is_empty() {
            println!("\n[Active Endpoints]");
            println!(
                "  {:<20} {:<4} {:<10} {:<16} {:<10} {:<8} {:<8}",
                "Model UID", "Rep", "Status", "Node", "Run/Wait", "KV%", "Hit%"
            );
            for e in eps {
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
                    "  {:<20} {:<4} {:<10} {:<16} {:<10} {:<8} {:<8}",
                    e.model_uid,
                    e.replica_id,
                    format!("{:?}", e.status),
                    e.node_id,
                    rw,
                    kv,
                    hit
                );
            }
        }
    }
    println!();
    Ok(())
}

async fn run_kv_observe(
    meta_endpoints: &[String],
    router_url: &str,
    client: &Client,
    output: OutputFormat,
) -> CliResult {
    let url = format!("{}/metrics", router_url.trim_end_matches('/'));
    let resp = client
        .get(&url)
        .timeout(Duration::from_secs(5))
        .send()
        .await?;
    let resp = crate::error::ensure_success(resp).await?;
    let text = resp.text().await?;
    let samples = parse_prometheus_text("router", &text, None);

    let sum_metric = |name: &str| -> f64 {
        samples
            .iter()
            .filter(|m| m.name == name)
            .map(|m| m.value)
            .sum()
    };

    let saved_tokens = sum_metric("nebula_router_saved_prefill_tokens_total");
    let routed_tokens = sum_metric("nebula_router_routed_prompt_tokens_total");
    let token_savings_pct = if routed_tokens > 0.0 {
        (saved_tokens / routed_tokens) * 100.0
    } else {
        0.0
    };
    let prefix_lookups = sum_metric("nebula_router_prefix_lookup_total");
    let prefix_hits = sum_metric("nebula_router_prefix_hit_total");
    let prefix_hit_pct = if prefix_lookups > 0.0 {
        (prefix_hits / prefix_lookups) * 100.0
    } else {
        0.0
    };

    let endpoints = match MetaStoreHandle::connect(meta_endpoints).await {
        Ok(store) => load_endpoints_with_stats(&store).await.unwrap_or_default(),
        Err(_) => Vec::new(),
    };

    let report = serde_json::json!({
        "router_url": router_url,
        "kv_prefix": {
            "prefix_lookups": prefix_lookups,
            "prefix_hits": prefix_hits,
            "prefix_hit_pct": prefix_hit_pct,
            "saved_prefill_tokens": saved_tokens,
            "routed_prompt_tokens": routed_tokens,
            "token_savings_pct": token_savings_pct,
            "index_entries": sum_metric("nebula_router_prefix_index_entries"),
            "session_spillover": sum_metric("nebula_router_session_affinity_spillover_total"),
        },
        "pd_split": {
            "lookups": sum_metric("nebula_router_pd_lookup_total"),
            "warm_lookups": sum_metric("nebula_router_pd_lookup_warm_total"),
            "decode_local_hits": sum_metric("nebula_router_pd_decode_local_hit_total"),
            "short_bypass": sum_metric("nebula_router_pd_short_bypass_total"),
            "prefill_spillover": sum_metric("nebula_router_stage_prefill_spillover_total"),
        },
        "tool_pause": {
            "marked": sum_metric("nebula_router_tool_pause_marked_total"),
            "continuation_hits": sum_metric("nebula_router_tool_continuation_hit_total"),
            "pinned_tokens": sum_metric("nebula_router_tool_pause_pinned_tokens_total"),
        },
        "resilience": {
            "circuit_skipped": sum_metric("nebula_router_route_circuit_skipped_total"),
            "circuit_open": sum_metric("nebula_router_circuit_open_total"),
            "stale_stats_dropped": sum_metric("nebula_router_route_stale_stats_dropped_total"),
        },
        "replicas": endpoints.iter().map(|e| serde_json::json!({
            "model_uid": e.model_uid,
            "replica_id": e.replica_id,
            "kv_cache_usage": e.kv_cache_usage,
            "prefix_cache_hit_rate": e.prefix_cache_hit_rate,
        })).collect::<Vec<_>>(),
    });

    if output == OutputFormat::Json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }

    println!("\n=== Nebula KV & Routing Telemetry ===\n");
    println!(
        "Prefix Cache:  hits={:.0}/{:.0} ({:.1}%) | saved_prefill_tokens={:.0}/{:.0} ({:.1}%)",
        prefix_hits, prefix_lookups, prefix_hit_pct, saved_tokens, routed_tokens, token_savings_pct
    );
    println!(
        "PD-Split:      warm={:.0}/{:.0} | decode_local_hit={:.0} | short_bypass={:.0} | spillover={:.0}",
        report["pd_split"]["warm_lookups"].as_f64().unwrap_or(0.0),
        report["pd_split"]["lookups"].as_f64().unwrap_or(0.0),
        report["pd_split"]["decode_local_hits"].as_f64().unwrap_or(0.0),
        report["pd_split"]["short_bypass"].as_f64().unwrap_or(0.0),
        report["pd_split"]["prefill_spillover"].as_f64().unwrap_or(0.0),
    );
    println!(
        "Tool-Pause:    marked={:.0} | continuation_hits={:.0} | pinned_tokens={:.0}",
        report["tool_pause"]["marked"].as_f64().unwrap_or(0.0),
        report["tool_pause"]["continuation_hits"]
            .as_f64()
            .unwrap_or(0.0),
        report["tool_pause"]["pinned_tokens"]
            .as_f64()
            .unwrap_or(0.0),
    );
    println!(
        "Resilience:    circuit_open={:.0} | circuit_skipped={:.0} | stale_stats_dropped={:.0}\n",
        report["resilience"]["circuit_open"].as_f64().unwrap_or(0.0),
        report["resilience"]["circuit_skipped"]
            .as_f64()
            .unwrap_or(0.0),
        report["resilience"]["stale_stats_dropped"]
            .as_f64()
            .unwrap_or(0.0),
    );
    Ok(())
}

async fn run_latency_observe(
    gateway_url: &str,
    router_url: &str,
    client: &Client,
    component: &str,
    output: OutputFormat,
) -> CliResult {
    let base = match component {
        "router" => router_url,
        "gateway" => gateway_url,
        other => {
            return Err(CliError::general(format!(
                "invalid --component '{other}': expected router or gateway"
            )))
        }
    };
    let url = format!("{}/metrics", base.trim_end_matches('/'));
    let resp = client
        .get(&url)
        .timeout(Duration::from_secs(5))
        .send()
        .await?;
    let resp = crate::error::ensure_success(resp).await?;
    let text = resp.text().await?;
    let samples = parse_prometheus_text(component, &text, Some("_seconds_bucket"));

    // Group by (model_uid, metric_name) -> Vec<(le, count)>
    let mut grouped: BTreeMap<(String, String), Vec<(f64, f64)>> = BTreeMap::new();
    for s in samples {
        let Some(le_str) = extract_label(&s.labels, "le") else {
            continue;
        };
        let le = if le_str == "+Inf" {
            f64::INFINITY
        } else if let Ok(v) = le_str.parse::<f64>() {
            v
        } else {
            continue;
        };
        let model = extract_label(&s.labels, "model_uid").unwrap_or_else(|| "all".into());
        grouped
            .entry((model, s.name))
            .or_default()
            .push((le, s.value));
    }

    let mut rows = Vec::new();
    for ((model, metric), buckets) in grouped {
        let p50 = histogram_quantile(&buckets, 0.50);
        let p95 = histogram_quantile(&buckets, 0.95);
        let p99 = histogram_quantile(&buckets, 0.99);
        rows.push(serde_json::json!({
            "model_uid": model,
            "metric": metric.trim_end_matches("_bucket"),
            "p50_ms": p50.map(|v| v * 1000.0),
            "p95_ms": p95.map(|v| v * 1000.0),
            "p99_ms": p99.map(|v| v * 1000.0),
        }));
    }

    if output == OutputFormat::Json {
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }

    println!("\n=== Nebula Latency Quantiles ({component}) ===\n");
    if rows.is_empty() {
        println!("No histogram samples recorded yet.");
        return Ok(());
    }
    println!(
        "{:<22} {:<32} {:<10} {:<10} {:<10}",
        "Model", "Metric", "p50 (ms)", "p95 (ms)", "p99 (ms)"
    );
    println!("{:-<88}", "");
    for r in &rows {
        let fmt_ms = |v: &serde_json::Value| {
            v.as_f64()
                .map(|x| format!("{x:.1}"))
                .unwrap_or_else(|| "-".into())
        };
        println!(
            "{:<22} {:<32} {:<10} {:<10} {:<10}",
            r["model_uid"].as_str().unwrap_or(""),
            r["metric"].as_str().unwrap_or(""),
            fmt_ms(&r["p50_ms"]),
            fmt_ms(&r["p95_ms"]),
            fmt_ms(&r["p99_ms"]),
        );
    }
    println!();
    Ok(())
}

async fn run_doctor(
    meta_endpoints: &[String],
    gateway_url: &str,
    router_url: &str,
    scheduler_url: &str,
    client: &Client,
    meta_only: bool,
    output: OutputFormat,
) -> CliResult {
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
                    hint: Some("Verify NEBULA_META_ENDPOINT and metad/MetaStore health.".into()),
                });
                None
            }
        },
        Err(e) => {
            checks.push(DoctorCheck {
                check: "meta.connectivity".into(),
                status: "fail",
                detail: format!("cannot connect to {:?}: {e}", meta_endpoints),
                hint: Some("Start `metad` or pass --meta-endpoint nebula://host:2380.".into()),
            });
            None
        }
    };

    // 2. Raft quorum check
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
                            hint: Some("Check scheduler process and clock sync.".into()),
                        });
                    }
                }
            }
            _ => checks.push(DoctorCheck {
                check: "scheduler.leader".into(),
                status: "warn",
                detail: "no scheduler leader key found".into(),
                hint: Some("Ensure at least one scheduler instance is running.".into()),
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
                    hint: Some("Start `node` daemon on GPU hosts.".into()),
                });
            } else if !stale.is_empty() {
                checks.push(DoctorCheck {
                    check: "nodes.heartbeats".into(),
                    status: "warn",
                    detail: format!("stale heartbeats (>30s) on nodes: {:?}", stale),
                    hint: Some("Inspect node logs and lease keepalive.".into()),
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

    // 6. Scheduler, Router & Gateway HTTP health probes + Gateway quota freshness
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
                hint: if h.healthy {
                    None
                } else {
                    Some(format!(
                        "Pass --{name}-url if running on a non-default address, or --meta-only."
                    ))
                },
            });
        }

        // Check Gateway quota view freshness if Gateway metrics are reachable.
        if let Ok(resp) = client
            .get(format!("{}/metrics", gateway_url.trim_end_matches('/')))
            .timeout(Duration::from_secs(2))
            .send()
            .await
        {
            if resp.status().is_success() {
                if let Ok(text) = resp.text().await {
                    let samples = parse_prometheus_text("gateway", &text, Some("quota_view_fresh"));
                    if let Some(m) = samples.first() {
                        if m.value == 0.0 {
                            checks.push(DoctorCheck {
                                check: "gateway.quota_view".into(),
                                status: "fail",
                                detail: "nebula_gateway_quota_view_fresh == 0 (cluster quota view stale)".into(),
                                hint: Some("Inspect gateway membership leases under /gateways/.".into()),
                            });
                        } else {
                            checks.push(DoctorCheck {
                                check: "gateway.quota_view".into(),
                                status: "pass",
                                detail: "cluster quota membership view is fresh".into(),
                                hint: None,
                            });
                        }
                    }
                }
            }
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
            if let Some(h) = &c.hint {
                println!("       hint: {h}");
            }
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
            Ok(resp) => {
                errors.push(format!("{name} ({url}): HTTP {}", resp.status()));
            }
            Err(e) => {
                errors.push(format!("{name} ({url}): {e}"));
            }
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
    println!(
        "{:<14} {:<45} {:<16} Labels",
        "Component", "Metric", "Value"
    );
    println!("{:-<100}", "");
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
nebula_router_requests_total{model_uid="qwen",status="200"} 42
nebula_router_prefix_hit_total{model_uid="qwen"} 35
nebula_gateway_requests_inflight 3
"#;
        let all = parse_prometheus_text("router", sample, None);
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].name, "nebula_router_requests_total");
        assert_eq!(all[0].value, 42.0);

        let prefix_only = parse_prometheus_text("router", sample, Some("prefix_hit"));
        assert_eq!(prefix_only.len(), 1);
        assert_eq!(prefix_only[0].name, "nebula_router_prefix_hit_total");
    }

    #[test]
    fn computes_histogram_quantiles_accurately() {
        let buckets = vec![
            (0.05, 10.0),
            (0.10, 50.0),
            (0.25, 90.0),
            (0.50, 98.0),
            (f64::INFINITY, 100.0),
        ];
        let p50 = histogram_quantile(&buckets, 0.50).unwrap();
        assert!((p50 - 0.10).abs() < 1e-6);
        let p95 = histogram_quantile(&buckets, 0.95).unwrap();
        assert!(p95 > 0.25 && p95 < 0.50);
    }
}
