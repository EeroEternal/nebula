use std::collections::BTreeMap;
use std::time::Duration;

use async_trait::async_trait;
use tokio::process::Command;

use super::{
    configure_process_group, container_name, find_available_port, kill_process_group,
    parse_yaml_defaults, stop_docker_container_by_name, wait_engine_ready, Engine, EngineHandle,
    EngineProcess, EngineStartContext, HealthProbeOutcome,
};
use crate::util::now_ms;
use common::{EndpointLifecycleState, EndpointStats, EngineScrapeDiagnostics};

/// xengine-specific configuration extracted from Node CLI args.
#[derive(Debug, Clone)]
pub struct XEngineConfig {
    pub bin: String,
    pub cwd: String,
    pub host: String,
    pub docker_image: Option<String>,
    pub model_dir: String,
    pub tensor_parallel_size: Option<u32>,
    pub gpu_memory_utilization: Option<f32>,
    pub max_num_seqs: Option<u32>,
    pub worker_root: Option<String>,
}

pub struct XEngine {
    pub config: XEngineConfig,
}

impl XEngine {
    pub fn new(args: &crate::args::Args) -> Self {
        Self {
            config: XEngineConfig {
                bin: args.xengine_bin.clone(),
                cwd: args.xengine_cwd.clone(),
                host: args.xengine_host.clone(),
                docker_image: args.xengine_docker_image.clone(),
                model_dir: args.xengine_model_dir.clone(),
                tensor_parallel_size: args.xengine_tensor_parallel_size,
                gpu_memory_utilization: args.xengine_gpu_memory_utilization,
                max_num_seqs: args.xengine_max_num_seqs,
                worker_root: args.xengine_worker_root.clone(),
            },
        }
    }

    fn is_docker(&self) -> bool {
        self.config.docker_image.is_some()
    }

    /// Split `--xengine-bin` into executable + prefix args (default: `xe-server serve`).
    fn split_bin(&self) -> (String, Vec<String>) {
        let parts: Vec<&str> = self.config.bin.split_whitespace().collect();
        if parts.is_empty() {
            return ("xe-server".into(), vec!["serve".into()]);
        }
        let program = parts[0].to_string();
        let prefix = parts[1..].iter().map(|s| (*s).to_string()).collect();
        (program, prefix)
    }
}

/// Filter `ctx.extra_env` through the xengine allowlist (`XENGINE_*`, `FLASHINFER_*`,
/// `PRIMS_*`, `ASCEND_*`, `HCCL_*`) and reject control-character injection.
fn filter_xengine_extra_env(extra_env: Option<&BTreeMap<String, String>>) -> Vec<(String, String)> {
    let Some(map) = extra_env else {
        return Vec::new();
    };
    map.iter()
        .filter(|(k, v)| {
            common::is_allowed_engine_env_entry("xengine", map, k)
                && !v.contains('\n')
                && !v.contains('\r')
                && !v.contains('\0')
        })
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

/// Returns `false` when `XENGINE_BACKEND` explicitly selects a non-CUDA hardware
/// backend (`sail` for T-Head PPU-ZW810E, or `ascend` for Huawei Ascend NPU).
fn is_cuda_xengine_backend(extra_env: Option<&BTreeMap<String, String>>) -> bool {
    let Some(backend) = extra_env
        .and_then(|m| m.get("XENGINE_BACKEND"))
        .map(|s| s.trim().to_ascii_lowercase())
    else {
        return true;
    };
    !matches!(
        backend.as_str(),
        "sail" | "ascend" | "npu" | "ppu" | "dcu" | "hip" | "bw1000"
    )
}

/// Build `xe-server serve` CLI arguments from `EngineStartContext` and node defaults.
fn build_launch_args(
    cfg: &XEngineConfig,
    ctx: &EngineStartContext,
    yaml_served_model_name: Option<&str>,
    yaml_gpu_util: Option<f32>,
) -> Vec<String> {
    build_launch_args_with_kv_events(
        cfg,
        ctx,
        yaml_served_model_name,
        yaml_gpu_util,
        std::env::var("NEBULA_KV_EVENTS_ENDPOINT").ok().as_deref(),
    )
}

fn build_launch_args_with_kv_events(
    cfg: &XEngineConfig,
    ctx: &EngineStartContext,
    yaml_served_model_name: Option<&str>,
    yaml_gpu_util: Option<f32>,
    kv_events_endpoint: Option<&str>,
) -> Vec<String> {
    let mut xe_args: Vec<String> = Vec::new();
    if let Some(extra) = ctx.extra_args.as_ref() {
        xe_args.extend(extra.clone());
    }
    if !xe_args.iter().any(|a| a == "--served-model-name") {
        let served = yaml_served_model_name.unwrap_or(&ctx.model_uid);
        if !served.is_empty() {
            xe_args.push("--served-model-name".into());
            xe_args.push(served.to_string());
        }
    }
    // `xe-server serve` defaults `--world-size` to 8; always pin to the assigned
    // GPU slice count when `extra_args` did not already set `--world-size`.
    let tp_size = match ctx.gpu_indices.as_ref() {
        Some(indices) if !indices.is_empty() => Some(indices.len() as u32),
        _ => cfg.tensor_parallel_size,
    };
    if let Some(tp) = tp_size {
        if !xe_args.iter().any(|a| a == "--world-size") {
            xe_args.push("--world-size".into());
            xe_args.push(tp.to_string());
        }
    }
    let gpu_util = cfg.gpu_memory_utilization.or(yaml_gpu_util);
    if let Some(v) = gpu_util {
        if !xe_args.iter().any(|a| a == "--gpu-memory-utilization") {
            xe_args.push("--gpu-memory-utilization".into());
            xe_args.push(v.to_string());
        }
    }
    if let Some(v) = cfg.max_num_seqs {
        if !xe_args.iter().any(|a| a == "--max-seqs") {
            xe_args.push("--max-seqs".into());
            xe_args.push(v.to_string());
        }
    }
    if let Some(root) = cfg.worker_root.as_deref() {
        if !xe_args.iter().any(|a| a == "--worker-root") {
            xe_args.push("--worker-root".into());
            xe_args.push(root.to_string());
        }
    }
    if let Some(endpoint) = kv_events_endpoint.map(str::trim).filter(|s| !s.is_empty()) {
        if !xe_args.iter().any(|a| a == "--kv-events-endpoint") {
            xe_args.push("--kv-events-endpoint".into());
            xe_args.push(endpoint.to_string());
        }
        if !xe_args.iter().any(|a| a == "--kv-events-topic") {
            xe_args.push("--kv-events-topic".into());
            xe_args.push(format!("{}/{}", ctx.model_uid, ctx.replica_id));
        }
    }
    xe_args
}

#[async_trait]
impl Engine for XEngine {
    fn engine_type(&self) -> &str {
        "xengine"
    }

    fn capabilities(&self) -> common::EngineCapability {
        common::static_capability_xengine()
    }

    async fn start(&self, ctx: EngineStartContext) -> anyhow::Result<EngineHandle> {
        let cfg = parse_yaml_defaults(&ctx.engine_config_path).await;
        let model_tag = cfg
            .get("model")
            .cloned()
            .unwrap_or_else(|| ctx.model_name.clone());
        let served_model_name = cfg
            .get("served-model-name")
            .cloned()
            .or_else(|| cfg.get("served_model_name").cloned());
        let cfg_gpu_util: Option<f32> = cfg
            .get("gpu-memory-utilization")
            .or_else(|| cfg.get("gpu_memory_utilization"))
            .and_then(|s| s.parse::<f32>().ok());

        let selected_port = find_available_port(ctx.port, 64).await?;
        if selected_port != ctx.port {
            tracing::warn!(
                requested_port = ctx.port,
                selected_port,
                "requested port is busy, using another port"
            );
        }
        let base_url = format!("http://127.0.0.1:{}", selected_port);

        tracing::info!(
            replica_id=ctx.replica_id,
            port=selected_port,
            config=%ctx.engine_config_path,
            model=%model_tag,
            "starting xengine engine"
        );

        let xe_args = build_launch_args(
            &self.config,
            &ctx,
            served_model_name.as_deref(),
            cfg_gpu_util,
        );

        let policy_envs = filter_xengine_extra_env(ctx.extra_env.as_ref());
        let use_cuda = is_cuda_xengine_backend(ctx.extra_env.as_ref());

        let mut cmd;
        let process_kind;

        if let Some(image) = self.config.docker_image.as_deref() {
            let cname = container_name(&ctx.model_uid, ctx.replica_id);
            stop_docker_container_by_name(&cname).await;
            tokio::time::sleep(Duration::from_millis(500)).await;

            let gpu_device = if let Some(ref indices) = ctx.gpu_indices {
                let devs: Vec<String> = indices.iter().map(|i| i.to_string()).collect();
                format!("\"device={}\"", devs.join(","))
            } else {
                "all".to_string()
            };

            let container_model = if model_tag.starts_with(&self.config.model_dir) {
                model_tag.replacen(&self.config.model_dir, "/model", 1)
            } else {
                model_tag.clone()
            };

            tracing::info!(
                image=%image,
                container=%cname,
                gpu=%gpu_device,
                use_cuda,
                policy_env_count=policy_envs.len(),
                model=%container_model,
                "launching xengine via docker"
            );

            cmd = Command::new("docker");
            cmd.arg("run").arg("--name").arg(&cname);
            if use_cuda {
                cmd.arg("--gpus").arg(&gpu_device);
            }
            cmd.arg("-p")
                .arg(format!("{}:{}", selected_port, selected_port))
                .arg("-v")
                .arg(format!("{}:/model", self.config.model_dir))
                .arg("--ipc=host");

            cmd.arg("-e").arg("HF_HOME=/model/.cache/huggingface");
            cmd.arg("-e")
                .arg("TRANSFORMERS_CACHE=/model/.cache/huggingface");
            cmd.arg("-e").arg("XDG_CACHE_HOME=/model/.cache");
            cmd.arg("-e").arg("TRITON_CACHE_DIR=/model/.cache/triton");
            cmd.arg("-e")
                .arg("TORCHINDUCTOR_CACHE_DIR=/model/.cache/torchinductor");
            cmd.arg("-e")
                .arg("FLASHINFER_WORKSPACE_BASE=/model/.cache/flashinfer");
            for (k, v) in &policy_envs {
                cmd.arg("-e").arg(format!("{k}={v}"));
            }

            let (program, prefix_args) = self.split_bin();
            cmd.arg("--entrypoint").arg(&program).arg(image);
            for a in &prefix_args {
                cmd.arg(a);
            }
            cmd.arg("--model-dir")
                .arg(&container_model)
                .arg("--host")
                .arg("0.0.0.0")
                .arg("--port")
                .arg(selected_port.to_string());

            for a in &xe_args {
                cmd.arg(a);
            }

            process_kind = "docker";
        } else {
            let (program, prefix_args) = self.split_bin();

            tracing::info!(
                bin=%self.config.bin,
                use_cuda,
                policy_env_count=policy_envs.len(),
                "using xengine binary"
            );
            cmd = Command::new(&program);
            for a in &prefix_args {
                cmd.arg(a);
            }
            if use_cuda {
                if let Some(ref indices) = ctx.gpu_indices {
                    let devs: Vec<String> = indices.iter().map(|i| i.to_string()).collect();
                    cmd.env("CUDA_VISIBLE_DEVICES", devs.join(","));
                }
            }
            for (k, v) in &policy_envs {
                cmd.env(k, v);
            }
            cmd.current_dir(&self.config.cwd);
            cmd.arg("--model-dir")
                .arg(&model_tag)
                .arg("--host")
                .arg(&self.config.host)
                .arg("--port")
                .arg(selected_port.to_string());

            for a in &xe_args {
                cmd.arg(a);
            }

            configure_process_group(&mut cmd);
            process_kind = "local";
        }

        let mut child = cmd.spawn()?;

        let ready = tokio::select! {
            r = wait_engine_ready(&base_url, ctx.ready_timeout) => r,
            status = child.wait() => {
                let status = status?;
                anyhow::bail!("xengine exited early: {status}");
            }
        }?;

        let process = if process_kind == "docker" {
            let cname = container_name(&ctx.model_uid, ctx.replica_id);
            EngineProcess::DockerContainer {
                name: cname,
                wait_child: child,
            }
        } else {
            EngineProcess::Child(child)
        };

        Ok(EngineHandle {
            base_url,
            engine_model: ready,
            process,
        })
    }

    async fn try_reuse(&self, ctx: &EngineStartContext) -> Option<EngineHandle> {
        if !self.is_docker() {
            return None;
        }

        let name = container_name(&ctx.model_uid, ctx.replica_id);

        let output = Command::new("docker")
            .args([
                "inspect",
                "-f",
                "{{.State.Running}} {{range .NetworkSettings.Ports}}{{(index . 0).HostPort}}{{end}}",
                &name,
            ])
            .output()
            .await
            .ok()?;

        if !output.status.success() {
            return None;
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stdout = stdout.trim();
        if !stdout.starts_with("true ") {
            tracing::info!(%name, "container exists but not running, will recreate");
            return None;
        }

        let port_str = stdout.strip_prefix("true ")?.trim();
        let port: u16 = port_str.parse().ok()?;
        let base_url = format!("http://127.0.0.1:{}", port);

        let http = common::health_http_client().ok()?;

        // Both `/health` AND `/v1/models` must return 2xx: during `Draining`,
        // xengine keeps `/health == 200` (so heartbeat continues scraping pending_requests)
        // while `/v1/models` returns `503` specifically to prevent `try_reuse` from
        // attaching to an exiting container.
        let health_url = format!("{}/health", base_url);
        let models_url = format!("{}/v1/models", base_url);
        let health_ok = http
            .get(&health_url)
            .send()
            .await
            .is_ok_and(|resp| resp.status().is_success());
        if !health_ok {
            tracing::info!(%name, "container running but /health not ready, will recreate");
            return None;
        }
        let engine_model = match http.get(&models_url).send().await {
            Ok(resp) if resp.status().is_success() => {
                let v: serde_json::Value = resp.json().await.unwrap_or(serde_json::Value::Null);
                v.get("data")
                    .and_then(|d| d.get(0))
                    .and_then(|m| m.get("id"))
                    .and_then(|id| id.as_str())
                    .unwrap_or_default()
                    .to_string()
            }
            _ => {
                tracing::info!(%name, "container draining or /v1/models unavailable, will recreate");
                return None;
            }
        };
        if engine_model.is_empty() {
            return None;
        }

        tracing::info!(%name, %base_url, "reusing existing healthy xengine container");
        let wait_child = Command::new("docker")
            .args(["wait", &name])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .ok()?;

        Some(EngineHandle {
            base_url,
            engine_model,
            process: EngineProcess::DockerContainer {
                name: name.clone(),
                wait_child,
            },
        })
    }

    async fn stop(&self, handle: &mut EngineHandle) -> anyhow::Result<()> {
        match &mut handle.process {
            EngineProcess::Child(child) => {
                kill_process_group(child, Duration::from_secs(10)).await?;
            }
            EngineProcess::DockerContainer { name, wait_child } => {
                tracing::info!(%name, "stopping xengine docker container");
                let _ = Command::new("docker")
                    .args(["stop", "-t", "10", name])
                    .output()
                    .await;
                let _ = Command::new("docker")
                    .args(["rm", "-f", name])
                    .output()
                    .await;
                let _ = wait_child.kill().await;
            }
            EngineProcess::External => {}
        }
        Ok(())
    }

    async fn health_check(&self, handle: &EngineHandle) -> bool {
        self.probe_lifecycle(handle).await.ready_ok
    }

    async fn probe_lifecycle(&self, handle: &EngineHandle) -> HealthProbeOutcome {
        let http = common::health_http_client().unwrap_or_default();
        probe_xengine_readiness(&http, &handle.base_url, health_generate_enabled()).await
    }

    async fn scrape_stats(
        &self,
        http: &reqwest::Client,
        handle: &EngineHandle,
        model_uid: &str,
        replica_id: u32,
    ) -> super::ScrapeResult {
        scrape_xengine_stats(http, &handle.base_url, model_uid, replica_id).await
    }

    async fn try_restart(
        &self,
        handle: &mut EngineHandle,
        ctx: &EngineStartContext,
    ) -> anyhow::Result<()> {
        match &handle.process {
            EngineProcess::DockerContainer { name, .. } => {
                if super::container::docker_container_running(name).await {
                    tracing::warn!(%name, "attempting xengine docker restart");
                    let status = Command::new("docker")
                        .args(["restart", "-t", "10", name])
                        .status()
                        .await?;
                    if !status.success() {
                        anyhow::bail!("docker restart failed for {name}");
                    }
                    Ok(())
                } else {
                    tracing::warn!(
                        %name,
                        model_uid=%ctx.model_uid,
                        replica_id=ctx.replica_id,
                        "container missing or stopped; recreating via stop+start"
                    );
                    self.stop(handle).await?;
                    *handle = self.start(ctx.clone()).await?;
                    Ok(())
                }
            }
            EngineProcess::Child(_) => {
                tracing::warn!(
                    model_uid=%ctx.model_uid,
                    replica_id=ctx.replica_id,
                    "restarting local xengine via stop+start (process group)"
                );
                self.stop(handle).await?;
                *handle = self.start(ctx.clone()).await?;
                Ok(())
            }
            EngineProcess::External => {
                anyhow::bail!("cannot restart external engine")
            }
        }
    }
}

pub use common::engine_metrics::parse_xengine_metrics_text;

/// Whether optional `/health_generate` probes are enabled (`NEBULA_XENGINE_HEALTH_GENERATE=1|true`).
pub fn health_generate_enabled() -> bool {
    std::env::var("NEBULA_XENGINE_HEALTH_GENERATE")
        .map(|v| {
            let trimmed = v.trim();
            trimmed == "1" || trimmed.eq_ignore_ascii_case("true")
        })
        .unwrap_or(false)
}

/// Probe XEngine `/ready` (falling back to `/health` on 404 for older builds) and
/// optionally `/health_generate` to determine the tiered `EndpointLifecycleState`.
///
/// If `/health_generate` returns 404 or 405, it is treated as unsupported (`None`)
/// so older XEngine builds remain unaffected. A 5xx/timeout on `/health_generate`
/// while `/ready` succeeds transitions the endpoint to `Degraded` rather than `Faulted`.
pub async fn probe_xengine_readiness(
    http: &reqwest::Client,
    base_url: &str,
    check_health_generate: bool,
) -> HealthProbeOutcome {
    let base = base_url.trim_end_matches('/');
    let ready_url = format!("{base}/ready");
    let ready_ok = match http.get(&ready_url).send().await {
        Ok(resp) if resp.status().is_success() => true,
        Ok(resp) if resp.status() == reqwest::StatusCode::NOT_FOUND => {
            let health_url = format!("{base}/health");
            http.get(&health_url)
                .send()
                .await
                .is_ok_and(|r| r.status().is_success())
        }
        Ok(_) | Err(_) => false,
    };

    if !ready_ok {
        return HealthProbeOutcome::faulted("xengine /ready probe failed");
    }

    if !check_health_generate {
        return HealthProbeOutcome::ready();
    }

    let gen_url = format!("{base}/health_generate");
    match http.get(&gen_url).send().await {
        Ok(resp) if resp.status().is_success() => HealthProbeOutcome {
            ready_ok: true,
            generate_ok: Some(true),
            lifecycle_state: EndpointLifecycleState::Ready,
            detail: None,
        },
        Ok(resp)
            if matches!(
                resp.status(),
                reqwest::StatusCode::NOT_FOUND | reqwest::StatusCode::METHOD_NOT_ALLOWED
            ) =>
        {
            HealthProbeOutcome {
                ready_ok: true,
                generate_ok: None,
                lifecycle_state: EndpointLifecycleState::Ready,
                detail: None,
            }
        }
        Ok(resp) => HealthProbeOutcome {
            ready_ok: true,
            generate_ok: Some(false),
            lifecycle_state: EndpointLifecycleState::Degraded,
            detail: Some(format!("/health_generate returned {}", resp.status())),
        },
        Err(err) => HealthProbeOutcome {
            ready_ok: true,
            generate_ok: Some(false),
            lifecycle_state: EndpointLifecycleState::Degraded,
            detail: Some(format!("/health_generate probe error: {err}")),
        },
    }
}

/// Combine probe lifecycle state with scraped workload/diagnostic degradation signals
/// (`triton_recompilations > 0` or `kv_ledger_quarantined_pages > 0`).
pub fn evaluate_endpoint_lifecycle(
    base_state: EndpointLifecycleState,
    base_detail: Option<String>,
    stats: Option<&EndpointStats>,
    diag: Option<&EngineScrapeDiagnostics>,
) -> (EndpointLifecycleState, Option<String>) {
    if !matches!(
        base_state,
        EndpointLifecycleState::Ready | EndpointLifecycleState::Degraded
    ) {
        return (base_state, base_detail);
    }

    let mut reasons = Vec::new();
    if let Some(d) = base_detail.filter(|s| !s.is_empty()) {
        reasons.push(d);
    }

    let triton_recompilations = stats
        .and_then(|s| s.workload.as_ref())
        .and_then(|w| w.triton_recompilations)
        .or_else(|| diag.and_then(|d| d.triton_recompilations))
        .unwrap_or(0);
    if triton_recompilations > 0 {
        reasons.push(format!("triton_recompilations={triton_recompilations}"));
    }

    let quarantined_pages = stats
        .and_then(|s| s.workload.as_ref())
        .and_then(|w| w.kv_ledger_quarantined_pages)
        .or_else(|| diag.and_then(|d| d.kv_ledger_quarantined_pages))
        .unwrap_or(0);
    if quarantined_pages > 0 {
        reasons.push(format!("kv_ledger_quarantined_pages={quarantined_pages}"));
    }

    if base_state == EndpointLifecycleState::Degraded || !reasons.is_empty() {
        let detail = (!reasons.is_empty()).then(|| reasons.join(", "));
        (EndpointLifecycleState::Degraded, detail)
    } else {
        (EndpointLifecycleState::Ready, None)
    }
}

pub async fn scrape_xengine_stats(
    http: &reqwest::Client,
    base_url: &str,
    model_uid: &str,
    replica_id: u32,
) -> super::ScrapeResult {
    let url = format!("{}/metrics", base_url.trim_end_matches('/'));
    let text = match http.get(&url).send().await {
        Ok(resp) => {
            if resp.status() == reqwest::StatusCode::NOT_FOUND {
                tracing::debug!(%base_url, "xengine /metrics not exposed");
                return Err(super::ScrapeError::NotAvailable);
            }
            if !resp.status().is_success() {
                tracing::debug!(status=%resp.status(), %base_url, "xengine metrics HTTP error");
                return Err(super::ScrapeError::Unreachable);
            }
            match resp.text().await {
                Ok(t) => t,
                Err(e) => {
                    tracing::debug!(error=%e, %base_url, "failed to read xengine metrics body");
                    return Err(super::ScrapeError::ParseFailed);
                }
            }
        }
        Err(e) => {
            tracing::debug!(error=%e, %base_url, "failed to scrape xengine metrics");
            if e.is_timeout() {
                return Err(super::ScrapeError::Timeout);
            }
            return Err(super::ScrapeError::Unreachable);
        }
    };

    let ts_ms = now_ms();
    let stats = parse_xengine_metrics_text(&text, model_uid, replica_id, ts_ms);
    super::telemetry::enqueue(base_url, &stats);
    let diag = common::parse_engine_scrape_diagnostics(Some("xengine"), &text);
    if let Some(tau) = diag.spec_decode_mean_acceptance_length {
        tracing::debug!(
            model_uid = %model_uid,
            replica_id,
            spec_decode_mean_acceptance_length = tau,
            "scraped speculative decoding acceptance length"
        );
    }
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_launch_args_pins_single_gpu_world_size_and_served_model() {
        let cfg = XEngineConfig {
            bin: "xe-server serve".into(),
            cwd: ".".into(),
            host: "0.0.0.0".into(),
            docker_image: None,
            model_dir: "/DATA/Model".into(),
            tensor_parallel_size: None,
            gpu_memory_utilization: Some(0.9),
            max_num_seqs: Some(64),
            worker_root: Some("/model/xengine/worker".into()),
        };
        let ctx = EngineStartContext {
            model_uid: "qwen3.5-35b".into(),
            model_name: "/models/Qwen3.5-35B-A3B".into(),
            replica_id: 0,
            port: 18080,
            gpu_indices: Some(vec![3]),
            engine_config_path: "/nonexistent.yaml".into(),
            extra_args: None,
            extra_env: None,
            ready_timeout: Duration::from_secs(60),
            role: common::ReplicaRole::Mixed,
        };
        let args = build_launch_args(&cfg, &ctx, None, None);
        assert!(args
            .windows(2)
            .any(|w| w == ["--served-model-name", "qwen3.5-35b"]));
        assert!(args.windows(2).any(|w| w == ["--world-size", "1"]));
        assert!(args
            .windows(2)
            .any(|w| w == ["--gpu-memory-utilization", "0.9"]));
        assert!(args.windows(2).any(|w| w == ["--max-seqs", "64"]));
        assert!(args
            .windows(2)
            .any(|w| w == ["--worker-root", "/model/xengine/worker"]));
        assert!(!args.iter().any(|a| a == "--enable-metrics"));
    }

    #[test]
    fn build_launch_args_injects_kv_events_endpoint_and_topic() {
        let cfg = XEngineConfig {
            bin: "xe-server serve".into(),
            cwd: ".".into(),
            host: "0.0.0.0".into(),
            docker_image: None,
            model_dir: "/DATA/Model".into(),
            tensor_parallel_size: None,
            gpu_memory_utilization: None,
            max_num_seqs: None,
            worker_root: None,
        };
        let ctx = EngineStartContext {
            model_uid: "dsv41".into(),
            model_name: "/models/DeepSeek-V4.1".into(),
            replica_id: 2,
            port: 18080,
            gpu_indices: Some(vec![0, 1]),
            engine_config_path: "/nonexistent.yaml".into(),
            extra_args: None,
            extra_env: None,
            ready_timeout: Duration::from_secs(60),
            role: common::ReplicaRole::Mixed,
        };
        let args =
            build_launch_args_with_kv_events(&cfg, &ctx, None, None, Some("tcp://127.0.0.1:5557"));
        assert!(args
            .windows(2)
            .any(|w| w == ["--kv-events-endpoint", "tcp://127.0.0.1:5557"]));
        assert!(args
            .windows(2)
            .any(|w| w == ["--kv-events-topic", "dsv41/2"]));
    }

    #[test]
    fn xengine_worker_root_cli_flag_parses_cleanly() {
        use clap::Parser;
        let parsed = crate::args::Args::try_parse_from([
            "nebula-node",
            "--xengine-worker-root",
            "/opt/worker",
        ])
        .unwrap();
        assert_eq!(parsed.xengine_worker_root.as_deref(), Some("/opt/worker"));
    }

    #[test]
    fn filters_evolith_xengine_policy_env_and_detects_non_cuda_backends() {
        let mut env = BTreeMap::new();
        env.insert("XENGINE_BACKEND".into(), "sail".into());
        env.insert("XENGINE_SAIL_MOE_EXPERTS".into(), "fused".into());
        env.insert(
            "PRIMS_FMHA_ENABLE_CROSS_TILE_SCORE_RECYCLING".into(),
            "0".into(),
        );
        env.insert("LD_PRELOAD".into(), "/evil.so".into());
        env.insert("XENGINE_BAD_VAL".into(), "1\nINJECT=1".into());

        let filtered = filter_xengine_extra_env(Some(&env));
        assert!(filtered
            .iter()
            .any(|(k, v)| k == "XENGINE_BACKEND" && v == "sail"));
        assert!(filtered
            .iter()
            .any(|(k, v)| k == "XENGINE_SAIL_MOE_EXPERTS" && v == "fused"));
        assert!(!filtered.iter().any(|(k, _)| k == "LD_PRELOAD"));
        assert!(!filtered.iter().any(|(k, _)| k == "XENGINE_BAD_VAL"));
        assert!(!is_cuda_xengine_backend(Some(&env)));
        env.insert("XENGINE_BACKEND".into(), "dcu".into());
        assert!(!is_cuda_xengine_backend(Some(&env)));
        assert!(is_cuda_xengine_backend(None));
    }

    #[test]
    fn evaluate_lifecycle_surfaces_triton_recompilations_and_quarantined_pages_as_degraded() {
        let clean = parse_xengine_metrics_text(
            "xengine:num_requests_waiting 0\nxengine:num_requests_running 0\n",
            "m",
            0,
            100,
        );
        let (st, detail) =
            evaluate_endpoint_lifecycle(EndpointLifecycleState::Ready, None, Some(&clean), None);
        assert_eq!(st, EndpointLifecycleState::Ready);
        assert!(detail.is_none());

        let degraded_stats = parse_xengine_metrics_text(
            "xengine:num_requests_waiting 0\n\
             xengine:num_requests_running 1\n\
             xengine:triton_recompilations 2\n\
             xengine:kv_ledger_pages{state=\"quarantined\"} 5\n",
            "m",
            0,
            100,
        );
        let (st, detail) = evaluate_endpoint_lifecycle(
            EndpointLifecycleState::Ready,
            None,
            Some(&degraded_stats),
            None,
        );
        assert_eq!(st, EndpointLifecycleState::Degraded);
        let msg = detail.unwrap();
        assert!(msg.contains("triton_recompilations=2"), "{msg}");
        assert!(msg.contains("kv_ledger_quarantined_pages=5"), "{msg}");
    }

    #[tokio::test]
    async fn probe_xengine_readiness_handles_health_generate_and_legacy_fallback() {
        use axum::{http::StatusCode, routing::get, Router};
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        let gen_ok = Arc::new(AtomicBool::new(true));
        let gen_flag = gen_ok.clone();
        let app = Router::new()
            .route("/ready", get(|| async { StatusCode::OK }))
            .route(
                "/health_generate",
                get(move || {
                    let ok = gen_flag.load(Ordering::SeqCst);
                    async move {
                        if ok {
                            StatusCode::OK
                        } else {
                            StatusCode::SERVICE_UNAVAILABLE
                        }
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        let ok_res = probe_xengine_readiness(&client, &base, true).await;
        assert!(ok_res.ready_ok);
        assert_eq!(ok_res.generate_ok, Some(true));
        assert_eq!(ok_res.lifecycle_state, EndpointLifecycleState::Ready);

        gen_ok.store(false, Ordering::SeqCst);
        let deg_res = probe_xengine_readiness(&client, &base, true).await;
        assert!(deg_res.ready_ok);
        assert_eq!(deg_res.generate_ok, Some(false));
        assert_eq!(deg_res.lifecycle_state, EndpointLifecycleState::Degraded);
        assert!(deg_res.detail.is_some());

        server.abort();

        // Legacy server exposing only /health (no /ready, no /health_generate).
        let legacy_app = Router::new().route("/health", get(|| async { StatusCode::OK }));
        let listener2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base2 = format!("http://{}", listener2.local_addr().unwrap());
        let server2 = tokio::spawn(async move { axum::serve(listener2, legacy_app).await });

        let legacy_res = probe_xengine_readiness(&client, &base2, true).await;
        assert!(legacy_res.ready_ok);
        assert_eq!(legacy_res.generate_ok, None);
        assert_eq!(legacy_res.lifecycle_state, EndpointLifecycleState::Ready);
        server2.abort();
    }
}
