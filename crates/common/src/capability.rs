//! XEngine capability contracts for Nebula v3.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Three-state support for a capability or metric field.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash, Default)]
#[serde(rename_all = "snake_case")]
pub enum SupportLevel {
    Supported,
    Unsupported,
    #[default]
    Unknown,
}

impl SupportLevel {
    pub fn is_supported(self) -> bool {
        matches!(self, Self::Supported)
    }
}

/// Declared compute format.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub enum QuantFormat {
    W4A4,
    W4A16,
    Fp8,
    W8A8,
    Int8,
}

/// How a model serving topology is owned and entered.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum ServingTopologyKind {
    Standalone,
    Replicated,
}

/// Persisted per-replica capability snapshot.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ReplicaCapability {
    pub model_uid: String,
    pub replica_id: u32,
    pub capability: EngineCapability,
    pub updated_at_ms: u64,
}

/// Declared engine version support range.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EngineVersionSupport {
    pub engine_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_inclusive: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_exclusive: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub known_issues: Vec<String>,
}

pub fn static_version_support(engine_type: &str) -> Vec<EngineVersionSupport> {
    match engine_type {
        "xengine" => vec![EngineVersionSupport {
            engine_type: "xengine".into(),
            min_inclusive: Some("0.1.0".into()),
            max_exclusive: None,
            known_issues: Vec::new(),
        }],
        _ => Vec::new(),
    }
}

/// Parse a dotted numeric version prefix (`"1.7.4+cu130"` -> `[1, 7, 4]`).
pub fn parse_version_tuple(version: &str) -> Option<Vec<u64>> {
    let core = version.split(['+', '-', '_']).next().unwrap_or(version);
    let parts: Vec<u64> = core
        .split('.')
        .take(4)
        .map(|p| p.parse::<u64>())
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    if parts.is_empty() {
        None
    } else {
        Some(parts)
    }
}

fn cmp_version(a: &[u64], b: &[u64]) -> std::cmp::Ordering {
    let len = a.len().max(b.len());
    for i in 0..len {
        let av = a.get(i).copied().unwrap_or(0);
        let bv = b.get(i).copied().unwrap_or(0);
        match av.cmp(&bv) {
            std::cmp::Ordering::Equal => {}
            other => return other,
        }
    }
    std::cmp::Ordering::Equal
}

pub fn validate_engine_version(engine_type: &str, version: Option<&str>) -> Result<(), String> {
    let Some(raw) = version.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(());
    };
    let Some(ver) = parse_version_tuple(raw) else {
        return Ok(());
    };
    let ranges = static_version_support(engine_type);
    if ranges.is_empty() {
        return Ok(());
    }
    for range in &ranges {
        let min_ok = range
            .min_inclusive
            .as_deref()
            .and_then(parse_version_tuple)
            .map(|m| cmp_version(&ver, &m) != std::cmp::Ordering::Less)
            .unwrap_or(true);
        let max_ok = range
            .max_exclusive
            .as_deref()
            .and_then(parse_version_tuple)
            .map(|m| cmp_version(&ver, &m) == std::cmp::Ordering::Less)
            .unwrap_or(true);
        if min_ok && max_ok {
            return Ok(());
        }
    }
    Err(format!(
        "engine_type '{engine_type}' version '{raw}' is outside Nebula adapter support ranges"
    ))
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum CapabilitySource {
    StaticTable,
    RuntimeDiscovery,
    ManualOverride,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct ObservabilityCapability {
    #[serde(default)]
    pub pending_requests: SupportLevel,
    #[serde(default)]
    pub kv_cache_usage: SupportLevel,
    #[serde(default)]
    pub prefix_cache_hit_rate: SupportLevel,
    #[serde(default)]
    pub prompt_cache_hit_rate: SupportLevel,
    #[serde(default)]
    pub ttft: SupportLevel,
    #[serde(default)]
    pub tpot: SupportLevel,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EngineCapability {
    pub engine_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_version: Option<String>,
    pub source: CapabilitySource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quantization: Option<QuantFormat>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub native_low_precision_paths: BTreeMap<QuantFormat, SupportLevel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub openai_compatible: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tensor_parallel: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_parallel: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lora: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured_output: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kv_connector: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grpc: Option<bool>,
    #[serde(default)]
    pub tool_calling: SupportLevel,
    #[serde(default)]
    pub score_api: SupportLevel,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub topologies: Vec<ServingTopologyKind>,
    #[serde(default)]
    pub observability: ObservabilityCapability,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
}

/// Engine types supported by Nebula v3 (XEngine-only).
pub const KNOWN_ENGINE_TYPES: &[&str] = &["xengine"];

/// Default engine when `engine_type` is omitted.
pub const DEFAULT_ENGINE_TYPE: &str = "xengine";

pub fn resolve_engine_type(engine_type: Option<&str>) -> String {
    match engine_type.map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => s.to_ascii_lowercase(),
        None => DEFAULT_ENGINE_TYPE.to_string(),
    }
}

pub fn validate_engine_type(engine_type: Option<&str>) -> Result<String, String> {
    let resolved = resolve_engine_type(engine_type);
    if KNOWN_ENGINE_TYPES.contains(&resolved.as_str()) {
        Ok(resolved)
    } else {
        Err(format!(
            "unknown engine_type '{resolved}'; supported: {}",
            KNOWN_ENGINE_TYPES.join(", ")
        ))
    }
}

pub fn static_capability(engine_type: &str) -> Option<EngineCapability> {
    match engine_type {
        "xengine" => Some(static_capability_xengine()),
        _ => None,
    }
}

pub fn static_capability_xengine() -> EngineCapability {
    EngineCapability {
        engine_type: "xengine".into(),
        engine_version: None,
        source: CapabilitySource::StaticTable,
        quantization: None,
        native_low_precision_paths: BTreeMap::from([
            (QuantFormat::Fp8, SupportLevel::Supported),
            (QuantFormat::W4A4, SupportLevel::Supported),
        ]),
        openai_compatible: Some(true),
        tensor_parallel: Some(true),
        data_parallel: Some(false),
        lora: Some(false),
        structured_output: Some(false),
        kv_connector: Some(false),
        grpc: Some(false),
        tool_calling: SupportLevel::Supported,
        score_api: SupportLevel::Unsupported,
        topologies: vec![
            ServingTopologyKind::Standalone,
            ServingTopologyKind::Replicated,
        ],
        observability: ObservabilityCapability {
            pending_requests: SupportLevel::Supported,
            kv_cache_usage: SupportLevel::Supported,
            prefix_cache_hit_rate: SupportLevel::Supported,
            prompt_cache_hit_rate: SupportLevel::Unsupported,
            ttft: SupportLevel::Supported,
            tpot: SupportLevel::Supported,
        },
        notes: Some("XEngine native Rust/GPU/NPU inference engine replicas".into()),
    }
}

pub fn tool_calling_for_engine(engine_type: Option<&str>) -> SupportLevel {
    let Some(et) = engine_type.map(str::trim).filter(|s| !s.is_empty()) else {
        return SupportLevel::Unknown;
    };
    static_capability(&et.to_ascii_lowercase())
        .map(|c| c.tool_calling)
        .unwrap_or(SupportLevel::Unknown)
}

pub fn score_api_for_engine(engine_type: Option<&str>) -> SupportLevel {
    let Some(et) = engine_type.map(str::trim).filter(|s| !s.is_empty()) else {
        return SupportLevel::Unknown;
    };
    static_capability(&et.to_ascii_lowercase())
        .map(|c| c.score_api)
        .unwrap_or(SupportLevel::Unknown)
}

pub fn validate_model_config(
    engine_type: &str,
    config: &crate::model_request::ModelConfig,
) -> Result<(), String> {
    let cap = static_capability(engine_type).ok_or_else(|| {
        format!(
            "unknown engine_type '{engine_type}'; supported: {}",
            KNOWN_ENGINE_TYPES.join(", ")
        )
    })?;

    if config.max_num_seqs == Some(0) || config.max_num_batched_tokens == Some(0) {
        return Err("max_num_seqs and max_num_batched_tokens must be positive".into());
    }
    if config.max_num_seqs.is_some_and(|s| s > 128) {
        return Err("xengine max_num_seqs must be in 1..=128 (decode graph ceiling)".into());
    }
    let effective_seqs = config.max_num_seqs.unwrap_or(128);
    if let Some(tokens) = config.max_num_batched_tokens {
        if tokens < effective_seqs {
            return Err("max_num_batched_tokens must be >= max_num_seqs".into());
        }
    }
    if config.enable_chunked_prefill == Some(false) {
        let effective_tokens = config.max_num_batched_tokens.unwrap_or(4096);
        let effective_context = config.max_model_len.unwrap_or(32768);
        if effective_tokens < effective_context {
            return Err("without chunked prefill the token budget must cover max_model_len".into());
        }
    }
    if let Some(util) = config.gpu_memory_utilization {
        if !(util > 0.0 && util <= 1.0) {
            return Err(format!(
                "gpu_memory_utilization must be in (0.0, 1.0], got {util}"
            ));
        }
    }
    if let Some(tp) = config.tensor_parallel_size {
        if tp == 0 || tp > 16 {
            return Err("xengine tensor_parallel_size must be in 1..=16".into());
        }
    }
    if config.max_model_len == Some(0) {
        return Err("max_model_len must be >= 1".into());
    }
    if config.block_size == Some(0) {
        return Err("block_size must be >= 1".into());
    }
    if let Some(ref dtype) = config.kv_cache_dtype {
        if !matches!(
            dtype.as_str(),
            "auto" | "fp8" | "fp8_e4m3" | "bf16" | "bfloat16"
        ) {
            return Err(format!(
                "unsupported xengine kv_cache_dtype '{dtype}'; supported: auto, fp8, fp8_e4m3, bf16, bfloat16"
            ));
        }
    }
    if config.max_prefill_chunk == Some(0) {
        return Err("max_prefill_chunk must be >= 1".into());
    }
    if let Some(ref mode) = config.tokenizer_mode {
        if !matches!(
            mode.as_str(),
            "auto" | "deepseek_v41" | "chatml" | "qwen4" | "hy_v4_flash" | "hy4_flash"
        ) {
            return Err(format!(
                "unsupported xengine tokenizer_mode '{mode}'; supported: auto, deepseek_v41, chatml, qwen4, hy_v4_flash, hy4_flash"
            ));
        }
    }
    if let Some(ref extra_env) = config.extra_env {
        validate_engine_extra_env(engine_type, extra_env)?;
    }
    if let Some(ref modules) = config.lora_modules {
        if !modules.is_empty() && cap.lora == Some(false) {
            return Err(format!(
                "engine '{engine_type}' does not support LoRA modules"
            ));
        }
    }
    if let Some(ref spec) = config.speculative_config {
        use crate::model_request::SpeculativeMethod;

        if !matches!(
            spec.method,
            Some(
                SpeculativeMethod::Dspark
                    | SpeculativeMethod::Mtp
                    | SpeculativeMethod::Ngram
                    | SpeculativeMethod::Dfly2
            )
        ) {
            return Err(
                "engine 'xengine' supports speculative_config.method 'dspark', 'mtp', 'ngram', or 'dfly2'"
                    .into(),
            );
        }
        if spec.num_speculative_tokens == Some(0)
            || spec.num_speculative_tokens.is_some_and(|k| k > 7)
        {
            return Err(
                "xengine speculative_config.num_speculative_tokens must be in 1..=7".into(),
            );
        }
        if spec
            .draft_model
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
        {
            return Err(
                "xengine loads built-in DSpark/MTP/DFly2 weights from model_dir and does not accept speculative_config.draft_model"
                    .into(),
            );
        }
        if spec.prompt_lookup_max == Some(0) || spec.prompt_lookup_min == Some(0) {
            return Err(
                "speculative_config.prompt_lookup_max / prompt_lookup_min must be >= 1".into(),
            );
        }
        if let (Some(min), Some(max)) = (spec.prompt_lookup_min, spec.prompt_lookup_max) {
            if min > max {
                return Err(
                    "speculative_config.prompt_lookup_min must be <= prompt_lookup_max".into(),
                );
            }
        }
        if (spec.prompt_lookup_max.is_some() || spec.prompt_lookup_min.is_some())
            && spec.method != Some(SpeculativeMethod::Ngram)
        {
            return Err(
                "speculative_config.prompt_lookup_max / prompt_lookup_min are only supported when speculative_config.method = ngram"
                    .into(),
            );
        }
    }
    Ok(())
}

/// Allowlist for XEngine runtime policy injection (`XENGINE_*`, `FLASHINFER_*`,
/// `PRIMS_*`, `ASCEND_*`, `HCCL_*`).
pub fn is_allowed_engine_env_entry(
    engine_type: &str,
    env: &BTreeMap<String, String>,
    key: &str,
) -> bool {
    if engine_type != "xengine" {
        return false;
    }
    if key == "PYTORCH_CUDA_ALLOC_CONF" {
        return env.get("XENGINE_BACKEND").is_some_and(|b| b == "dcu")
            && env
                .get(key)
                .is_some_and(|v| v == "expandable_segments:False");
    }
    if key.is_empty()
        || !key
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
    {
        return false;
    }
    key.starts_with("XENGINE_")
        || key.starts_with("FLASHINFER_")
        || key.starts_with("PRIMS_")
        || key.starts_with("ASCEND_")
        || key.starts_with("HCCL_")
}

pub fn validate_engine_extra_env(
    engine_type: &str,
    env: &BTreeMap<String, String>,
) -> Result<(), String> {
    for (k, v) in env {
        if !is_allowed_engine_env_entry(engine_type, env, k) {
            return Err(format!(
                "extra_env key '{k}' is not allowlisted for engine '{engine_type}'"
            ));
        }
        if v.contains('\n') || v.contains('\r') || v.contains('\0') {
            return Err(format!(
                "extra_env value for '{k}' contains forbidden control characters"
            ));
        }
    }
    Ok(())
}

pub fn validate_engine_and_config(
    engine_type: Option<&str>,
    config: Option<&crate::model_request::ModelConfig>,
) -> Result<String, String> {
    let resolved = validate_engine_type(engine_type)?;
    if let Some(cfg) = config {
        validate_model_config(&resolved, cfg)?;
    }
    Ok(resolved)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model_request::ModelConfig;

    #[test]
    fn defaults_to_xengine_and_rejects_unknown() {
        assert_eq!(resolve_engine_type(None), "xengine");
        assert_eq!(validate_engine_type(Some("xengine")).unwrap(), "xengine");
        assert!(validate_engine_type(Some("vllm")).is_err());
        assert!(validate_engine_type(Some("tensorrt")).is_err());
    }

    #[test]
    fn xengine_config_validation() {
        let ok = ModelConfig {
            tensor_parallel_size: Some(8),
            max_num_seqs: Some(64),
            gpu_memory_utilization: Some(0.9),
            ..Default::default()
        };
        assert!(validate_model_config("xengine", &ok).is_ok());

        let too_many_seqs = ModelConfig {
            max_num_seqs: Some(256),
            ..Default::default()
        };
        assert!(validate_model_config("xengine", &too_many_seqs).is_err());
    }
}
