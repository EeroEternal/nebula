use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::model_request::ModelConfig;

/// Desired runtime state for a model deployment.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DesiredState {
    Running,
    Stopped,
}

/// Replica role (Nebula v3 runs unified XEngine `Mixed` replicas;
/// `Prefill`/`Decode` variants remain for wire deserialization compatibility).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ReplicaRole {
    #[default]
    Mixed,
    Prefill,
    Decode,
}

/// Per-replica placement desired state.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ReplicaPlacementSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_indices: Option<Vec<u32>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_overrides: Option<ModelConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<ReplicaRole>,
}

/// Declares how an XEngine model deployment should run (`/deployments/{model_uid}`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelDeployment {
    pub model_uid: String,
    pub desired_state: DesiredState,
    #[serde(default = "default_replicas")]
    pub replicas: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_replicas: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_replicas: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_affinity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_affinity: Option<Vec<u32>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replica_specs: Option<Vec<ReplicaPlacementSpec>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_overrides: Option<ModelConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_pools: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_override_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub compat_rule_ids: Vec<String>,
    #[serde(default)]
    pub version: u64,
    #[serde(default)]
    pub updated_at_ms: u64,
}

fn default_replicas() -> u32 {
    1
}

/// Validate per-replica placement overrides.
pub fn validate_replica_specs(replicas: u32, specs: &[ReplicaPlacementSpec]) -> Result<(), String> {
    if specs.len() != replicas as usize {
        return Err(format!(
            "replica_specs length {} must match replicas {replicas}",
            specs.len()
        ));
    }

    let mut used_gpus: HashMap<String, HashSet<u32>> = HashMap::new();
    for (idx, spec) in specs.iter().enumerate() {
        let Some(node) = spec.node_id.as_deref() else {
            continue;
        };
        let Some(gpus) = spec.gpu_indices.as_ref() else {
            continue;
        };
        let entry = used_gpus.entry(node.to_string()).or_default();
        for gpu in gpus {
            if !entry.insert(*gpu) {
                return Err(format!(
                    "replica_specs[{idx}] duplicates gpu {gpu} on node '{node}'"
                ));
            }
        }
    }
    Ok(())
}

/// Merge two ModelConfig values. `overrides` fields win when present.
pub fn merge_model_config(
    base: Option<&ModelConfig>,
    overrides: Option<&ModelConfig>,
) -> Option<ModelConfig> {
    match (base, overrides) {
        (None, None) => None,
        (Some(b), None) => Some(b.clone()),
        (None, Some(o)) => Some(o.clone()),
        (Some(b), Some(o)) => Some(ModelConfig {
            tensor_parallel_size: o.tensor_parallel_size.or(b.tensor_parallel_size),
            gpu_memory_utilization: o.gpu_memory_utilization.or(b.gpu_memory_utilization),
            max_model_len: o.max_model_len.or(b.max_model_len),
            max_num_seqs: o.max_num_seqs.or(b.max_num_seqs),
            max_num_batched_tokens: o.max_num_batched_tokens.or(b.max_num_batched_tokens),
            enable_chunked_prefill: o.enable_chunked_prefill.or(b.enable_chunked_prefill),
            max_prefill_chunk: o.max_prefill_chunk.or(b.max_prefill_chunk),
            required_vram_mb: o.required_vram_mb.or(b.required_vram_mb),
            lora_modules: o.lora_modules.clone().or_else(|| b.lora_modules.clone()),
            served_model_name: o
                .served_model_name
                .clone()
                .or_else(|| b.served_model_name.clone()),
            kv_cache_dtype: o
                .kv_cache_dtype
                .clone()
                .or_else(|| b.kv_cache_dtype.clone()),
            trust_remote_code: o.trust_remote_code.or(b.trust_remote_code),
            enable_expert_parallel: o.enable_expert_parallel.or(b.enable_expert_parallel),
            block_size: o.block_size.or(b.block_size),
            tokenizer_mode: o
                .tokenizer_mode
                .clone()
                .or_else(|| b.tokenizer_mode.clone()),
            enable_prefix_caching: o.enable_prefix_caching.or(b.enable_prefix_caching),
            speculative_config: o
                .speculative_config
                .clone()
                .or_else(|| b.speculative_config.clone()),
            extra_env: match (&b.extra_env, &o.extra_env) {
                (None, None) => None,
                (Some(be), None) => Some(be.clone()),
                (None, Some(oe)) => Some(oe.clone()),
                (Some(be), Some(oe)) => {
                    let mut merged = be.clone();
                    for (k, v) in oe {
                        merged.insert(k.clone(), v.clone());
                    }
                    Some(merged)
                }
            },
        }),
    }
}

/// Effective merged ModelConfig for a specific replica index.
pub fn effective_replica_config(
    deployment: &ModelDeployment,
    base_config: Option<&ModelConfig>,
    replica_id: usize,
) -> Option<ModelConfig> {
    let base = merge_model_config(base_config, deployment.config_overrides.as_ref());
    let replica_override = deployment
        .replica_specs
        .as_ref()
        .and_then(|specs| specs.get(replica_id))
        .and_then(|s| s.config_overrides.as_ref());
    merge_model_config(base.as_ref(), replica_override)
}

/// Effective image reference for a specific replica index.
pub fn effective_replica_image<'a>(
    deployment: &'a ModelDeployment,
    spec_docker_image: Option<&'a str>,
    replica_id: usize,
) -> Option<&'a str> {
    deployment
        .replica_specs
        .as_ref()
        .and_then(|specs| specs.get(replica_id))
        .and_then(|s| s.image_id.as_deref())
        .or(deployment.image_id.as_deref())
        .or(spec_docker_image)
}

/// Normalize a platform identifier into its canonical hardware family.
pub fn hardware_family_of_platform(platform: &str) -> String {
    let lower = platform.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return String::new();
    }
    if lower.contains("cuda") || lower.starts_with("nvidia") {
        return "cuda".to_string();
    }
    if lower.contains("ascend") || lower.contains("cann") || lower.contains("npu") {
        return "ascend".to_string();
    }
    if lower.contains("rocm") || lower.starts_with("amd") {
        return "rocm".to_string();
    }
    lower
        .split(['-', '_', ':'])
        .next()
        .unwrap_or("")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicate_gpu_in_replica_specs_rejected() {
        let specs = vec![
            ReplicaPlacementSpec {
                node_id: Some("n1".into()),
                gpu_indices: Some(vec![0, 1]),
                ..Default::default()
            },
            ReplicaPlacementSpec {
                node_id: Some("n1".into()),
                gpu_indices: Some(vec![1, 2]),
                ..Default::default()
            },
        ];
        assert!(validate_replica_specs(2, &specs).is_err());
    }
}
