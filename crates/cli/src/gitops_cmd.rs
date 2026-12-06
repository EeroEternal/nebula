use std::collections::HashMap;
use std::path::Path;

use common::{
    HardwarePool, ModelDeployment, ModelLoadRequest, ModelSlo, NodeStatus, SpeculativeMethod,
};
use meta::{MetaStore, MetaStoreHandle};
use reqwest::Client;
use serde::{Deserialize, Serialize};

use crate::args::OutputFormat;
use crate::client::auth;
use crate::error::{ensure_success, CliError, CliResult};
use crate::node_cmd::wait_for_ready_replicas;

/// Multi-resource declarative cluster manifest (`nebula plan -f` / `nebula apply -f`).
/// Supports both YAML (`.yaml`/`.yml`) and JSON (`.json`), and gracefully falls back
/// to legacy single-model `ModelLoadRequest` JSON manifests.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ClusterManifest {
    #[serde(default = "default_api_version")]
    pub api_version: String,
    #[serde(default)]
    pub pools: Vec<HardwarePool>,
    #[serde(default)]
    pub slos: Vec<ModelSlo>,
    #[serde(default)]
    pub models: Vec<ModelLoadRequest>,
}

fn default_api_version() -> String {
    "nebula/v1".to_string()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum PlanAction {
    Create,
    Update,
    Unchanged,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanItem {
    pub kind: String,
    pub id: String,
    pub action: PlanAction,
    pub summary: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CapacityPrecheck {
    pub total_gpus: usize,
    pub total_vram_mb: u64,
    pub free_vram_mb: u64,
    pub requested_gpu_delta: i64,
    pub sufficient: bool,
    pub note: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanReport {
    pub api_version: String,
    pub changes: Vec<PlanItem>,
    pub create_count: usize,
    pub update_count: usize,
    pub unchanged_count: usize,
    pub capacity: CapacityPrecheck,
}

/// Parse Evolith `export-nebula` `extra_args` & `env` fields into a typed `ModelConfig`.
fn hydrate_evolith_bundle_into_config(
    val: &serde_json::Value,
    req: &mut ModelLoadRequest,
) -> CliResult<()> {
    let mut cfg = req.config.clone().unwrap_or_default();

    if let Some(env_obj) = val.get("env").and_then(|v| v.as_object()) {
        let mut map = cfg.extra_env.take().unwrap_or_default();
        for (k, v) in env_obj {
            let val_str = match v {
                serde_json::Value::String(s) => s.clone(),
                serde_json::Value::Number(n) => n.to_string(),
                serde_json::Value::Bool(b) => if *b { "1" } else { "0" }.to_string(),
                other => other.to_string(),
            };
            map.insert(k.clone(), val_str);
        }
        if !map.is_empty() {
            cfg.extra_env = Some(map);
        }
    }

    if let Some(args) = val.get("extra_args").and_then(|v| v.as_array()) {
        let strs: Vec<&str> = args.iter().filter_map(|a| a.as_str()).collect();
        let mut spec = cfg.speculative_config.clone().unwrap_or_default();
        let mut spec_touched = false;
        let mut i = 0;
        while i < strs.len() {
            match strs[i] {
                "--world-size" | "--tensor-parallel-size" | "--tp" if i + 1 < strs.len() => {
                    if let Ok(n) = strs[i + 1].parse::<u32>() {
                        cfg.tensor_parallel_size = Some(n);
                    }
                    i += 2;
                }
                "--page-block-tokens" | "--block-size" if i + 1 < strs.len() => {
                    if let Ok(n) = strs[i + 1].parse::<u32>() {
                        cfg.block_size = Some(n);
                    }
                    i += 2;
                }
                "--max-prefill-chunk" if i + 1 < strs.len() => {
                    if let Ok(n) = strs[i + 1].parse::<u32>() {
                        cfg.max_prefill_chunk = Some(n);
                    }
                    i += 2;
                }
                "--max-seqs" | "--max-num-seqs" if i + 1 < strs.len() => {
                    if let Ok(n) = strs[i + 1].parse::<u32>() {
                        cfg.max_num_seqs = Some(n);
                    }
                    i += 2;
                }
                "--max-step-tokens" | "--max-num-batched-tokens" if i + 1 < strs.len() => {
                    if let Ok(n) = strs[i + 1].parse::<u32>() {
                        cfg.max_num_batched_tokens = Some(n);
                    }
                    i += 2;
                }
                "--max-model-len" if i + 1 < strs.len() => {
                    if let Ok(n) = strs[i + 1].parse::<u32>() {
                        cfg.max_model_len = Some(n);
                    }
                    i += 2;
                }
                "--gpu-memory-utilization" if i + 1 < strs.len() => {
                    if let Ok(v) = strs[i + 1].parse::<f32>() {
                        cfg.gpu_memory_utilization = Some(v);
                    }
                    i += 2;
                }
                "--kv-cache-dtype" if i + 1 < strs.len() => {
                    cfg.kv_cache_dtype = Some(strs[i + 1].to_string());
                    i += 2;
                }
                "--tokenizer-mode" if i + 1 < strs.len() => {
                    cfg.tokenizer_mode = Some(strs[i + 1].to_string());
                    i += 2;
                }
                "--enable-prefix-caching" => {
                    cfg.enable_prefix_caching = Some(true);
                    i += 1;
                }
                "--no-enable-prefix-caching" => {
                    cfg.enable_prefix_caching = Some(false);
                    i += 1;
                }
                "--speculative-method" if i + 1 < strs.len() => {
                    let parsed = match strs[i + 1].to_ascii_lowercase().as_str() {
                        "dspark" => Some(SpeculativeMethod::Dspark),
                        "mtp" => Some(SpeculativeMethod::Mtp),
                        "ngram" => Some(SpeculativeMethod::Ngram),
                        "dfly2" => Some(SpeculativeMethod::Dfly2),
                        "dflash2" => Some(SpeculativeMethod::Dflash2),
                        "draft_model" => Some(SpeculativeMethod::DraftModel),
                        "none" => None,
                        other => {
                            return Err(CliError::general(format!(
                                "unsupported speculative method '{other}' in Evolith extra_args"
                            )));
                        }
                    };
                    spec.method = parsed;
                    spec_touched = parsed.is_some();
                    i += 2;
                }
                "--num-speculative-tokens" if i + 1 < strs.len() => {
                    if let Ok(k) = strs[i + 1].parse::<u32>() {
                        spec.num_speculative_tokens = Some(k);
                        spec_touched = true;
                    }
                    i += 2;
                }
                _ => {
                    i += 1;
                }
            }
        }
        if spec_touched && spec.method.is_some() {
            cfg.speculative_config = Some(spec);
        }
    }

    // Validate translated config against Nebula's engine capability & env allowlist.
    common::validate_engine_and_config(req.engine_type.as_deref(), Some(&cfg))
        .map_err(|e| CliError::general(format!("invalid Evolith/model config: {e}")))?;

    if cfg.tensor_parallel_size.is_some()
        || cfg.block_size.is_some()
        || cfg.max_prefill_chunk.is_some()
        || cfg.max_num_seqs.is_some()
        || cfg.max_num_batched_tokens.is_some()
        || cfg.max_model_len.is_some()
        || cfg.gpu_memory_utilization.is_some()
        || cfg.kv_cache_dtype.is_some()
        || cfg.tokenizer_mode.is_some()
        || cfg.enable_prefix_caching.is_some()
        || cfg.speculative_config.is_some()
        || cfg.extra_env.as_ref().is_some_and(|m| !m.is_empty())
    {
        req.config = Some(cfg);
    }
    Ok(())
}

/// Parse a YAML or JSON manifest string into a `ClusterManifest`.
/// Supports:
/// 1. Multi-resource `ClusterManifest` (YAML/JSON)
/// 2. Legacy single-model `ModelLoadRequest` (JSON/YAML)
/// 3. Evolith `export-nebula` deployment bundle (`nebula-deployment.json` with `extra_args` & `env`)
pub fn parse_manifest_str(raw: &str, path_hint: Option<&Path>) -> CliResult<ClusterManifest> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CliError::general("manifest is empty"));
    }

    let is_yaml = path_hint
        .and_then(|p| p.extension())
        .and_then(|e| e.to_str())
        .is_some_and(|e| matches!(e.to_ascii_lowercase().as_str(), "yaml" | "yml"))
        || !trimmed.starts_with('{');

    let value: serde_json::Value = if is_yaml {
        let yaml_val: serde_yaml::Value = serde_yaml::from_str(trimmed)
            .map_err(|e| CliError::general(format!("failed to parse YAML manifest: {e}")))?;
        serde_json::to_value(yaml_val)
            .map_err(|e| CliError::general(format!("failed to convert YAML manifest: {e}")))?
    } else {
        serde_json::from_str(trimmed)
            .map_err(|e| CliError::general(format!("failed to parse JSON manifest: {e}")))?
    };

    // Legacy single-model `ModelLoadRequest` or Evolith `export-nebula` bundle compatibility.
    if value.get("model_uid").is_some()
        && value.get("models").is_none()
        && value.get("pools").is_none()
        && value.get("slos").is_none()
    {
        let mut req: ModelLoadRequest = serde_json::from_value(value.clone()).map_err(|e| {
            CliError::general(format!("invalid single-model ModelLoadRequest: {e}"))
        })?;
        if value.get("env").is_some() || value.get("extra_args").is_some() {
            hydrate_evolith_bundle_into_config(&value, &mut req)?;
        }
        return Ok(ClusterManifest {
            api_version: default_api_version(),
            pools: Vec::new(),
            slos: Vec::new(),
            models: vec![req],
        });
    }

    let manifest: ClusterManifest = serde_json::from_value(value)
        .map_err(|e| CliError::general(format!("invalid ClusterManifest: {e}")))?;
    // Validate each model's config (including allowlisted extra_env).
    for req in &manifest.models {
        if req.config.is_some() {
            common::validate_engine_and_config(req.engine_type.as_deref(), req.config.as_ref())
                .map_err(|e| {
                    CliError::general(format!("invalid config for model '{}': {e}", req.model_uid))
                })?;
        }
    }
    Ok(manifest)
}

/// Diff desired `ClusterManifest` against live MetaStore state and run GPU capacity pre-check.
pub async fn compute_plan(
    manifest: &ClusterManifest,
    meta_endpoints: &[String],
) -> CliResult<PlanReport> {
    let store = MetaStoreHandle::connect(meta_endpoints).await?;

    // Current pools
    let mut existing_pools: HashMap<String, HardwarePool> = HashMap::new();
    for (_k, v, _) in store.list_prefix("/pools/").await.unwrap_or_default() {
        if let Ok(p) = serde_json::from_slice::<HardwarePool>(&v) {
            existing_pools.insert(p.pool_id.clone(), p);
        }
    }

    // Current SLOs
    let mut existing_slos: HashMap<String, ModelSlo> = HashMap::new();
    for (_k, v, _) in store.list_prefix("/slos/").await.unwrap_or_default() {
        if let Ok(s) = serde_json::from_slice::<ModelSlo>(&v) {
            existing_slos.insert(s.model_uid.clone(), s);
        }
    }

    // Current deployments
    let mut existing_models: HashMap<String, ModelDeployment> = HashMap::new();
    for (_k, v, _) in store.list_prefix("/deployments/").await.unwrap_or_default() {
        if let Ok(d) = serde_json::from_slice::<ModelDeployment>(&v) {
            existing_models.insert(d.model_uid.clone(), d);
        }
    }

    // Live node GPU capacity
    let mut total_gpus = 0usize;
    let mut total_vram_mb = 0u64;
    let mut used_vram_mb = 0u64;
    for (k, v, _) in store.list_prefix("/nodes/").await.unwrap_or_default() {
        if !k.ends_with("/status") {
            continue;
        }
        if let Ok(ns) = serde_json::from_slice::<NodeStatus>(&v) {
            for g in &ns.gpus {
                total_gpus += 1;
                total_vram_mb = total_vram_mb.saturating_add(g.memory_total_mb);
                used_vram_mb = used_vram_mb.saturating_add(g.memory_used_mb);
            }
        }
    }
    let free_vram_mb = total_vram_mb.saturating_sub(used_vram_mb);

    let mut changes = Vec::new();
    let mut requested_gpu_delta: i64 = 0;

    // 1. HardwarePools
    for pool in &manifest.pools {
        match existing_pools.get(&pool.pool_id) {
            None => changes.push(PlanItem {
                kind: "HardwarePool".into(),
                id: pool.pool_id.clone(),
                action: PlanAction::Create,
                summary: format!(
                    "create pool '{}' (nodes={})",
                    pool.display_name,
                    pool.node_ids.len()
                ),
            }),
            Some(cur) if cur == pool => changes.push(PlanItem {
                kind: "HardwarePool".into(),
                id: pool.pool_id.clone(),
                action: PlanAction::Unchanged,
                summary: "in sync".into(),
            }),
            Some(cur) => changes.push(PlanItem {
                kind: "HardwarePool".into(),
                id: pool.pool_id.clone(),
                action: PlanAction::Update,
                summary: format!(
                    "nodes {} -> {}, schedulable {} -> {}",
                    cur.node_ids.len(),
                    pool.node_ids.len(),
                    cur.schedulable,
                    pool.schedulable
                ),
            }),
        }
    }

    // 2. SLOs
    for slo in &manifest.slos {
        match existing_slos.get(&slo.model_uid) {
            None => changes.push(PlanItem {
                kind: "ModelSlo".into(),
                id: slo.model_uid.clone(),
                action: PlanAction::Create,
                summary: format!(
                    "create SLO (ttft_p95={:?}ms, avail={:?})",
                    slo.ttft_p95_ms, slo.availability_target
                ),
            }),
            Some(cur)
                if cur.availability_target == slo.availability_target
                    && cur.ttft_p95_ms == slo.ttft_p95_ms
                    && cur.tpot_p95_ms == slo.tpot_p95_ms
                    && cur.latency_p95_ms == slo.latency_p95_ms
                    && cur.throughput_tps == slo.throughput_tps
                    && cur.window == slo.window =>
            {
                changes.push(PlanItem {
                    kind: "ModelSlo".into(),
                    id: slo.model_uid.clone(),
                    action: PlanAction::Unchanged,
                    summary: "in sync".into(),
                })
            }
            Some(_) => changes.push(PlanItem {
                kind: "ModelSlo".into(),
                id: slo.model_uid.clone(),
                action: PlanAction::Update,
                summary: format!(
                    "update SLO (ttft_p95={:?}ms, avail={:?})",
                    slo.ttft_p95_ms, slo.availability_target
                ),
            }),
        }
    }

    // 3. Models
    for req in &manifest.models {
        let gpus_per_replica = req
            .config
            .as_ref()
            .and_then(|c| c.tensor_parallel_size)
            .unwrap_or(1)
            .max(1) as i64;
        let desired_gpus = (req.replicas as i64).saturating_mul(gpus_per_replica);

        match existing_models.get(&req.model_uid) {
            None => {
                requested_gpu_delta += desired_gpus;
                changes.push(PlanItem {
                    kind: "Model".into(),
                    id: req.model_uid.clone(),
                    action: PlanAction::Create,
                    summary: format!(
                        "load '{}' (replicas={}, gpus_est={})",
                        req.model_name, req.replicas, desired_gpus
                    ),
                });
            }
            Some(cur) => {
                let cur_gpus = (cur.replicas as i64).saturating_mul(gpus_per_replica);
                if cur.replicas == req.replicas {
                    changes.push(PlanItem {
                        kind: "Model".into(),
                        id: req.model_uid.clone(),
                        action: PlanAction::Unchanged,
                        summary: format!("replicas={} in sync", cur.replicas),
                    });
                } else {
                    requested_gpu_delta += desired_gpus - cur_gpus;
                    changes.push(PlanItem {
                        kind: "Model".into(),
                        id: req.model_uid.clone(),
                        action: PlanAction::Update,
                        summary: format!("replicas {} -> {}", cur.replicas, req.replicas),
                    });
                }
            }
        }
    }

    let create_count = changes
        .iter()
        .filter(|c| c.action == PlanAction::Create)
        .count();
    let update_count = changes
        .iter()
        .filter(|c| c.action == PlanAction::Update)
        .count();
    let unchanged_count = changes
        .iter()
        .filter(|c| c.action == PlanAction::Unchanged)
        .count();

    let (sufficient, note) = if requested_gpu_delta <= 0 {
        (
            true,
            "No additional GPUs required for this plan.".to_string(),
        )
    } else if total_gpus == 0 {
        (
            false,
            format!(
                "Plan requires +{requested_gpu_delta} GPU(s), but 0 GPU nodes are currently registered in MetaStore."
            ),
        )
    } else if (requested_gpu_delta as usize) <= total_gpus {
        (
            true,
            format!(
                "Cluster reports {total_gpus} GPU(s) ({free_vram_mb}/{total_vram_mb} MB VRAM free) for +{requested_gpu_delta} requested GPU(s)."
            ),
        )
    } else {
        (
            false,
            format!(
                "Insufficient GPUs: plan requires +{requested_gpu_delta} GPU(s), cluster has {total_gpus} total."
            ),
        )
    };

    Ok(PlanReport {
        api_version: manifest.api_version.clone(),
        changes,
        create_count,
        update_count,
        unchanged_count,
        capacity: CapacityPrecheck {
            total_gpus,
            total_vram_mb,
            free_vram_mb,
            requested_gpu_delta,
            sufficient,
            note,
        },
    })
}

pub async fn run_plan_command(
    file: &Path,
    meta_endpoints: &[String],
    output: OutputFormat,
) -> CliResult {
    let raw = std::fs::read_to_string(file)?;
    let manifest = parse_manifest_str(&raw, Some(file))?;
    let report = compute_plan(&manifest, meta_endpoints).await?;

    if output == OutputFormat::Json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }

    println!("Nebula GitOps Plan ({}):", file.display());
    println!("{:<14} {:<24} {:<10} SUMMARY", "KIND", "ID", "ACTION");
    for item in &report.changes {
        let action_str = match item.action {
            PlanAction::Create => "+ CREATE",
            PlanAction::Update => "~ UPDATE",
            PlanAction::Unchanged => "= UNCHANGED",
        };
        println!(
            "{:<14} {:<24} {:<10} {}",
            item.kind, item.id, action_str, item.summary
        );
    }
    println!(
        "\nPlan summary: {} to create, {} to update, {} unchanged.",
        report.create_count, report.update_count, report.unchanged_count
    );
    println!(
        "Capacity pre-check [{}]: {}",
        if report.capacity.sufficient {
            "OK"
        } else {
            "WARN"
        },
        report.capacity.note
    );
    Ok(())
}

fn platform_url(gateway_url: &str, path: &str) -> String {
    format!("{}/platform/v1{}", gateway_url.trim_end_matches('/'), path)
}

pub struct ApplyOptions<'a> {
    pub file: &'a Path,
    pub meta_endpoints: &'a [String],
    pub gateway_url: &'a str,
    pub token: Option<&'a String>,
    pub client: &'a Client,
    pub dry_run: bool,
    pub wait: bool,
    pub timeout: u64,
    pub idempotency_key: Option<&'a str>,
    pub output: OutputFormat,
}

pub async fn run_apply_command(opts: ApplyOptions<'_>) -> CliResult {
    let ApplyOptions {
        file,
        meta_endpoints,
        gateway_url,
        token,
        client,
        dry_run,
        wait,
        timeout,
        idempotency_key,
        output,
    } = opts;
    let raw = std::fs::read_to_string(file)?;
    let manifest = parse_manifest_str(&raw, Some(file))?;

    if dry_run {
        let plan = compute_plan(&manifest, meta_endpoints).await?;
        let preview = serde_json::json!({
            "dry_run": true,
            "file": file.display().to_string(),
            "plan": plan,
        });
        if output == OutputFormat::Json {
            println!("{}", serde_json::to_string_pretty(&preview)?);
        } else {
            println!(
                "[DRY-RUN] Manifest '{}': {} to create, {} to update, {} unchanged.",
                file.display(),
                plan.create_count,
                plan.update_count,
                plan.unchanged_count
            );
            for item in &plan.changes {
                println!(
                    "  [{:?}] {} {} — {}",
                    item.action, item.kind, item.id, item.summary
                );
            }
            println!(
                "  Capacity pre-check [{}]: {}",
                if plan.capacity.sufficient {
                    "OK"
                } else {
                    "WARN"
                },
                plan.capacity.note
            );
        }
        return Ok(());
    }

    let mut applied = Vec::new();

    // 1. Apply HardwarePools (directly via MetaStore for zero-dependency convergence)
    if !manifest.pools.is_empty() || !manifest.slos.is_empty() {
        let store = MetaStoreHandle::connect(meta_endpoints).await?;
        for pool in &manifest.pools {
            let key = format!("/pools/{}", pool.pool_id);
            let bytes = serde_json::to_vec(pool)?;
            let rev = store.put(&key, bytes, None).await?;
            applied.push(serde_json::json!({
                "kind": "HardwarePool",
                "id": pool.pool_id,
                "status": "applied",
                "revision": rev,
            }));
        }
        for slo in &manifest.slos {
            let key = format!("/slos/{}", slo.model_uid);
            let bytes = serde_json::to_vec(slo)?;
            let rev = store.put(&key, bytes, None).await?;
            applied.push(serde_json::json!({
                "kind": "ModelSlo",
                "id": slo.model_uid,
                "status": "applied",
                "revision": rev,
            }));
        }
    }

    // 2. Apply Models via Gateway Platform API
    let url = platform_url(gateway_url, "/models/load");
    for req in &manifest.models {
        let mut builder = auth(client.post(&url), token).json(req);
        if let Some(k) = idempotency_key.filter(|s| !s.trim().is_empty()) {
            builder = builder.header("Idempotency-Key", format!("{k}-{}", req.model_uid));
        }
        let resp = ensure_success(builder.send().await?).await?;
        let body: serde_json::Value = resp
            .json()
            .await
            .unwrap_or_else(|_| serde_json::json!({"ok": true}));
        let ready = if wait {
            Some(
                wait_for_ready_replicas(meta_endpoints, &req.model_uid, req.replicas, timeout)
                    .await?,
            )
        } else {
            None
        };
        applied.push(serde_json::json!({
            "kind": "Model",
            "id": req.model_uid,
            "replicas": req.replicas,
            "response": body,
            "ready_replicas": ready,
        }));
    }

    if output == OutputFormat::Json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "applied": true,
                "file": file.display().to_string(),
                "resources": applied,
            }))?
        );
    } else {
        println!(
            "Applied {} resource(s) from '{}'.",
            applied.len(),
            file.display()
        );
        for item in &applied {
            println!(
                "  {} {}",
                item.get("kind").and_then(|v| v.as_str()).unwrap_or("-"),
                item.get("id").and_then(|v| v.as_str()).unwrap_or("-")
            );
        }
    }
    Ok(())
}
