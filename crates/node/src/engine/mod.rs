pub mod container;
pub mod discover;
pub mod sglang;
pub mod tokenspeed;
pub mod vllm;
pub mod xengine;

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use async_trait::async_trait;
use common::{static_capability, validate_engine_type, EndpointStats, EngineCapability};
use tokio::fs;
use tokio::net::TcpListener;
use tokio::process::{Child, Command};

use crate::args::Args;

/// Context needed to start an engine instance (engine-agnostic).
#[derive(Debug, Clone)]
pub struct EngineStartContext {
    pub model_uid: String,
    pub model_name: String,
    pub replica_id: u32,
    pub port: u16,
    pub gpu_indices: Option<Vec<u32>>,
    pub engine_config_path: String,
    pub extra_args: Option<Vec<String>>,
    /// Allowlisted engine runtime environment overrides (e.g. Evolith `Sm120Policy` / `SailPolicy`).
    pub extra_env: Option<BTreeMap<String, String>>,
    pub ready_timeout: Duration,
    /// pd_split replica role (Mixed = replicated/today's behavior).
    pub role: common::ReplicaRole,
    /// pd_split shared-KV config (None for replicated).
    pub kv_sharing: Option<common::KvSharingSpec>,
}

/// Handle to a running engine instance.
pub struct EngineHandle {
    pub base_url: String,
    pub engine_model: String,
    pub process: EngineProcess,
}

/// How the engine process is managed.
pub enum EngineProcess {
    /// A locally spawned child process.
    Child(Child),
    /// A Docker container identified by name.
    DockerContainer { name: String, wait_child: Child },
    /// Externally managed — Node does not control the lifecycle.
    External,
}

/// Classified engine `/metrics` scrape failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrapeError {
    Unreachable,
    Timeout,
    ParseFailed,
    /// Engine does not expose Prometheus /metrics (e.g. SGLang build without metrics).
    NotAvailable,
}

impl ScrapeError {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unreachable => "unreachable",
            Self::Timeout => "timeout",
            Self::ParseFailed => "parse_failed",
            Self::NotAvailable => "unsupported",
        }
    }
}

pub type ScrapeResult = Result<EndpointStats, ScrapeError>;

#[async_trait]
pub trait Engine: Send + Sync {
    /// Engine type identifier, e.g. "vllm", "sglang".
    fn engine_type(&self) -> &str;

    /// Declared capabilities (static table by default; runtime discovery later).
    fn capabilities(&self) -> EngineCapability {
        static_capability(self.engine_type()).unwrap_or_else(|| EngineCapability {
            engine_type: self.engine_type().to_string(),
            engine_version: None,
            source: common::CapabilitySource::StaticTable,
            quantization: None,
            native_low_precision_paths: Default::default(),
            openai_compatible: None,
            tensor_parallel: None,
            data_parallel: None,
            lora: None,
            structured_output: None,
            kv_connector: None,
            grpc: None,
            tool_calling: common::SupportLevel::Unknown,
            score_api: common::SupportLevel::Unknown,
            topologies: vec![],
            observability: Default::default(),
            notes: Some("unknown engine capability profile".into()),
        })
    }

    /// Start a new engine instance.
    async fn start(&self, ctx: EngineStartContext) -> anyhow::Result<EngineHandle>;

    /// Try to reuse an existing instance (e.g. a running Docker container).
    /// Returns None if reuse is not possible; caller will fall back to start().
    async fn try_reuse(&self, ctx: &EngineStartContext) -> Option<EngineHandle> {
        let _ = ctx;
        None
    }

    /// Stop a running engine instance.
    async fn stop(&self, handle: &mut EngineHandle) -> anyhow::Result<()>;

    /// Health check. Returns true if the engine is healthy.
    async fn health_check(&self, handle: &EngineHandle) -> bool;

    /// Whether this engine supports resident sleep/wake (offloading weights to
    /// CPU RAM for near-instant warm scale-up / model swap, FMA pattern).
    #[allow(dead_code)]
    fn supports_sleep_wake(&self) -> bool {
        false
    }

    /// Put a running engine instance into sleep mode (level 1: offload weights
    /// to CPU RAM, keep CUDA context; level 2: discard weights).
    #[allow(dead_code)]
    async fn sleep(
        &self,
        _http: &reqwest::Client,
        _handle: &EngineHandle,
        _level: u8,
    ) -> anyhow::Result<()> {
        anyhow::bail!("sleep/wake not supported by {}", self.engine_type())
    }

    /// Wake a sleeping engine instance back onto its GPU.
    #[allow(dead_code)]
    async fn wake_up(&self, _http: &reqwest::Client, _handle: &EngineHandle) -> anyhow::Result<()> {
        anyhow::bail!("sleep/wake not supported by {}", self.engine_type())
    }

    /// Scrape runtime metrics and return unified EndpointStats.
    async fn scrape_stats(
        &self,
        http: &reqwest::Client,
        handle: &EngineHandle,
        model_uid: &str,
        replica_id: u32,
    ) -> ScrapeResult;

    /// Attempt to restart the engine and refresh `handle`.
    /// Local processes must stop the process group and start again (no empty no-op).
    /// Docker may `docker restart` in place.
    async fn try_restart(
        &self,
        handle: &mut EngineHandle,
        ctx: &EngineStartContext,
    ) -> anyhow::Result<()> {
        let _ = (handle, ctx);
        anyhow::bail!("try_restart not implemented for this engine")
    }
}

/// Put the child in its own process group so stop can signal the whole tree (Unix).
#[cfg(unix)]
pub(crate) fn configure_process_group(cmd: &mut Command) {
    cmd.process_group(0);
}

#[cfg(not(unix))]
pub(crate) fn configure_process_group(_cmd: &mut Command) {}

async fn signal_process_group(pid: u32, signal: &str) {
    let arg = format!("-{pid}");
    let _ = Command::new("kill")
        .args([signal, &arg])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .await;
}

/// SIGTERM the process group, wait, then SIGKILL. Falls back to Child::kill.
pub(crate) async fn kill_process_group(child: &mut Child, grace: Duration) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        if let Some(pid) = child.id() {
            tracing::info!(pid, "sending SIGTERM to process group");
            signal_process_group(pid, "-TERM").await;
            tokio::select! {
                _ = child.wait() => return Ok(()),
                _ = tokio::time::sleep(grace) => {}
            }
            tracing::warn!(pid, "process group still alive after grace; SIGKILL");
            signal_process_group(pid, "-KILL").await;
            let _ = child.wait().await;
            return Ok(());
        }
    }
    let _ = child.kill().await;
    Ok(())
}

/// Build the standard container name for a model replica.
pub fn container_name(model_uid: &str, replica_id: u32) -> String {
    format!("nebula-{}-{}", model_uid, replica_id)
}

pub async fn write_engine_env(path: &str, base_url: &str, model: &str) -> anyhow::Result<()> {
    if let Some(parent) = Path::new(path).parent() {
        fs::create_dir_all(parent).await?;
    }
    let content = format!(
        "NEBULA_ENGINE_BASE_URL={}\nNEBULA_ENGINE_MODEL={}\n",
        base_url, model
    );
    fs::write(path, content).await?;
    Ok(())
}

pub(crate) async fn find_available_port(start_port: u16, max_tries: u16) -> anyhow::Result<u16> {
    let mut port = start_port;
    for _ in 0..max_tries {
        match TcpListener::bind(("0.0.0.0", port)).await {
            Ok(listener) => {
                drop(listener);
                return Ok(port);
            }
            Err(_) => {
                port = port.saturating_add(1);
            }
        }
    }
    anyhow::bail!(
        "no available port found in range [{}, {}]",
        start_port,
        start_port.saturating_add(max_tries)
    );
}

pub(crate) async fn parse_yaml_defaults(path: &str) -> std::collections::HashMap<String, String> {
    let mut out = std::collections::HashMap::new();
    match fs::read_to_string(path).await {
        Ok(content) => {
            for line in content.lines() {
                let line = line.trim();
                if line.is_empty() || line.starts_with('#') {
                    continue;
                }
                if let Some((k, v)) = line.split_once(':') {
                    let k = k.trim();
                    let v = v.trim().trim_matches('"').trim_matches('\'');
                    if !k.is_empty() && !v.is_empty() {
                        out.insert(k.to_string(), v.to_string());
                    }
                }
            }
        }
        Err(e) => {
            tracing::error!("failed to read config file {}: {}", path, e);
        }
    }
    out
}

/// Wait for an engine to become ready by polling /health and /v1/models.
pub(crate) async fn wait_engine_ready(base_url: &str, timeout: Duration) -> anyhow::Result<String> {
    let http = common::health_http_client()?;

    let start = tokio::time::Instant::now();
    let health_url = format!("{}/health", base_url.trim_end_matches('/'));
    let url = format!("{}/v1/models", base_url.trim_end_matches('/'));
    loop {
        if start.elapsed() > timeout {
            anyhow::bail!("engine not ready within timeout");
        }

        if let Ok(resp) = http.get(&health_url).send().await {
            if resp.status().is_success() {
                return Ok("healthy".to_string());
            }
        }

        match http.get(&url).send().await {
            Ok(resp) if resp.status().is_success() => {
                let v: serde_json::Value = resp.json().await.unwrap_or(serde_json::Value::Null);
                let model_id = v
                    .get("data")
                    .and_then(|d| d.get(0))
                    .and_then(|m| m.get("id"))
                    .and_then(|id| id.as_str())
                    .map(|s| s.to_string())
                    .unwrap_or_default();
                if !model_id.is_empty() {
                    return Ok(model_id);
                }
            }
            _ => {}
        }

        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// Stop and remove a Docker container by name (shared across engine implementations).
pub(crate) async fn stop_docker_container_by_name(name: &str) {
    tracing::info!(%name, "stopping docker container");
    let _ = Command::new("docker")
        .args(["stop", "-t", "10", name])
        .output()
        .await;
    let _ = Command::new("docker")
        .args(["rm", "-f", name])
        .output()
        .await;
}

/// Create the appropriate Engine implementation based on engine_type string.
///
/// `None` / empty defaults to `vllm` (compatible). Unknown types return `Err`
/// and must not silently fall back to vLLM.
/// If `docker_image_override` is Some, it takes precedence over the node-level CLI arg.
pub fn create_engine(
    args: &Args,
    engine_type: Option<&str>,
    docker_image_override: Option<&str>,
) -> anyhow::Result<Box<dyn Engine>> {
    let resolved = validate_engine_type(engine_type).map_err(anyhow::Error::msg)?;
    match resolved.as_str() {
        "vllm" => {
            let mut engine = vllm::VllmEngine::new(args);
            if let Some(img) = docker_image_override {
                engine.config.docker_image = Some(img.to_string());
            }
            Ok(Box::new(engine))
        }
        "sglang" => {
            let mut engine = sglang::SglangEngine::new(args);
            if let Some(img) = docker_image_override {
                engine.config.docker_image = Some(img.to_string());
            }
            Ok(Box::new(engine))
        }
        "tokenspeed" => {
            let mut engine = tokenspeed::TokenspeedEngine::new(args);
            if let Some(img) = docker_image_override {
                engine.config.docker_image = Some(img.to_string());
            }
            Ok(Box::new(engine))
        }
        "xengine" => {
            let mut engine = xengine::XEngine::new(args);
            if let Some(img) = docker_image_override {
                engine.config.docker_image = Some(img.to_string());
            }
            Ok(Box::new(engine))
        }
        other => {
            // validate_engine_type should have rejected this; keep a hard error.
            anyhow::bail!(
                "unknown engine_type '{other}'; supported: {}",
                common::KNOWN_ENGINE_TYPES.join(", ")
            )
        }
    }
}

#[cfg(test)]
mod create_engine_tests {
    use super::*;
    use clap::Parser;

    fn test_args() -> Args {
        Args::parse_from(["nebula-node"])
    }

    #[test]
    fn unknown_engine_type_errors() {
        match create_engine(&test_args(), Some("tensorrt"), None) {
            Ok(_) => panic!("expected unknown engine_type error"),
            Err(err) => {
                let msg = format!("{err:#}");
                assert!(msg.contains("unknown engine_type"), "{msg}");
                assert!(!msg.to_lowercase().contains("falling back"));
            }
        }
    }

    #[test]
    fn default_and_known_engines_ok() {
        assert_eq!(
            create_engine(&test_args(), None, None)
                .unwrap()
                .engine_type(),
            "vllm"
        );
        assert_eq!(
            create_engine(&test_args(), Some("sglang"), None)
                .unwrap()
                .engine_type(),
            "sglang"
        );
        assert_eq!(
            create_engine(&test_args(), Some("tokenspeed"), None)
                .unwrap()
                .engine_type(),
            "tokenspeed"
        );
        assert_eq!(
            create_engine(&test_args(), Some("xengine"), None)
                .unwrap()
                .engine_type(),
            "xengine"
        );
    }
}
