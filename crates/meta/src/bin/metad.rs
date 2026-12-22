use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use clap::Parser;
use meta::{LocalMetaConfig, LocalMetaStore, MetaStore};

#[derive(Debug, Parser)]
#[command(
    name = "nebula-metad",
    about = "Lightweight Nebula metadata & coordination server (memory or WAL)"
)]
struct Args {
    /// Listen address for the HTTP/SSE MetaStore API.
    #[arg(long, env = "NEBULA_METAD_LISTEN", default_value = "0.0.0.0:2380")]
    listen: SocketAddr,

    /// Directory for WAL + Snapshot persistence. Omit to run in pure memory mode.
    #[arg(long, env = "NEBULA_METAD_DATA_DIR")]
    data_dir: Option<PathBuf>,

    /// Comma-separated key prefixes that bypass durable WAL writes,
    /// e.g. `/stats/,/download_progress/`.
    #[arg(
        long,
        env = "NEBULA_METAD_EPHEMERAL_PREFIXES",
        default_value = "/stats/,/download_progress/"
    )]
    ephemeral_prefixes: String,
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

    let store: Arc<dyn MetaStore> = match &args.data_dir {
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
    };

    meta::server::serve(args.listen, store).await
}
