#[cfg(feature = "raft")]
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use clap::Parser;
use meta::{
    CacheConfig, CachedMetaStore, LocalMetaConfig, LocalMetaStore, MetaStore, MetaStoreHandle,
    PrefixRouterMetaStore,
};
#[cfg(feature = "raft")]
use meta::{RaftMetaConfig, RaftMetaStore};

#[derive(Debug, Parser)]
#[command(
    name = "nebula-metad",
    about = "Lightweight, pluggable Nebula metadata & coordination server"
)]
struct Args {
    /// Listen address for the HTTP/SSE MetaStore API.
    #[arg(long, env = "NEBULA_METAD_LISTEN", default_value = "0.0.0.0:2380")]
    listen: SocketAddr,

    /// Directory for WAL + Snapshot persistence. Omit to run in pure memory mode.
    #[arg(long, env = "NEBULA_METAD_DATA_DIR")]
    data_dir: Option<PathBuf>,

    /// Comma-separated key prefixes that bypass durable WAL writes (hot/cold separation),
    /// e.g. `/stats/,/download_progress/`.
    #[arg(
        long,
        env = "NEBULA_METAD_EPHEMERAL_PREFIXES",
        default_value = "/stats/,/download_progress/"
    )]
    ephemeral_prefixes: String,

    /// Run as a stateless Watch Fan-out Proxy in front of an upstream MetaStore URI
    /// (e.g. `nebula://leader:2380`) for 1,000-10,000+ GPU cluster read/watch scaling.
    #[arg(long, env = "NEBULA_METAD_PROXY_UPSTREAM")]
    proxy_upstream: Option<String>,

    /// Comma-separated prefixes mirrored locally when `--proxy-upstream` is set.
    #[arg(
        long,
        env = "NEBULA_METAD_CACHE_PREFIXES",
        default_value = "/endpoints/,/placements/,/models/,/deployments/,/tenants/"
    )]
    cache_prefixes: String,

    /// Optional separate shard endpoints (format: `prefix=uri`, repeatable) for
    /// composing multi-shard control planes at large cluster scale.
    #[arg(long = "route")]
    routes: Vec<String>,

    /// Raft node ID (enables multi-node Raft consensus mode when paired with `--peers`).
    #[arg(long, env = "NEBULA_METAD_NODE_ID")]
    node_id: Option<u64>,

    /// Comma-separated Raft peers (`id=http://host:port,...`), e.g.
    /// `1=http://10.0.0.1:2381,2=http://10.0.0.2:2382,3=http://10.0.0.3:2383`.
    #[arg(long, env = "NEBULA_METAD_PEERS")]
    peers: Option<String>,

    /// Explicitly bootstrap the Raft cluster membership from this node.
    /// If omitted in Raft mode, the node with the lowest ID auto-bootstraps.
    #[arg(long, default_value_t = false)]
    bootstrap: bool,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let args = Args::parse();

    #[cfg(feature = "raft")]
    if let (Some(node_id), Some(peers_raw)) = (args.node_id, args.peers.as_deref()) {
        let mut peers = BTreeMap::new();
        for item in peers_raw
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let (id_str, addr) = item.split_once('=').ok_or_else(|| {
                anyhow::anyhow!("invalid --peers entry '{item}': expected 'id=http://host:port'")
            })?;
            let id: u64 = id_str.parse()?;
            peers.insert(id, addr.trim().to_string());
        }
        if !peers.contains_key(&node_id) {
            anyhow::bail!("--peers must contain self node_id={node_id}");
        }
        let min_id = *peers.keys().next().unwrap();
        let should_bootstrap = args.bootstrap || node_id == min_id;

        tracing::info!(
            node_id,
            listen = %args.listen,
            peer_count = peers.len(),
            data_dir = ?args.data_dir,
            "starting nebula-metad in multi-node Raft consensus mode"
        );
        let eph: Vec<String> = args
            .ephemeral_prefixes
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        let raft_cfg =
            RaftMetaConfig::new(node_id, peers, args.data_dir.clone()).with_ephemeral_prefixes(eph);
        let raft_store = RaftMetaStore::start(raft_cfg).await?;
        let raft_router = raft_store.raft_router();

        let root_store: Arc<dyn MetaStore> = if args.routes.is_empty() {
            Arc::new(raft_store.clone())
        } else {
            let mut router = PrefixRouterMetaStore::new(Arc::new(raft_store.clone()));
            for spec in &args.routes {
                let (prefix, uri) = spec.split_once('=').ok_or_else(|| {
                    anyhow::anyhow!("invalid --route '{spec}': expected 'prefix=uri'")
                })?;
                let endpoints: Vec<String> = uri
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect();
                let backend = MetaStoreHandle::connect(&endpoints).await?;
                tracing::info!(prefix, uri, "registered meta prefix route");
                router = router.with_route(prefix.to_string(), backend.as_arc());
            }
            Arc::new(router)
        };

        let app = meta::server::build_router(root_store).merge(raft_router);
        let listener = tokio::net::TcpListener::bind(args.listen).await?;

        if should_bootstrap {
            let bootstrap_store = raft_store.clone();
            tokio::spawn(async move {
                // Give peer HTTP listeners a brief moment to bind before initial vote.
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                if let Err(e) = bootstrap_store.initialize_cluster().await {
                    tracing::warn!(error = %e, "raft cluster bootstrap attempt returned error");
                }
            });
        }

        tracing::info!(addr = %args.listen, node_id, "nebula-metad (raft) listening");
        axum::serve(listener, app).await?;
        return Ok(());
    }

    let ephemeral_prefixes: Vec<String> = args
        .ephemeral_prefixes
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();

    let cfg = LocalMetaConfig {
        ephemeral_prefixes,
        ..LocalMetaConfig::default()
    };

    let primary: Arc<dyn MetaStore> = if let Some(upstream_raw) = &args.proxy_upstream {
        let endpoints: Vec<String> = upstream_raw
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        let upstream = MetaStoreHandle::connect(&endpoints).await?;
        let cached_prefixes: Vec<String> = args
            .cache_prefixes
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        tracing::info!(
            upstream = %upstream_raw,
            ?cached_prefixes,
            "starting nebula-metad in Watch Fan-out Proxy mode"
        );
        let cache = CachedMetaStore::start(
            upstream.as_arc(),
            CacheConfig {
                cached_prefixes,
                ..CacheConfig::default()
            },
        );
        let _ = cache
            .wait_initial_sync(std::time::Duration::from_secs(5))
            .await;
        Arc::new(cache)
    } else {
        match &args.data_dir {
            Some(dir) => {
                tracing::info!(dir = %dir.display(), "starting nebula-metad with WAL persistence");
                Arc::new(LocalMetaStore::open_wal(dir, cfg)?)
            }
            None => {
                tracing::info!("starting nebula-metad in pure memory mode");
                Arc::new(LocalMetaStore::with_storage(
                    Arc::new(meta::NullStorage),
                    cfg,
                )?)
            }
        }
    };

    let root_store: Arc<dyn MetaStore> = if args.routes.is_empty() {
        primary
    } else {
        let mut router = PrefixRouterMetaStore::new(primary);
        for spec in &args.routes {
            let (prefix, uri) = spec.split_once('=').ok_or_else(|| {
                anyhow::anyhow!("invalid --route '{spec}': expected 'prefix=uri'")
            })?;
            let endpoints: Vec<String> = uri
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect();
            let backend = meta::MetaStoreHandle::connect(&endpoints).await?;
            tracing::info!(prefix, uri, "registered meta prefix route");
            router = router.with_route(prefix.to_string(), backend.as_arc());
        }
        Arc::new(router)
    };

    meta::server::serve(args.listen, root_store).await
}
