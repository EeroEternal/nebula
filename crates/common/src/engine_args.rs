//! Encode `ModelConfig` into XEngine (`xe-server serve`) CLI flags.

use crate::capability::validate_engine_type;
use crate::model_request::ModelConfig;

pub fn build_engine_extra_args(
    engine_type: Option<&str>,
    config: &ModelConfig,
) -> Result<Option<Vec<String>>, String> {
    let _ = validate_engine_type(engine_type)?;
    Ok(build_xengine_extra_args(config))
}

pub fn build_engine_extra_args_lenient(
    _engine_type: Option<&str>,
    config: &ModelConfig,
) -> Option<Vec<String>> {
    build_xengine_extra_args(config)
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

    #[test]
    fn encodes_xengine_cli_flags() {
        let cfg = ModelConfig {
            tensor_parallel_size: Some(8),
            gpu_memory_utilization: Some(0.9),
            max_model_len: Some(32768),
            max_num_seqs: Some(64),
            enable_prefix_caching: Some(true),
            speculative_config: Some(SpeculativeConfig {
                method: Some(SpeculativeMethod::Dspark),
                num_speculative_tokens: Some(5),
                ..Default::default()
            }),
            ..Default::default()
        };
        let args = build_engine_extra_args(Some("xengine"), &cfg)
            .unwrap()
            .unwrap();
        assert!(args.windows(2).any(|w| w == ["--world-size", "8"]));
        assert!(args.windows(2).any(|w| w == ["--max-seqs", "64"]));
        assert!(args.iter().any(|a| a == "--enable-prefix-caching"));
        assert!(args
            .windows(2)
            .any(|w| w == ["--speculative-method", "dspark"]));
        assert!(args
            .windows(2)
            .any(|w| w == ["--num-speculative-tokens", "5"]));
    }
}
