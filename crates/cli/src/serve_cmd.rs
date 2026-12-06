use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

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
}

pub async fn run_serve_command(subcommand: ServeCommand) -> CliResult {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .try_init()
        .ok();

    match subcommand {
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
                        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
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
                let _ = cache
                    .wait_initial_sync(std::time::Duration::from_secs(5))
                    .await;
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
