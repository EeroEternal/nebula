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
    /// Run the placement reconciler (`scheduler` role)
    Scheduler {
        /// Arguments forwarded directly to the `scheduler` binary
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        extra_args: Vec<String>,
    },
    /// Run the standalone inference router (`router` role)
    Router {
        /// Arguments forwarded directly to the `router` binary
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        extra_args: Vec<String>,
    },
    /// Run the OpenAI/Anthropic + Platform API gateway (`gateway` role)
    Gateway {
        /// Arguments forwarded directly to the `gateway` binary
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        extra_args: Vec<String>,
    },
    /// Run the GPU host worker agent (`node` role)
    Node {
        /// Arguments forwarded directly to the `node` binary
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        extra_args: Vec<String>,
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
        ServeCommand::Scheduler { extra_args } => run_role_binary("scheduler", extra_args).await,
        ServeCommand::Router { extra_args } => run_role_binary("router", extra_args).await,
        ServeCommand::Gateway { extra_args } => run_role_binary("gateway", extra_args).await,
        ServeCommand::Node { extra_args } => run_role_binary("node", extra_args).await,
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

                let raft_store =
                    RaftMetaStore::start(RaftMetaConfig::new(node_id, peer_map, data_dir)).await?;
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
                let endpoints = common::parse_etcd_endpoints(&upstream_raw);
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
) -> CliResult {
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

    let listener = tokio::net::TcpListener::bind(meta_addr).await?;
    let meta_task = tokio::spawn(async move {
        let _ = axum::serve(listener, meta::server::build_router(store)).await;
    });

    let sched_bin = resolve_sibling_binary("scheduler");
    let gw_bin = resolve_sibling_binary("gateway");

    let mut sched_child = tokio::process::Command::new(&sched_bin)
        .args([
            "--listen-addr",
            &format!("127.0.0.1:{scheduler_port}"),
            "--meta-endpoint",
            &meta_uri,
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| {
            CliError::general(format!(
                "failed to spawn scheduler ({}): {e}. Build with `cargo build -p scheduler -p gateway`.",
                sched_bin.display()
            ))
        })?;

    let mut gw_cmd = tokio::process::Command::new(&gw_bin);
    gw_cmd
        .args([
            "--listen-addr",
            &format!("0.0.0.0:{gateway_port}"),
            "--meta-endpoint",
            &meta_uri,
        ])
        .env("NEBULA_ROUTER_MODE", "embedded")
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .kill_on_drop(true);
    if auth_disabled {
        gw_cmd.env("NEBULA_AUTH_DISABLED", "1");
    }
    let mut gw_child = gw_cmd.spawn().map_err(|e| {
        CliError::general(format!(
            "failed to spawn gateway ({}): {e}. Build with `cargo build -p scheduler -p gateway`.",
            gw_bin.display()
        ))
    })?;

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

    println!("\n=== Nebula Local Stack Ready (zero-etcd, zero-Postgres, embedded-router) ===");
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
        _ = sched_child.wait() => { eprintln!("scheduler exited unexpectedly"); }
        _ = gw_child.wait() => { eprintln!("gateway exited unexpectedly"); }
    }

    let _ = sched_child.kill().await;
    let _ = gw_child.kill().await;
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
        let endpoints = common::parse_etcd_endpoints(uri);
        let backend = MetaStoreHandle::connect(&endpoints).await?;
        router = router.with_route(prefix.to_string(), backend.as_arc());
    }
    Ok(Arc::new(router))
}
