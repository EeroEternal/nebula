use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use clap::Subcommand;
use meta::{
    CacheConfig, CachedMetaStore, LocalMetaConfig, LocalMetaStore, MetaStore, MetaStoreHandle,
    PrefixRouterMetaStore, RaftMetaConfig, RaftMetaStore,
};

use crate::error::{CliError, CliResult};

#[derive(Debug, Subcommand)]
pub enum ServeCommand {
    /// Run the pluggable MetaStore server (single-node WAL, 3-node Raft HA, or Watch Fan-out Proxy)
    Meta {
        /// Listen address for the HTTP/SSE MetaStore API
        #[arg(long, env = "NEBULA_METAD_LISTEN", default_value = "0.0.0.0:2380")]
        listen: SocketAddr,
        /// Directory for WAL + Snapshot persistence (omit for pure memory mode)
        #[arg(long, env = "NEBULA_METAD_DATA_DIR")]
        data_dir: Option<PathBuf>,
        /// Comma-separated key prefixes that bypass durable WAL writes
        #[arg(
            long,
            env = "NEBULA_METAD_EPHEMERAL_PREFIXES",
            default_value = "/stats/,/download_progress/"
        )]
        ephemeral_prefixes: String,
        /// Run as a stateless Watch Fan-out Proxy in front of an upstream MetaStore URI
        #[arg(long, env = "NEBULA_METAD_PROXY_UPSTREAM")]
        proxy_upstream: Option<String>,
        /// Comma-separated prefixes mirrored locally when `--proxy-upstream` is set
        #[arg(
            long,
            env = "NEBULA_METAD_CACHE_PREFIXES",
            default_value = "/endpoints/,/placements/,/models/,/deployments/,/tenants/"
        )]
        cache_prefixes: String,
        /// Optional separate shard endpoints (`prefix=uri`, repeatable)
        #[arg(long = "route")]
        routes: Vec<String>,
        /// Raft node ID (enables multi-node Raft consensus mode when paired with `--peers`)
        #[arg(long, env = "NEBULA_METAD_NODE_ID")]
        node_id: Option<u64>,
        /// Comma-separated Raft peers (`id=http://host:port,...`)
        #[arg(long, env = "NEBULA_METAD_PEERS")]
        peers: Option<String>,
        /// Explicitly bootstrap the Raft cluster membership from this node
        #[arg(long, default_value_t = false)]
        bootstrap: bool,
    },
    /// Run the placement reconciler (`scheduler` role, embedded in-process)
    Scheduler {
        /// Arguments passed to the embedded `scheduler` engine
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        extra_args: Vec<String>,
    },
    /// Run the standalone inference router (`router` role, embedded in-process)
    Router {
        /// Arguments passed to the embedded `router` engine
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        extra_args: Vec<String>,
    },
    /// Run the OpenAI/Anthropic + Platform API gateway (`gateway` role, embedded in-process)
    Gateway {
        /// Arguments passed to the embedded `gateway` engine
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        extra_args: Vec<String>,
    },
    /// Run the GPU host worker agent (`node` role)
    Node {
        /// Arguments forwarded directly to the `node` binary
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        extra_args: Vec<String>,
    },
    /// Run the built-in MCP (Model Context Protocol) JSON-RPC 2.0 server over stdio
    Mcp,
    /// Run the native Rust Nebula KV Cache Manager (L1 DRAM + L2 NVMe storage, prefix dedup, lookup/pin/unpin/clear)
    Kv {
        /// Listen address for the HTTP/binary KV Cache API
        #[arg(long, env = "NEBULA_KV_LISTEN", default_value = "0.0.0.0:9000")]
        listen: SocketAddr,
        /// L1 Host DRAM capacity in MiB (0 disables L1)
        #[arg(long, env = "NEBULA_KV_L1_MAX_MB", default_value_t = 5120)]
        l1_max_mb: u64,
        /// Optional L2 local NVMe/disk directory
        #[arg(long, env = "NEBULA_KV_L2_DISK_DIR")]
        l2_disk_dir: Option<PathBuf>,
        /// L2 disk capacity in MiB (used when --l2-disk-dir is set)
        #[arg(long, env = "NEBULA_KV_L2_MAX_MB", default_value_t = 0)]
        l2_max_mb: u64,
        /// Default pin lease TTL in seconds
        #[arg(long, env = "NEBULA_KV_PIN_TIMEOUT_SEC", default_value_t = 300)]
        pin_timeout_sec: u64,
        /// Optional per-tenant KV byte quota in MiB
        #[arg(long, env = "NEBULA_KV_TENANT_MAX_MB")]
        tenant_max_mb: Option<u64>,
        /// Optional ZMQ SUB endpoint for engine KV events (vLLM / SGLang / xengine)
        #[arg(long, env = "NEBULA_KV_EVENTS_BIND")]
        zmq_bind: Option<String>,
    },
}

fn resolve_sibling_binary(name: &str) -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    PathBuf::from(name)
}

async fn run_role_binary(role_bin: &str, extra_args: Vec<String>) -> CliResult {
    let bin = resolve_sibling_binary(role_bin);
    let status = tokio::process::Command::new(&bin)
        .args(&extra_args)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .await
        .map_err(|e| {
            CliError::general(format!(
                "failed to launch role binary '{}' ({}): {e}. Build it with `cargo build -p {role_bin}`.",
                role_bin,
                bin.display()
            ))
        })?;
    if !status.success() {
        return Err(CliError::general(format!(
            "role '{role_bin}' exited with status {status}"
        )));
    }
    Ok(())
}

pub async fn run_serve_command(subcommand: ServeCommand) -> CliResult {
    match subcommand {
        ServeCommand::Scheduler { extra_args } => scheduler::run_from_args(extra_args)
            .await
            .map_err(|e| CliError::general(format!("scheduler exited with error: {e}"))),
        ServeCommand::Router { extra_args } => router::server::run_from_args(extra_args)
            .await
            .map_err(|e| CliError::general(format!("router exited with error: {e}"))),
        ServeCommand::Gateway { extra_args } => gateway::run_from_args(extra_args)
            .await
            .map_err(|e| CliError::general(format!("gateway exited with error: {e}"))),
        ServeCommand::Node { extra_args } => run_role_binary("node", extra_args).await,
        ServeCommand::Mcp => Err(CliError::general(
            "MCP server must be dispatched via main CLI context",
        )),
        ServeCommand::Kv {
            listen,
            l1_max_mb,
            l2_disk_dir,
            l2_max_mb,
            pin_timeout_sec,
            tenant_max_mb,
            zmq_bind,
        } => {
            tracing_subscriber::fmt()
                .with_env_filter(
                    tracing_subscriber::EnvFilter::try_from_default_env()
                        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
                )
                .try_init()
                .ok();
            let config = kv::KvStoreConfig {
                l1_max_bytes: l1_max_mb.saturating_mul(1024 * 1024),
                l2_disk_dir,
                l2_max_bytes: l2_max_mb.saturating_mul(1024 * 1024),
                default_pin_timeout_sec: pin_timeout_sec,
                per_tenant_max_bytes: tenant_max_mb.map(|m| m.saturating_mul(1024 * 1024)),
                chunk_tokens: common::KV_CHUNK_TOKENS,
            };
            kv::serve(listen, config, zmq_bind)
                .await
                .map_err(|e| CliError::general(format!("kv manager exited with error: {e}")))
        }
        ServeCommand::Meta {
            listen,
            data_dir,
            ephemeral_prefixes,
            proxy_upstream,
            cache_prefixes,
            routes,
            node_id,
            peers,
            bootstrap,
        } => {
            tracing_subscriber::fmt()
                .with_env_filter(
                    tracing_subscriber::EnvFilter::try_from_default_env()
                        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
                )
                .try_init()
                .ok();

            if let (Some(node_id), Some(peers_raw)) = (node_id, peers.as_deref()) {
                let mut peer_map = BTreeMap::new();
                for item in peers_raw
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let (id_str, addr) = item.split_once('=').ok_or_else(|| {
                        CliError::general(format!(
                            "invalid --peers entry '{item}': expected 'id=http://host:port'"
                        ))
                    })?;
                    let id: u64 = id_str
                        .parse()
                        .map_err(|e| CliError::general(format!("invalid peer id: {e}")))?;
                    peer_map.insert(id, addr.trim().to_string());
                }
                if !peer_map.contains_key(&node_id) {
                    return Err(CliError::general(format!(
                        "--peers must contain self node_id={node_id}"
                    )));
                }
                let min_id = *peer_map.keys().next().unwrap();
                let should_bootstrap = bootstrap || node_id == min_id;

                let eph: Vec<String> = ephemeral_prefixes
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect();
                let raft_store = RaftMetaStore::start(
                    RaftMetaConfig::new(node_id, peer_map, data_dir).with_ephemeral_prefixes(eph),
                )
                .await?;
                let raft_router = raft_store.raft_router();
                let root = wrap_routes(Arc::new(raft_store.clone()), &routes).await?;
                let app = meta::server::build_router(root).merge(raft_router);
                let listener = tokio::net::TcpListener::bind(listen).await?;

                if should_bootstrap {
                    let bs = raft_store.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_millis(500)).await;
                        if let Err(e) = bs.initialize_cluster().await {
                            tracing::warn!(error = %e, "raft cluster bootstrap returned error");
                        }
                    });
                }

                tracing::info!(addr = %listen, node_id, "nebula serve meta (raft) listening");
                axum::serve(listener, app).await?;
                return Ok(());
            }

            let eph: Vec<String> = ephemeral_prefixes
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect();
            let cfg = LocalMetaConfig {
                ephemeral_prefixes: eph,
                ..LocalMetaConfig::default()
            };

            let primary: Arc<dyn MetaStore> = if let Some(upstream_raw) = proxy_upstream {
                let endpoints = common::parse_meta_endpoints(&upstream_raw);
                let upstream = MetaStoreHandle::connect(&endpoints).await?;
                let cached: Vec<String> = cache_prefixes
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect();
                let cache = CachedMetaStore::start(
                    upstream.as_arc(),
                    CacheConfig {
                        cached_prefixes: cached,
                        ..CacheConfig::default()
                    },
                );
                let _ = cache.wait_initial_sync(Duration::from_secs(5)).await;
                Arc::new(cache)
            } else if let Some(dir) = data_dir {
                Arc::new(LocalMetaStore::open_wal(dir, cfg)?)
            } else {
                Arc::new(LocalMetaStore::with_storage(
                    Arc::new(meta::NullStorage),
                    cfg,
                )?)
            };

            let root = wrap_routes(primary, &routes).await?;
            meta::server::serve(listen, root).await?;
            Ok(())
        }
    }
}

/// One-command zero-dependency local/single-host stack (`nebula up`):
/// in-process WAL/memory MetaStore + `scheduler` + `gateway` (with embedded router).
pub async fn run_up_command(
    data_dir: Option<PathBuf>,
    meta_port: u16,
    scheduler_port: u16,
    gateway_port: u16,
    auth_disabled: bool,
    xengine: Option<(String, String)>,
) -> CliResult {
    let attached = xengine
        .map(|(url, model)| crate::xengine::Attachment::new(&url, model))
        .transpose()?;
    let meta_addr: SocketAddr = format!("127.0.0.1:{meta_port}")
        .parse()
        .map_err(|e| CliError::general(format!("invalid meta port: {e}")))?;
    let meta_uri = format!("nebula://127.0.0.1:{meta_port}");

    let cfg = LocalMetaConfig {
        ephemeral_prefixes: vec!["/stats/".into(), "/download_progress/".into()],
        ..LocalMetaConfig::default()
    };
    let store: Arc<dyn MetaStore> = match &data_dir {
        Some(dir) => Arc::new(LocalMetaStore::open_wal(dir, cfg)?),
        None => Arc::new(LocalMetaStore::with_storage(
            Arc::new(meta::NullStorage),
            cfg,
        )?),
    };

    if auth_disabled {
        std::env::set_var("NEBULA_AUTH_DISABLED", "1");
    }

    let listener = tokio::net::TcpListener::bind(meta_addr).await?;
    if let Some(engine) = &attached {
        engine.register_model(store.as_ref()).await?;
        let _ = engine.refresh(store.as_ref()).await?;
    }
    let attached_store = store.clone();
    let meta_task = tokio::spawn(async move {
        let _ = axum::serve(listener, meta::server::build_router(store)).await;
    });

    let sched_args = vec![
        "--listen-addr".to_string(),
        format!("127.0.0.1:{scheduler_port}"),
        "--meta-endpoint".to_string(),
        meta_uri.clone(),
    ];
    let mut sched_task = tokio::spawn(async move { scheduler::run_from_args(sched_args).await });

    let gw_args = vec![
        "--listen-addr".to_string(),
        format!("0.0.0.0:{gateway_port}"),
        "--meta-endpoint".to_string(),
        meta_uri.clone(),
        "--router-mode".to_string(),
        "embedded".to_string(),
    ];
    let mut gw_task = tokio::spawn(async move { gateway::run_from_args(gw_args).await });

    // Wait for health checks
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .build()?;
    let sched_health = format!("http://127.0.0.1:{scheduler_port}/healthz");
    let gw_health = format!("http://127.0.0.1:{gateway_port}/healthz");

    let mut ready = false;
    for _ in 0..40 {
        let s_ok = http
            .get(&sched_health)
            .send()
            .await
            .is_ok_and(|r| r.status().is_success());
        let g_ok = http
            .get(&gw_health)
            .send()
            .await
            .is_ok_and(|r| r.status().is_success());
        if s_ok && g_ok {
            ready = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }

    println!("\n=== Nebula Single-Binary Local Stack Ready (in-process MetaStore + Scheduler + Gateway + Router) ===");
    println!(
        "  MetaStore:  {meta_uri} ({})",
        data_dir
            .as_ref()
            .map(|d| d.display().to_string())
            .unwrap_or_else(|| "in-memory".into())
    );
    println!("  Scheduler:  http://127.0.0.1:{scheduler_port}");
    println!("  Gateway:    http://127.0.0.1:{gateway_port} (router embedded)");
    if !ready {
        eprintln!("  WARN: one or more components did not pass /healthz within 10s");
    }
    println!("\nExport for CLI:");
    println!("  export NEBULA_META_ENDPOINT=\"{meta_uri}\"");
    println!("  export NEBULA_GATEWAY_URL=\"http://127.0.0.1:{gateway_port}\"");
    println!("  export NEBULA_SCHEDULER_URL=\"http://127.0.0.1:{scheduler_port}\"");
    println!("\nPress Ctrl-C to stop all services...\n");

    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        result = async {
            match attached {
                Some(engine) => engine.run(attached_store).await,
                None => std::future::pending().await,
            }
        } => return result,
        res = &mut sched_task => {
            if let Ok(Err(e)) = res {
                eprintln!("scheduler exited with error: {e}");
            } else {
                eprintln!("scheduler exited unexpectedly");
            }
        }
        res = &mut gw_task => {
            if let Ok(Err(e)) = res {
                eprintln!("gateway exited with error: {e}");
            } else {
                eprintln!("gateway exited unexpectedly");
            }
        }
    }

    sched_task.abort();
    gw_task.abort();
    meta_task.abort();
    Ok(())
}

async fn wrap_routes(
    primary: Arc<dyn MetaStore>,
    routes: &[String],
) -> CliResult<Arc<dyn MetaStore>> {
    if routes.is_empty() {
        return Ok(primary);
    }
    let mut router = PrefixRouterMetaStore::new(primary);
    for spec in routes {
        let (prefix, uri) = spec.split_once('=').ok_or_else(|| {
            CliError::general(format!("invalid --route '{spec}': expected 'prefix=uri'"))
        })?;
        let endpoints = common::parse_meta_endpoints(uri);
        let backend = MetaStoreHandle::connect(&endpoints).await?;
        router = router.with_route(prefix.to_string(), backend.as_arc());
    }
    Ok(Arc::new(router))
}
