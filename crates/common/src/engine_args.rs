//! Encode `ModelConfig` into engine-native CLI flags for Placement `extra_args`.
//!
//! Scheduler writes these; Node adapters append them before engine-local defaults.
//! Flags must match the target engine dialect — never send vLLM flags to SGLang.

use crate::capability::{resolve_engine_type, validate_engine_type};
use crate::model_request::ModelConfig;

/// Build Placement `extra_args` for a resolved engine type.
///
/// Returns `None` when there are no config-derived flags.
pub fn build_engine_extra_args(
    engine_type: Option<&str>,
    config: &ModelConfig,
) -> Result<Option<Vec<String>>, String> {
    let engine = validate_engine_type(engine_type)?;
    Ok(match engine.as_str() {
        "vllm" => build_vllm_extra_args(config),
        "sglang" => build_sglang_extra_args(config),
        "tokenspeed" => build_tokenspeed_extra_args(config),
        "xengine" => build_xengine_extra_args(config),
        other => {
            return Err(format!(
                "no CLI encoder for engine_type '{other}' (resolved from {:?})",
                engine_type
            ));
        }
    })
}

/// Same as [`build_engine_extra_args`] but treats unknown/missing type as default `vllm`.
pub fn build_engine_extra_args_lenient(
    engine_type: Option<&str>,
    config: &ModelConfig,
) -> Option<Vec<String>> {
    let engine = resolve_engine_type(engine_type);
    match engine.as_str() {
        "sglang" => build_sglang_extra_args(config),
        "tokenspeed" => build_tokenspeed_extra_args(config),
        "xengine" => build_xengine_extra_args(config),
        _ => build_vllm_extra_args(config),
    }
}

fn build_vllm_extra_args(cfg: &ModelConfig) -> Option<Vec<String>> {
    let mut args = Vec::new();

    if let Some(tp) = cfg.tensor_parallel_size {
        args.push("--tensor-parallel-size".to_string());
        args.push(tp.to_string());
    }
    if let Some(util) = cfg.gpu_memory_utilization {
        args.push("--gpu-memory-utilization".to_string());
        args.push(util.to_string());
    }
    if let Some(max_len) = cfg.max_model_len {
        args.push("--max-model-len".to_string());
        args.push(max_len.to_string());
    }
    if let Some(seqs) = cfg.max_num_seqs {
        args.extend(["--max-num-seqs".to_string(), seqs.to_string()]);
    }
    if let Some(tokens) = cfg.max_num_batched_tokens {
        args.extend(["--max-num-batched-tokens".to_string(), tokens.to_string()]);
    }
    match cfg.enable_chunked_prefill {
        Some(true) => args.push("--enable-chunked-prefill".to_string()),
        Some(false) => args.push("--no-enable-chunked-prefill".to_string()),
        None => {}
    }
    if let Some(name) = cfg.served_model_name.as_deref() {
        args.push("--served-model-name".to_string());
        args.push(name.to_string());
    }
    if let Some(dtype) = cfg.kv_cache_dtype.as_deref() {
        args.push("--kv-cache-dtype".to_string());
        args.push(dtype.to_string());
    }
    if cfg.trust_remote_code == Some(true) {
        args.push("--trust-remote-code".to_string());
    }
    if cfg.enable_expert_parallel == Some(true) {
        args.push("--enable-expert-parallel".to_string());
    }
    if let Some(block) = cfg.block_size {
        args.push("--block-size".to_string());
        args.push(block.to_string());
    }
    if let Some(mode) = cfg.tokenizer_mode.as_deref() {
        args.push("--tokenizer-mode".to_string());
        args.push(mode.to_string());
    }
    if let Some(mods) = cfg.lora_modules.as_ref() {
        if !mods.is_empty() {
            args.push("--enable-lora".to_string());
            args.push("--lora-modules".to_string());
            args.push(mods.join(" "));
        }
    }
    match cfg.enable_prefix_caching {
        Some(true) => args.push("--enable-prefix-caching".to_string()),
        Some(false) => args.push("--no-enable-prefix-caching".to_string()),
        None => {}
    }
    if let Some(spec) = cfg.speculative_config.as_ref() {
        if let Some(spec_json) = encode_vllm_speculative_json(spec) {
            args.push("--speculative-config".to_string());
            args.push(spec_json);
        }
    }

    if args.is_empty() {
        None
    } else {
        Some(args)
    }
}

fn encode_vllm_speculative_json(spec: &crate::model_request::SpeculativeConfig) -> Option<String> {
    let mut map = serde_json::Map::new();
    if let Some(method_str) = spec.method.and_then(|m| m.as_vllm_method()) {
        map.insert(
            "method".to_string(),
            serde_json::Value::String(method_str.to_string()),
        );
    }
    if let Some(ref model) = spec.draft_model {
        map.insert(
            "model".to_string(),
            serde_json::Value::String(model.clone()),
        );
    }
    if let Some(k) = spec.num_speculative_tokens {
        map.insert(
            "num_speculative_tokens".to_string(),
            serde_json::Value::Number(k.into()),
        );
    }
    if spec.method == Some(crate::model_request::SpeculativeMethod::Ngram) {
        if let Some(max_l) = spec.prompt_lookup_max {
            map.insert(
                "prompt_lookup_max".to_string(),
                serde_json::Value::Number(max_l.into()),
            );
        }
        if let Some(min_l) = spec.prompt_lookup_min {
            map.insert(
                "prompt_lookup_min".to_string(),
                serde_json::Value::Number(min_l.into()),
            );
        }
    }
    if map.is_empty() {
        None
    } else {
        serde_json::to_string(&serde_json::Value::Object(map)).ok()
    }
}

fn build_sglang_extra_args(cfg: &ModelConfig) -> Option<Vec<String>> {
    let mut args = Vec::new();

    if let Some(tp) = cfg.tensor_parallel_size {
        args.push("--tp".to_string());
        args.push(tp.to_string());
    }
    // ModelConfig.gpu_memory_utilization maps to SGLang mem-fraction-static.
    if let Some(util) = cfg.gpu_memory_utilization {
        args.push("--mem-fraction-static".to_string());
        args.push(util.to_string());
    }
    if let Some(max_len) = cfg.max_model_len {
        args.push("--context-length".to_string());
        args.push(max_len.to_string());
    }
    if let Some(mods) = cfg.lora_modules.as_ref() {
        if !mods.is_empty() {
            // SGLang LoRA is enabled via --lora-paths; keep modules as path list.
            args.push("--lora-paths".to_string());
            args.push(mods.join(" "));
        }
    }
    if cfg.enable_prefix_caching == Some(false) {
        args.push("--disable-radix-cache".to_string());
    }
    if let Some(spec) = cfg.speculative_config.as_ref() {
        if let Some(algo) = spec.method.and_then(|m| m.as_sglang_algorithm()) {
            args.push("--speculative-algorithm".to_string());
            args.push(algo.to_string());
        }
        if let Some(ref draft) = spec.draft_model {
            args.push("--speculative-draft-model-path".to_string());
            args.push(draft.clone());
        }
        if let Some(k) = spec.num_speculative_tokens {
            args.push("--speculative-num-draft-tokens".to_string());
            args.push(k.to_string());
        }
    }

    if args.is_empty() {
        None
    } else {
        Some(args)
    }
}

fn build_tokenspeed_extra_args(cfg: &ModelConfig) -> Option<Vec<String>> {
    let mut args = Vec::new();

    if let Some(tp) = cfg.tensor_parallel_size {
        args.push("--tensor-parallel-size".to_string());
        args.push(tp.to_string());
    }
    if let Some(util) = cfg.gpu_memory_utilization {
        args.push("--gpu-memory-utilization".to_string());
        args.push(util.to_string());
    }
    if let Some(max_len) = cfg.max_model_len {
        args.push("--max-model-len".to_string());
        args.push(max_len.to_string());
    }
    if let Some(name) = cfg.served_model_name.as_deref() {
        args.push("--served-model-name".to_string());
        args.push(name.to_string());
    }
    if let Some(dtype) = cfg.kv_cache_dtype.as_deref() {
        args.push("--kv-cache-dtype".to_string());
        args.push(dtype.to_string());
    }
    if cfg.trust_remote_code == Some(true) {
        args.push("--trust-remote-code".to_string());
    }
    if let Some(block) = cfg.block_size {
        args.push("--prefix-granularity".to_string());
        args.push(block.to_string());
    }
    if let Some(mode) = cfg.tokenizer_mode.as_deref() {
        args.push("--tokenizer-mode".to_string());
        args.push(mode.to_string());
    }
    if cfg.enable_prefix_caching == Some(true) {
        args.push("--enable-prefix-caching".to_string());
    }
    if let Some(spec) = cfg.speculative_config.as_ref() {
        if let Some(algo) = spec.method.and_then(|m| m.as_sglang_algorithm()) {
            args.push("--speculative-algorithm".to_string());
            args.push(algo.to_string());
        }
        if let Some(ref draft) = spec.draft_model {
            args.push("--speculative-draft-model-path".to_string());
            args.push(draft.clone());
        }
        if let Some(k) = spec.num_speculative_tokens {
            args.push("--speculative-num-draft-tokens".to_string());
            args.push(k.to_string());
        }
    }

    if args.is_empty() {
        None
    } else {
        Some(args)
    }
}

fn build_xengine_extra_args(cfg: &ModelConfig) -> Option<Vec<String>> {
    let mut args = Vec::new();

    if let Some(tp) = cfg.tensor_parallel_size {
        args.push("--world-size".to_string());
        args.push(tp.to_string());
    }
    if let Some(util) = cfg.gpu_memory_utilization {
        args.push("--gpu-memory-utilization".to_string());
        args.push(util.to_string());
    }
    if let Some(max_len) = cfg.max_model_len {
        args.push("--max-model-len".to_string());
        args.push(max_len.to_string());
    }
    if let Some(seqs) = cfg.max_num_seqs {
        args.push("--max-seqs".to_string());
        args.push(seqs.to_string());
    }
    if let Some(tokens) = cfg.max_num_batched_tokens {
        args.push("--max-step-tokens".to_string());
        args.push(tokens.to_string());
    }
    if let Some(chunk) = cfg.max_prefill_chunk {
        args.push("--max-prefill-chunk".to_string());
        args.push(chunk.to_string());
    } else if cfg.enable_chunked_prefill == Some(false) {
        let full_chunk = cfg.max_model_len.unwrap_or(32768);
        args.push("--max-prefill-chunk".to_string());
        args.push(full_chunk.to_string());
    }
    if let Some(name) = cfg.served_model_name.as_deref() {
        args.push("--served-model-name".to_string());
        args.push(name.to_string());
    }
    if let Some(dtype) = cfg.kv_cache_dtype.as_deref() {
        args.push("--kv-cache-dtype".to_string());
        args.push(dtype.to_string());
    }
    if let Some(block) = cfg.block_size {
        args.push("--page-block-tokens".to_string());
        args.push(block.to_string());
    }
    if let Some(mode) = cfg.tokenizer_mode.as_deref() {
        args.push("--tokenizer-mode".to_string());
        args.push(mode.to_string());
    }
    match cfg.enable_prefix_caching {
        Some(true) => args.push("--enable-prefix-caching".to_string()),
        Some(false) => args.push("--no-enable-prefix-caching".to_string()),
        None => {}
    }
    if let Some(spec) = cfg.speculative_config.as_ref() {
        use crate::model_request::SpeculativeMethod;

        let method = match spec.method {
            Some(SpeculativeMethod::Dspark) => "dspark",
            Some(SpeculativeMethod::Mtp) => "mtp",
            Some(SpeculativeMethod::Ngram) => "ngram",
            Some(SpeculativeMethod::Dfly2) => "dfly2",
            _ => "",
        };
        if !method.is_empty() {
            args.extend(["--speculative-method".to_string(), method.to_string()]);
        }
        if let Some(k) = spec.num_speculative_tokens {
            args.extend(["--num-speculative-tokens".to_string(), k.to_string()]);
        }
        if spec.method == Some(SpeculativeMethod::Ngram) {
            if let Some(max) = spec.prompt_lookup_max {
                args.extend(["--prompt-lookup-max".to_string(), max.to_string()]);
            }
            if let Some(min) = spec.prompt_lookup_min {
                args.extend(["--prompt-lookup-min".to_string(), min.to_string()]);
            }
        }
    }

    if args.is_empty() {
        None
    } else {
        Some(args)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model_request::{SpeculativeConfig, SpeculativeMethod};

    fn sample_cfg() -> ModelConfig {
        ModelConfig {
            tensor_parallel_size: Some(2),
            gpu_memory_utilization: Some(0.85),
            max_model_len: Some(8192),
            required_vram_mb: None,
            lora_modules: None,
            served_model_name: None,
            kv_cache_dtype: None,
            trust_remote_code: None,
            enable_expert_parallel: None,
            block_size: None,
            tokenizer_mode: None,
            enable_prefix_caching: None,
            speculative_config: None,
            ..Default::default()
        }
    }

    #[test]
    fn bounded_batch_fields_merge_and_project_without_changing_defaults() {
        let base = ModelConfig {
            max_num_seqs: Some(16),
            max_num_batched_tokens: Some(2048),
            enable_chunked_prefill: Some(true),
            ..Default::default()
        };
        let override_config = ModelConfig {
            max_num_seqs: Some(32),
            ..Default::default()
        };
        let merged = crate::merge_model_config(Some(&base), Some(&override_config)).unwrap();
        assert_eq!(merged.max_num_seqs, Some(32));
        assert_eq!(merged.max_num_batched_tokens, Some(2048));
        crate::validate_model_config("vllm", &merged).unwrap();
        assert!(crate::validate_model_config("sglang", &merged).is_err());
        let args = build_engine_extra_args(Some("vllm"), &merged)
            .unwrap()
            .unwrap();
        assert!(args.windows(2).any(|w| w == ["--max-num-seqs", "32"]));
        assert!(args
            .windows(2)
            .any(|w| w == ["--max-num-batched-tokens", "2048"]));
        assert!(args.iter().any(|a| a == "--enable-chunked-prefill"));
        let disabled = ModelConfig {
            enable_chunked_prefill: Some(false),
            ..merged
        };
        assert!(build_engine_extra_args(Some("vllm"), &disabled)
            .unwrap()
            .unwrap()
            .iter()
            .any(|a| a == "--no-enable-chunked-prefill"));
        let invalid = ModelConfig {
            max_num_batched_tokens: Some(1),
            ..disabled
        };
        assert!(crate::validate_model_config("vllm", &invalid).is_err());
        let defaults = build_engine_extra_args(Some("vllm"), &ModelConfig::default()).unwrap();
        assert!(defaults.is_none());
    }

    #[test]
    fn vllm_uses_tensor_parallel_and_gpu_memory_flags() {
        let args = build_engine_extra_args(Some("vllm"), &sample_cfg())
            .unwrap()
            .unwrap();
        assert!(args
            .windows(2)
            .any(|w| { w[0] == "--tensor-parallel-size" && w[1] == "2" }));
        assert!(args
            .windows(2)
            .any(|w| { w[0] == "--gpu-memory-utilization" && w[1] == "0.85" }));
        assert!(args
            .windows(2)
            .any(|w| w[0] == "--max-model-len" && w[1] == "8192"));
        assert!(!args
            .iter()
            .any(|a| a == "--tp" || a == "--mem-fraction-static"));
    }

    #[test]
    fn sglang_uses_tp_and_mem_fraction_flags() {
        let args = build_engine_extra_args(Some("sglang"), &sample_cfg())
            .unwrap()
            .unwrap();
        assert!(args.windows(2).any(|w| w[0] == "--tp" && w[1] == "2"));
        assert!(args
            .windows(2)
            .any(|w| { w[0] == "--mem-fraction-static" && w[1] == "0.85" }));
        assert!(args
            .windows(2)
            .any(|w| w[0] == "--context-length" && w[1] == "8192"));
        assert!(!args
            .iter()
            .any(|a| a == "--tensor-parallel-size" || a == "--gpu-memory-utilization"));
    }

    #[test]
    fn unknown_engine_errors() {
        let err = build_engine_extra_args(Some("tensorrt"), &sample_cfg()).unwrap_err();
        assert!(err.contains("unknown engine_type"));
    }

    #[test]
    fn vllm_deepseek_v4_flags() {
        let cfg = ModelConfig {
            kv_cache_dtype: Some("fp8".into()),
            trust_remote_code: Some(true),
            enable_expert_parallel: Some(true),
            block_size: Some(256),
            tokenizer_mode: Some("deepseek_v4".into()),
            served_model_name: Some("deepseek-v4-flash".into()),
            ..sample_cfg()
        };
        let args = build_engine_extra_args(Some("vllm"), &cfg)
            .unwrap()
            .unwrap();
        assert!(args
            .windows(2)
            .any(|w| w[0] == "--kv-cache-dtype" && w[1] == "fp8"));
        assert!(args.iter().any(|a| a == "--trust-remote-code"));
        assert!(args.iter().any(|a| a == "--enable-expert-parallel"));
        assert!(args
            .windows(2)
            .any(|w| w[0] == "--block-size" && w[1] == "256"));
        assert!(args
            .windows(2)
            .any(|w| w[0] == "--tokenizer-mode" && w[1] == "deepseek_v4"));
    }

    #[test]
    fn encodes_speculative_draft_model_and_ngram_for_vllm_and_sglang() {
        let cfg = ModelConfig {
            enable_prefix_caching: Some(true),
            speculative_config: Some(SpeculativeConfig {
                method: Some(SpeculativeMethod::DraftModel),
                draft_model: Some("Qwen/Qwen2.5-0.5B-Instruct".into()),
                num_speculative_tokens: Some(8),
                prompt_lookup_max: Some(8),
                prompt_lookup_min: Some(2),
            }),
            ..sample_cfg()
        };
        let vllm_args = build_engine_extra_args(Some("vllm"), &cfg)
            .unwrap()
            .unwrap();
        assert!(vllm_args.iter().any(|a| a == "--enable-prefix-caching"));
        let spec_pair = vllm_args
            .windows(2)
            .find(|w| w[0] == "--speculative-config")
            .expect("vllm --speculative-config");
        let parsed: serde_json::Value = serde_json::from_str(&spec_pair[1]).unwrap();
        assert_eq!(parsed["method"], "draft_model");
        assert_eq!(parsed["model"], "Qwen/Qwen2.5-0.5B-Instruct");
        assert_eq!(parsed["num_speculative_tokens"], 8);
        assert!(parsed.get("prompt_lookup_max").is_none());

        let ngram_cfg = ModelConfig {
            speculative_config: Some(SpeculativeConfig {
                method: Some(SpeculativeMethod::Ngram),
                draft_model: None,
                num_speculative_tokens: Some(5),
                prompt_lookup_max: Some(8),
                prompt_lookup_min: Some(2),
            }),
            ..sample_cfg()
        };
        let ngram_args = build_engine_extra_args(Some("vllm"), &ngram_cfg)
            .unwrap()
            .unwrap();
        let ngram_pair = ngram_args
            .windows(2)
            .find(|w| w[0] == "--speculative-config")
            .expect("vllm ngram --speculative-config");
        let ngram_parsed: serde_json::Value = serde_json::from_str(&ngram_pair[1]).unwrap();
        assert_eq!(ngram_parsed["method"], "ngram");
        assert_eq!(ngram_parsed["prompt_lookup_max"], 8);
        assert_eq!(ngram_parsed["prompt_lookup_min"], 2);

        let sg_cfg = ModelConfig {
            enable_prefix_caching: Some(false),
            speculative_config: Some(SpeculativeConfig {
                method: Some(SpeculativeMethod::DraftModel),
                draft_model: Some("Qwen/Qwen2.5-0.5B-Instruct".into()),
                num_speculative_tokens: Some(8),
                prompt_lookup_max: None,
                prompt_lookup_min: None,
            }),
            ..sample_cfg()
        };
        let sg_args = build_engine_extra_args(Some("sglang"), &sg_cfg)
            .unwrap()
            .unwrap();
        assert!(sg_args.iter().any(|a| a == "--disable-radix-cache"));
        assert!(sg_args
            .windows(2)
            .any(|w| w[0] == "--speculative-algorithm" && w[1] == "STANDALONE"));
        assert!(sg_args
            .windows(2)
            .any(|w| w[0] == "--speculative-draft-model-path"
                && w[1] == "Qwen/Qwen2.5-0.5B-Instruct"));
        assert!(sg_args
            .windows(2)
            .any(|w| w[0] == "--speculative-num-draft-tokens" && w[1] == "8"));
        assert!(!sg_args.iter().any(|a| a == "--prompt-lookup-max"));
    }

    #[test]
    fn tokenspeed_uses_native_server_args_flags() {
        let cfg = ModelConfig {
            kv_cache_dtype: Some("fp8".into()),
            trust_remote_code: Some(true),
            block_size: Some(64),
            enable_prefix_caching: Some(true),
            speculative_config: Some(SpeculativeConfig {
                method: Some(SpeculativeMethod::Mtp),
                draft_model: None,
                num_speculative_tokens: Some(3),
                prompt_lookup_max: None,
                prompt_lookup_min: None,
            }),
            ..sample_cfg()
        };
        let args = build_engine_extra_args(Some("tokenspeed"), &cfg)
            .unwrap()
            .unwrap();
        assert!(args
            .windows(2)
            .any(|w| w[0] == "--tensor-parallel-size" && w[1] == "2"));
        assert!(args
            .windows(2)
            .any(|w| w[0] == "--gpu-memory-utilization" && w[1] == "0.85"));
        assert!(args
            .windows(2)
            .any(|w| w[0] == "--max-model-len" && w[1] == "8192"));
        assert!(args
            .windows(2)
            .any(|w| w[0] == "--prefix-granularity" && w[1] == "64"));
        assert!(args.iter().any(|a| a == "--enable-prefix-caching"));
        assert!(args
            .windows(2)
            .any(|w| w[0] == "--speculative-algorithm" && w[1] == "NEXTN"));
        assert!(args
            .windows(2)
            .any(|w| w[0] == "--speculative-num-draft-tokens" && w[1] == "3"));
    }

    #[test]
    fn xengine_uses_native_serve_cli_flags_without_vllm_leakage() {
        let cfg = ModelConfig {
            tensor_parallel_size: Some(8),
            gpu_memory_utilization: Some(0.9),
            max_model_len: Some(32768),
            max_num_seqs: Some(128),
            max_num_batched_tokens: Some(32768),
            enable_chunked_prefill: Some(false),
            served_model_name: Some("deepseek-v4.1-flash".into()),
            kv_cache_dtype: Some("bf16".into()),
            trust_remote_code: Some(true),
            enable_expert_parallel: Some(true),
            block_size: Some(128),
            tokenizer_mode: Some("deepseek_v41".into()),
            enable_prefix_caching: Some(false),
            ..Default::default()
        };
        let args = build_engine_extra_args(Some("xengine"), &cfg)
            .unwrap()
            .unwrap();
        assert!(args.windows(2).any(|w| w == ["--world-size", "8"]));
        assert!(args
            .windows(2)
            .any(|w| w == ["--gpu-memory-utilization", "0.9"]));
        assert!(args.windows(2).any(|w| w == ["--max-model-len", "32768"]));
        assert!(args.windows(2).any(|w| w == ["--max-seqs", "128"]));
        assert!(args.windows(2).any(|w| w == ["--max-step-tokens", "32768"]));
        assert!(args
            .windows(2)
            .any(|w| w == ["--max-prefill-chunk", "32768"]));
        assert!(args
            .windows(2)
            .any(|w| w == ["--served-model-name", "deepseek-v4.1-flash"]));
        assert!(args.windows(2).any(|w| w == ["--kv-cache-dtype", "bf16"]));
        assert!(args.windows(2).any(|w| w == ["--page-block-tokens", "128"]));
        assert!(args
            .windows(2)
            .any(|w| w == ["--tokenizer-mode", "deepseek_v41"]));
        assert!(args.iter().any(|a| a == "--no-enable-prefix-caching"));
        assert!(!args.iter().any(|a| a == "--enable-prefix-caching"));
        // Never leak vLLM/SGLang-specific flags to xengine.
        for forbidden in [
            "--tensor-parallel-size",
            "--tp",
            "--trust-remote-code",
            "--enable-expert-parallel",
            "--block-size",
            "--max-num-seqs",
            "--max-num-batched-tokens",
        ] {
            assert!(!args.iter().any(|a| a == forbidden), "leaked {forbidden}");
        }

        let cfg_apc_on = ModelConfig {
            enable_prefix_caching: Some(true),
            ..cfg.clone()
        };
        let args_on = build_engine_extra_args(Some("xengine"), &cfg_apc_on)
            .unwrap()
            .unwrap();
        assert!(args_on.iter().any(|a| a == "--enable-prefix-caching"));
        assert!(!args_on.iter().any(|a| a == "--no-enable-prefix-caching"));

        let cfg_apc_default = ModelConfig {
            enable_prefix_caching: None,
            ..cfg
        };
        let args_default = build_engine_extra_args(Some("xengine"), &cfg_apc_default)
            .unwrap()
            .unwrap();
        assert!(!args_default.iter().any(|a| a == "--enable-prefix-caching"));
        assert!(!args_default
            .iter()
            .any(|a| a == "--no-enable-prefix-caching"));
    }

    #[test]
    fn xengine_encodes_native_speculative_methods_without_vllm_json() {
        for (method, expected) in [
            (SpeculativeMethod::Dspark, "dspark"),
            (SpeculativeMethod::Mtp, "mtp"),
            (SpeculativeMethod::Ngram, "ngram"),
            (SpeculativeMethod::Dfly2, "dfly2"),
        ] {
            let cfg = ModelConfig {
                max_prefill_chunk: Some(4096),
                speculative_config: Some(SpeculativeConfig {
                    method: Some(method),
                    num_speculative_tokens: Some(5),
                    prompt_lookup_max: Some(6),
                    prompt_lookup_min: Some(2),
                    ..Default::default()
                }),
                ..Default::default()
            };
            let args = build_engine_extra_args(Some("xengine"), &cfg)
                .unwrap()
                .unwrap();
            assert!(args
                .windows(2)
                .any(|w| w == ["--max-prefill-chunk", "4096"]));
            assert!(args
                .windows(2)
                .any(|w| w == ["--speculative-method", expected]));
            assert!(args
                .windows(2)
                .any(|w| w == ["--num-speculative-tokens", "5"]));
            assert!(!args.iter().any(|a| a == "--speculative-config"));
            if method == SpeculativeMethod::Ngram {
                assert!(args.windows(2).any(|w| w == ["--prompt-lookup-max", "6"]));
                assert!(args.windows(2).any(|w| w == ["--prompt-lookup-min", "2"]));
            } else {
                assert!(!args.iter().any(|a| a == "--prompt-lookup-max"));
                assert!(!args.iter().any(|a| a == "--prompt-lookup-min"));
            }
        }
    }
}
