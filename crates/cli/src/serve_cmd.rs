use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use clap::Subcommand;
use meta::{LocalMetaConfig, LocalMetaStore, MetaStore};

use crate::error::{CliError, CliResult};

#[derive(Debug, Subcommand)]
pub enum ServeCommand {
    /// Run the lightweight MetaStore server (in-memory or WAL persistence)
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
    /// Run the XEngine host worker agent (`node` role)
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
        ServeCommand::Meta {
            listen,
            data_dir,
            ephemeral_prefixes,
        } => {
            tracing_subscriber::fmt()
                .with_env_filter(
                    tracing_subscriber::EnvFilter::try_from_default_env()
                        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
                )
                .try_init()
                .ok();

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

            let store: Arc<dyn MetaStore> = if let Some(dir) = data_dir {
                Arc::new(LocalMetaStore::open_wal(dir, cfg)?)
            } else {
                Arc::new(LocalMetaStore::with_storage(
                    Arc::new(meta::NullStorage),
                    cfg,
                )?)
            };

            meta::server::serve(listen, store).await?;
            Ok(())
        }
    }
}

/// Configuration for starting a local Nebula stack via `nebula up` or `vllm serve`.
pub struct UpOptions {
    pub data_dir: Option<PathBuf>,
    pub meta_port: u16,
    pub scheduler_port: u16,
    pub gateway_host: String,
    pub gateway_port: u16,
    pub auth_disabled: bool,
    pub xengine: Option<(String, String)>,
    pub allow_slash_model_name: bool,
}

/// One-command local/single-host stack (`nebula up`):
/// in-process WAL/memory MetaStore + `scheduler` + `gateway` (with embedded router).
pub async fn run_up_command(
    data_dir: Option<PathBuf>,
    meta_port: u16,
    scheduler_port: u16,
    gateway_port: u16,
    auth_disabled: bool,
    xengine: Option<(String, String)>,
) -> CliResult {
    run_up_with_options(UpOptions {
        data_dir,
        meta_port,
        scheduler_port,
        gateway_host: "0.0.0.0".to_owned(),
        gateway_port,
        auth_disabled,
        xengine,
        allow_slash_model_name: false,
    })
    .await
}

pub(crate) fn probe_host_for_bind(bind_host: &str) -> String {
    let trimmed = bind_host.trim();
    match trimmed {
        "" | "0.0.0.0" => "127.0.0.1".to_owned(),
        "::" | "[::]" => "[::1]".to_owned(),
        host if host.contains(':') && !host.starts_with('[') => format!("[{host}]"),
        host => host.to_owned(),
    }
}

/// One-command local/single-host stack bound to an explicit [`UpOptions`].
pub async fn run_up_with_options(opts: UpOptions) -> CliResult {
    let UpOptions {
        data_dir,
        meta_port,
        scheduler_port,
        gateway_host,
        gateway_port,
        auth_disabled,
        xengine,
        allow_slash_model_name,
    } = opts;
    let attached = xengine
        .map(|(url, model)| {
            if allow_slash_model_name {
                crate::xengine::Attachment::new_with_options(&url, model, true)
            } else {
                crate::xengine::Attachment::new(&url, model)
            }
        })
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

    let gw_listen = if gateway_host.contains(':') && !gateway_host.starts_with('[') {
        format!("[{gateway_host}]:{gateway_port}")
    } else {
        format!("{gateway_host}:{gateway_port}")
    };
    let gw_args = vec![
        "--listen-addr".to_string(),
        gw_listen,
        "--meta-endpoint".to_string(),
        meta_uri.clone(),
        "--router-mode".to_string(),
        "embedded".to_string(),
    ];
    let mut gw_task = tokio::spawn(async move { gateway::run_from_args(gw_args).await });

    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .build()?;
    let probe_host = probe_host_for_bind(&gateway_host);
    let sched_health = format!("http://127.0.0.1:{scheduler_port}/healthz");
    let gw_health = format!("http://{probe_host}:{gateway_port}/healthz");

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

    println!("\n=== Nebula v3 XEngine Stack Ready (MetaStore + Scheduler + Gateway + Embedded Router) ===");
    println!(
        "  MetaStore:  {meta_uri} ({})",
        data_dir
            .as_ref()
            .map(|d| d.display().to_string())
            .unwrap_or_else(|| "in-memory".into())
    );
    println!("  Scheduler:  http://127.0.0.1:{scheduler_port}");
    println!("  Gateway:    http://{probe_host}:{gateway_port} (router embedded)");
    if !ready {
        eprintln!("  WARN: one or more components did not pass /healthz within 10s");
    }
    println!("\nExport for CLI:");
    println!("  export NEBULA_META_ENDPOINT=\"{meta_uri}\"");
    println!("  export NEBULA_GATEWAY_URL=\"http://{probe_host}:{gateway_port}\"");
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

#[cfg(test)]
mod tests {
    use super::probe_host_for_bind;

    #[test]
    fn probe_host_handles_ipv4_ipv6_and_wildcards() {
        assert_eq!(probe_host_for_bind("0.0.0.0"), "127.0.0.1");
        assert_eq!(probe_host_for_bind(""), "127.0.0.1");
        assert_eq!(probe_host_for_bind("::"), "[::1]");
        assert_eq!(probe_host_for_bind("[::]"), "[::1]");
        assert_eq!(probe_host_for_bind("::1"), "[::1]");
        assert_eq!(probe_host_for_bind("[::1]"), "[::1]");
        assert_eq!(probe_host_for_bind("127.0.0.2"), "127.0.0.2");
        assert_eq!(probe_host_for_bind("2001:db8::1"), "[2001:db8::1]");
    }
}
