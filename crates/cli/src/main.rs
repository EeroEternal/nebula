mod args;
mod bench_cmd;
mod chat;
mod client;
mod config;
mod context_cmd;
mod error;
mod meta_cmd;
mod node_cmd;
mod observe;
mod output;
mod serve_cmd;

use std::time::Duration;

use clap::{CommandFactory, Parser};
use common::{ClusterStatus, ModelLoadRequest};
use meta::{MetaStore, MetaStoreHandle};
use reqwest::Client;

use crate::args::{
    Args, CanaryCommand, ClusterCommand, Command, ModelCommand, OperationCommand, OutputFormat,
    PoolCommand, SloCommand,
};
use crate::client::auth;
use crate::config::build_config;
use crate::error::{ensure_success, CliError, CliResult};
use crate::node_cmd::{
    run_cache_command, run_capacity_command, run_disk_command, run_endpoint_command,
    run_model_get_direct, run_model_list_direct, run_node_command, wait_for_ready_replicas,
};
use crate::observe::{probe_http, run_observe_command, run_top_command};
use crate::output::print_cluster_status;

fn platform_url(gateway_url: &str, path: &str) -> String {
    format!("{}/platform/v1{}", gateway_url.trim_end_matches('/'), path)
}

fn with_idempotency(req: reqwest::RequestBuilder, key: Option<&str>) -> reqwest::RequestBuilder {
    match key {
        Some(k) if !k.trim().is_empty() => req.header("Idempotency-Key", k),
        _ => req,
    }
}

#[tokio::main]
async fn main() {
    let args = Args::parse();
    let output = args.effective_output();
    if let Err(err) = run(args, output).await {
        err.emit_and_exit(output);
    }
}

async fn run(mut args: Args, output: OutputFormat) -> CliResult {
    // Apply active saved context as fallback when defaults are still in effect.
    if let Some(ctx) = context_cmd::load_active_context() {
        if args.meta_endpoint == "nebula://127.0.0.1:2380" {
            if let Some(ep) = ctx.meta_endpoint {
                args.meta_endpoint = ep;
            }
        }
        if args.gateway_url == "http://127.0.0.1:8081" {
            if let Some(u) = ctx.gateway_url {
                args.gateway_url = u;
            }
        }
        if args.router_url == "http://127.0.0.1:8080" {
            if let Some(u) = ctx.router_url {
                args.router_url = u;
            }
        }
        if args.scheduler_url == "http://127.0.0.1:8082" {
            if let Some(u) = ctx.scheduler_url {
                args.scheduler_url = u;
            }
        }
        if args.observe_url == "http://127.0.0.1:8742" {
            if let Some(u) = ctx.observe_url {
                args.observe_url = u;
            }
        }
        if args.token.is_none() {
            args.token = ctx.token;
        }
    }

    let meta_endpoints = args.meta_endpoints();
    let client = Client::builder()
        .timeout(Duration::from_secs(args.request_timeout.max(1)))
        .build()?;
    let token = args.token;

    match args.command {
        Command::Serve { subcommand } => {
            serve_cmd::run_serve_command(subcommand).await?;
        }
        Command::Up {
            data_dir,
            meta_port,
            scheduler_port,
            gateway_port,
            auth_disabled,
        } => {
            serve_cmd::run_up_command(
                data_dir,
                meta_port,
                scheduler_port,
                gateway_port,
                auth_disabled,
            )
            .await?;
        }
        Command::Benchmark {
            model,
            prompt,
            requests,
            concurrency,
            max_tokens,
        } => {
            bench_cmd::run_benchmark(
                &client,
                &args.gateway_url,
                token.as_ref(),
                &model,
                &prompt,
                requests,
                concurrency,
                max_tokens,
                output,
            )
            .await?;
        }
        Command::Completions { shell } => {
            use std::io::Write;
            let mut cmd = Args::command();
            let mut buf = Vec::new();
            clap_complete::generate(shell, &mut cmd, "nebula", &mut buf);
            if let Err(e) = std::io::stdout().write_all(&buf) {
                if e.kind() != std::io::ErrorKind::BrokenPipe {
                    return Err(e.into());
                }
            }
        }
        Command::Context { subcommand } => {
            context_cmd::run_context_command(subcommand, output)?;
        }
        Command::Version => {
            let info = serde_json::json!({
                "name": "nebula",
                "version": env!("CARGO_PKG_VERSION"),
                "mode": "headless-cli",
            });
            if output == OutputFormat::Json {
                println!("{}", serde_json::to_string_pretty(&info)?);
            } else {
                println!("nebula {}", env!("CARGO_PKG_VERSION"));
            }
        }
        Command::Capabilities => {
            let meta_ok = match MetaStoreHandle::connect(&meta_endpoints).await {
                Ok(s) => s.list_prefix_snapshot("/").await.is_ok(),
                Err(_) => false,
            };
            let gw = probe_http(
                &client,
                "gateway",
                &format!("{}/healthz", args.gateway_url.trim_end_matches('/')),
            )
            .await;
            let router = probe_http(
                &client,
                "router",
                &format!("{}/healthz", args.router_url.trim_end_matches('/')),
            )
            .await;
            let sched = probe_http(
                &client,
                "scheduler",
                &format!("{}/healthz", args.scheduler_url.trim_end_matches('/')),
            )
            .await;
            let caps = serde_json::json!({
                "version": env!("CARGO_PKG_VERSION"),
                "output_formats": ["table", "json"],
                "exit_codes": { "0": "ok", "1": "error", "2": "unhealthy_or_slo_breach", "3": "not_found", "4": "conflict", "5": "wait_timeout" },
                "features": ["dry_run", "wait", "idempotency_key", "cas_expected_revision", "declarative_apply", "zero_bff"],
                "backends": {
                    "meta": { "endpoints": meta_endpoints, "reachable": meta_ok },
                    "gateway": gw,
                    "router": router,
                    "scheduler": sched,
                }
            });
            if output == OutputFormat::Json {
                println!("{}", serde_json::to_string_pretty(&caps)?);
            } else {
                println!("nebula {} (headless-cli)", env!("CARGO_PKG_VERSION"));
                println!(
                    "  meta:      {} ({:?})",
                    if meta_ok { "OK" } else { "DOWN" },
                    meta_endpoints
                );
                println!(
                    "  gateway:   {} ({})",
                    if gw.healthy { "OK" } else { "DOWN" },
                    gw.url
                );
                println!(
                    "  router:    {} ({})",
                    if router.healthy { "OK" } else { "DOWN" },
                    router.url
                );
                println!(
                    "  scheduler: {} ({})",
                    if sched.healthy { "OK" } else { "DOWN" },
                    sched.url
                );
            }
        }
        Command::Observe { subcommand } => {
            run_observe_command(
                subcommand,
                &meta_endpoints,
                &args.gateway_url,
                &args.router_url,
                &args.scheduler_url,
                &args.observe_url,
                &client,
                output,
            )
            .await?;
        }
        Command::Top { interval, once } => {
            run_top_command(
                &meta_endpoints,
                &args.gateway_url,
                &args.router_url,
                &args.scheduler_url,
                &client,
                interval,
                once,
                output,
            )
            .await?;
        }
        Command::Capacity => {
            run_capacity_command(&meta_endpoints, output).await?;
        }
        Command::Node { subcommand } => {
            run_node_command(subcommand, &meta_endpoints, output).await?;
        }
        Command::Endpoint { subcommand } => {
            run_endpoint_command(subcommand, &meta_endpoints, output).await?;
        }
        Command::Meta { subcommand } => {
            meta_cmd::run_meta_command(subcommand, &meta_endpoints, &client, output).await?;
        }
        Command::Apply {
            file,
            dry_run,
            wait,
            timeout,
            idempotency_key,
        } => {
            let raw = std::fs::read_to_string(&file)?;
            let req: ModelLoadRequest = serde_json::from_str(&raw)?;
            let url = platform_url(&args.gateway_url, "/models/load");
            if dry_run {
                let preview = serde_json::json!({
                    "dry_run": true,
                    "method": "POST",
                    "url": url,
                    "payload": req,
                });
                if output == OutputFormat::Json {
                    println!("{}", serde_json::to_string_pretty(&preview)?);
                } else {
                    println!(
                        "[DRY-RUN] Would apply manifest '{}' -> POST {} (uid='{}', replicas={})",
                        file.display(),
                        url,
                        req.model_uid,
                        req.replicas
                    );
                }
                return Ok(());
            }
            let resp = with_idempotency(
                auth(client.post(&url), token.as_ref()).json(&req),
                idempotency_key.as_deref(),
            )
            .send()
            .await?;
            let resp = ensure_success(resp).await?;
            let body: serde_json::Value = resp
                .json()
                .await
                .unwrap_or_else(|_| serde_json::json!({"ok": true}));
            let ready = if wait {
                Some(
                    wait_for_ready_replicas(&meta_endpoints, &req.model_uid, req.replicas, timeout)
                        .await?,
                )
            } else {
                None
            };
            if output == OutputFormat::Json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "ok": true,
                        "model_uid": req.model_uid,
                        "response": body,
                        "ready_replicas": ready,
                    }))?
                );
            } else {
                println!("✓ Applied '{}' (uid='{}')", file.display(), req.model_uid);
                if let Some(r) = ready {
                    println!("✓ Converged: {r}/{} replicas Ready", req.replicas);
                }
            }
        }
        Command::Cluster { subcommand } => match subcommand {
            ClusterCommand::Status => {
                let url = platform_url(&args.gateway_url, "/cluster/status");
                let resp =
                    ensure_success(auth(client.get(&url), token.as_ref()).send().await?).await?;
                let status: ClusterStatus = resp.json().await?;
                if output == OutputFormat::Json {
                    println!("{}", serde_json::to_string_pretty(&status)?);
                } else {
                    print_cluster_status(status);
                }
            }
        },
        Command::Model { subcommand } => match subcommand {
            ModelCommand::List => {
                run_model_list_direct(&meta_endpoints, output).await?;
            }
            ModelCommand::Get { model_uid } => {
                run_model_get_direct(&meta_endpoints, &model_uid, output).await?;
            }
            ModelCommand::Load {
                name,
                uid,
                replicas,
                required_vram_mb,
                tensor_parallel_size,
                gpu_memory_utilization,
                max_model_len,
                lora,
                dry_run,
                wait,
                timeout,
                idempotency_key,
            } => {
                let config = build_config(
                    tensor_parallel_size,
                    gpu_memory_utilization,
                    max_model_len,
                    required_vram_mb,
                    lora,
                );
                let req = ModelLoadRequest {
                    model_name: name,
                    model_uid: uid.clone(),
                    replicas,
                    min_replicas: None,
                    max_replicas: None,
                    config,
                    node_id: None,
                    gpu_index: None,
                    gpu_indices: None,
                    engine_type: None,
                    docker_image: None,
                    replica_specs: None,
                    callback_url: None,
                };
                let url = platform_url(&args.gateway_url, "/models/load");
                if dry_run {
                    let preview = serde_json::json!({
                        "dry_run": true,
                        "method": "POST",
                        "url": url,
                        "payload": req,
                    });
                    if output == OutputFormat::Json {
                        println!("{}", serde_json::to_string_pretty(&preview)?);
                    } else {
                        println!(
                            "[DRY-RUN] Would load model uid='{}' (replicas={}) via {}",
                            uid, replicas, url
                        );
                    }
                    return Ok(());
                }
                let resp = with_idempotency(
                    auth(client.post(&url), token.as_ref()).json(&req),
                    idempotency_key.as_deref(),
                )
                .send()
                .await?;
                let resp = ensure_success(resp).await?;
                let body: serde_json::Value = resp
                    .json()
                    .await
                    .unwrap_or_else(|_| serde_json::json!({"ok": true}));
                let ready = if wait {
                    Some(wait_for_ready_replicas(&meta_endpoints, &uid, replicas, timeout).await?)
                } else {
                    None
                };
                if output == OutputFormat::Json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "ok": true,
                            "model_uid": uid,
                            "response": body,
                            "ready_replicas": ready,
                        }))?
                    );
                } else {
                    println!("✓ Model '{}' load submitted (replicas={})", uid, replicas);
                    if let Some(r) = ready {
                        println!("✓ Converged: {r}/{replicas} replicas Ready");
                    }
                }
            }
            ModelCommand::Stop { model_uid, dry_run } => {
                let url = platform_url(&args.gateway_url, &format!("/models/{model_uid}/stop"));
                if dry_run {
                    let preview =
                        serde_json::json!({ "dry_run": true, "method": "POST", "url": url });
                    if output == OutputFormat::Json {
                        println!("{}", serde_json::to_string_pretty(&preview)?);
                    } else {
                        println!("[DRY-RUN] Would stop model '{}' via {}", model_uid, url);
                    }
                    return Ok(());
                }
                let resp =
                    ensure_success(auth(client.post(&url), token.as_ref()).send().await?).await?;
                let body: serde_json::Value = resp
                    .json()
                    .await
                    .unwrap_or_else(|_| serde_json::json!({"ok": true}));
                if output == OutputFormat::Json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "ok": true,
                            "model_uid": model_uid,
                            "response": body,
                        }))?
                    );
                } else {
                    println!("✓ Model '{}' stop requested", model_uid);
                }
            }
            ModelCommand::Scale {
                model_uid,
                replicas,
                dry_run,
                wait,
                timeout,
            } => {
                run_scale(
                    &client,
                    &args.gateway_url,
                    token.as_ref(),
                    &meta_endpoints,
                    &model_uid,
                    replicas,
                    dry_run,
                    wait,
                    timeout,
                    output,
                )
                .await?;
            }
        },
        Command::Scale {
            id,
            replicas,
            dry_run,
            wait,
            timeout,
        } => {
            run_scale(
                &client,
                &args.gateway_url,
                token.as_ref(),
                &meta_endpoints,
                &id,
                replicas,
                dry_run,
                wait,
                timeout,
                output,
            )
            .await?;
        }
        Command::Drain {
            model_uid,
            replica_id,
            node_id,
            dry_run,
        } => {
            let (url, body) = if let Some(nid) = node_id {
                (
                    platform_url(&args.gateway_url, &format!("/nodes/{nid}/drain")),
                    serde_json::json!({ "node_id": nid }),
                )
            } else {
                if model_uid.is_empty() {
                    return Err(CliError::general(
                        "either --model-uid or --node-id must be specified for drain",
                    ));
                }
                (
                    platform_url(&args.gateway_url, "/replicas/drain"),
                    serde_json::json!({ "model_uid": model_uid, "replica_id": replica_id }),
                )
            };
            if dry_run {
                let preview = serde_json::json!({
                    "dry_run": true,
                    "method": "POST",
                    "url": url,
                    "payload": body,
                });
                if output == OutputFormat::Json {
                    println!("{}", serde_json::to_string_pretty(&preview)?);
                } else {
                    println!("[DRY-RUN] Would drain via POST {} payload={}", url, body);
                }
                return Ok(());
            }
            let resp = ensure_success(
                auth(client.post(&url), token.as_ref())
                    .json(&body)
                    .send()
                    .await?,
            )
            .await?;
            let resp_body: serde_json::Value = resp
                .json()
                .await
                .unwrap_or_else(|_| serde_json::json!({"ok": true}));
            if output == OutputFormat::Json {
                println!("{}", serde_json::to_string_pretty(&resp_body)?);
            } else {
                println!("✓ Drain submitted: {}", resp_body);
            }
        }
        Command::Slo { subcommand } => match subcommand {
            SloCommand::Get { model_uid } => {
                let url = platform_url(&args.gateway_url, &format!("/models/{model_uid}/slo"));
                let resp =
                    ensure_success(auth(client.get(&url), token.as_ref()).send().await?).await?;
                let val: serde_json::Value = resp.json().await?;
                println!("{}", serde_json::to_string_pretty(&val)?);
            }
            SloCommand::Eval { model_uid } => {
                let url = platform_url(
                    &args.gateway_url,
                    &format!("/models/{model_uid}/slo/evaluation"),
                );
                let resp =
                    ensure_success(auth(client.get(&url), token.as_ref()).send().await?).await?;
                let val: serde_json::Value = resp.json().await?;
                let breached = val["status"]
                    .as_str()
                    .map(|s| {
                        s.eq_ignore_ascii_case("breached") || s.eq_ignore_ascii_case("violated")
                    })
                    .unwrap_or(false);
                if output == OutputFormat::Json {
                    println!("{}", serde_json::to_string_pretty(&val)?);
                } else {
                    println!(
                        "SLO [{}]: status={}",
                        model_uid,
                        val["status"].as_str().unwrap_or("unknown")
                    );
                    println!("{}", serde_json::to_string_pretty(&val)?);
                }
                if breached {
                    return Err(CliError::unhealthy(
                        format!("SLO breached for model '{model_uid}'"),
                        None,
                    ));
                }
            }
        },
        Command::Canary { subcommand } => match subcommand {
            CanaryCommand::List => {
                let url = platform_url(&args.gateway_url, "/canaries");
                let resp =
                    ensure_success(auth(client.get(&url), token.as_ref()).send().await?).await?;
                let val: serde_json::Value = resp.json().await?;
                println!("{}", serde_json::to_string_pretty(&val)?);
            }
            CanaryCommand::Get { canary_id } => {
                let url = platform_url(&args.gateway_url, &format!("/canaries/{canary_id}"));
                let resp =
                    ensure_success(auth(client.get(&url), token.as_ref()).send().await?).await?;
                let val: serde_json::Value = resp.json().await?;
                println!("{}", serde_json::to_string_pretty(&val)?);
            }
        },
        Command::Audit { limit } => {
            let url = platform_url(&args.gateway_url, &format!("/audit-logs?limit={limit}"));
            let resp = ensure_success(auth(client.get(&url), token.as_ref()).send().await?).await?;
            let val: serde_json::Value = resp.json().await?;
            println!("{}", serde_json::to_string_pretty(&val)?);
        }
        Command::Operation { subcommand } => match subcommand {
            OperationCommand::Get { operation_id } => {
                let url = platform_url(&args.gateway_url, &format!("/operations/{operation_id}"));
                let resp =
                    ensure_success(auth(client.get(&url), token.as_ref()).send().await?).await?;
                let val: serde_json::Value = resp.json().await?;
                println!("{}", serde_json::to_string_pretty(&val)?);
            }
            OperationCommand::Events { operation_id } => {
                let url = platform_url(
                    &args.gateway_url,
                    &format!("/operations/{operation_id}/events"),
                );
                let resp =
                    ensure_success(auth(client.get(&url), token.as_ref()).send().await?).await?;
                let val: serde_json::Value = resp.json().await?;
                println!("{}", serde_json::to_string_pretty(&val)?);
            }
        },
        Command::Cache { subcommand } => {
            run_cache_command(subcommand, &meta_endpoints, output).await?;
        }
        Command::Disk { subcommand } => {
            run_disk_command(subcommand, &meta_endpoints, output).await?;
        }
        Command::Whoami => {
            let url = platform_url(&args.gateway_url, "/whoami");
            let resp = ensure_success(auth(client.get(&url), token.as_ref()).send().await?).await?;
            let val: serde_json::Value = resp.json().await?;
            println!("{}", serde_json::to_string_pretty(&val)?);
        }
        Command::Metrics => {
            let url = format!("{}/metrics", args.gateway_url.trim_end_matches('/'));
            let resp = ensure_success(auth(client.get(&url), token.as_ref()).send().await?).await?;
            println!("{}", resp.text().await?);
        }
        Command::Chat {
            model,
            system,
            message,
            max_tokens,
        } => {
            chat::run_chat(
                &client,
                &args.gateway_url,
                token.as_ref(),
                model,
                system,
                message,
                max_tokens,
            )
            .await?;
        }
        Command::Pool { subcommand } => match subcommand {
            PoolCommand::List => {
                let url = platform_url(&args.gateway_url, "/pools");
                let resp =
                    ensure_success(auth(client.get(&url), token.as_ref()).send().await?).await?;
                let val: serde_json::Value = resp.json().await?;
                println!("{}", serde_json::to_string_pretty(&val)?);
            }
            PoolCommand::Get { pool_id } => {
                let url = platform_url(&args.gateway_url, &format!("/pools/{pool_id}"));
                let resp =
                    ensure_success(auth(client.get(&url), token.as_ref()).send().await?).await?;
                let val: serde_json::Value = resp.json().await?;
                println!("{}", serde_json::to_string_pretty(&val)?);
            }
            PoolCommand::Create {
                pool_id,
                display_name,
                platform,
                nodes,
                dry_run,
            } => {
                let url = platform_url(&args.gateway_url, "/pools");
                let mut body = serde_json::json!({
                    "pool_id": pool_id,
                    "node_ids": nodes,
                });
                if let Some(dn) = display_name {
                    body["display_name"] = serde_json::json!(dn);
                }
                if let Some(p) = platform {
                    body["platform"] = serde_json::json!(p);
                }
                if dry_run {
                    let preview = serde_json::json!({ "dry_run": true, "method": "POST", "url": url, "payload": body });
                    println!("{}", serde_json::to_string_pretty(&preview)?);
                    return Ok(());
                }
                let resp = ensure_success(
                    auth(client.post(&url), token.as_ref())
                        .json(&body)
                        .send()
                        .await?,
                )
                .await?;
                let val: serde_json::Value = resp.json().await?;
                if output == OutputFormat::Json {
                    println!("{}", serde_json::to_string_pretty(&val)?);
                } else {
                    println!("✓ Pool '{}' created", pool_id);
                }
            }
            PoolCommand::Delete { pool_id, dry_run } => {
                let url = platform_url(&args.gateway_url, &format!("/pools/{pool_id}"));
                if dry_run {
                    let preview =
                        serde_json::json!({ "dry_run": true, "method": "DELETE", "url": url });
                    println!("{}", serde_json::to_string_pretty(&preview)?);
                    return Ok(());
                }
                let resp =
                    ensure_success(auth(client.delete(&url), token.as_ref()).send().await?).await?;
                let val: serde_json::Value = resp
                    .json()
                    .await
                    .unwrap_or_else(|_| serde_json::json!({"ok": true, "pool_id": pool_id}));
                if output == OutputFormat::Json {
                    println!("{}", serde_json::to_string_pretty(&val)?);
                } else {
                    println!("✓ Pool '{}' deleted", pool_id);
                }
            }
        },
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn run_scale(
    client: &Client,
    gateway_url: &str,
    token: Option<&String>,
    meta_endpoints: &[String],
    model_uid: &str,
    replicas: u32,
    dry_run: bool,
    wait: bool,
    timeout: u64,
    output: OutputFormat,
) -> CliResult {
    let url = platform_url(
        gateway_url,
        &format!("/models/{model_uid}/deployment/scale"),
    );
    let body = serde_json::json!({ "replicas": replicas });
    if dry_run {
        let preview = serde_json::json!({
            "dry_run": true,
            "method": "POST",
            "url": url,
            "payload": body,
        });
        if output == OutputFormat::Json {
            println!("{}", serde_json::to_string_pretty(&preview)?);
        } else {
            println!(
                "[DRY-RUN] Would scale '{}' to {} replicas via {}",
                model_uid, replicas, url
            );
        }
        return Ok(());
    }
    let resp = ensure_success(auth(client.post(&url), token).json(&body).send().await?).await?;
    let resp_body: serde_json::Value = resp
        .json()
        .await
        .unwrap_or_else(|_| serde_json::json!({"ok": true}));
    let ready = if wait {
        Some(wait_for_ready_replicas(meta_endpoints, model_uid, replicas, timeout).await?)
    } else {
        None
    };
    if output == OutputFormat::Json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "ok": true,
                "model_uid": model_uid,
                "replicas": replicas,
                "response": resp_body,
                "ready_replicas": ready,
            }))?
        );
    } else {
        println!("✓ Scaled '{}' to {} replicas", model_uid, replicas);
        if let Some(r) = ready {
            println!("✓ Converged: {r}/{replicas} replicas Ready");
        }
    }
    Ok(())
}
