use std::net::TcpListener;
use std::path::{Path, PathBuf};

use crate::error::{CliError, CliResult};
use crate::{serve_cmd, xengine};

const VLLM_COMPAT_VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), " (nebula-xengine)");

const VLLM_USAGE: &str = "vllm (Nebula + XEngine vLLM-compatible wrapper)\n\
Usage:\n\
  vllm serve <model_path> [OPTIONS]\n\
  vllm --version\n\
  nebula vllm serve <model_path> [OPTIONS]\n\
  python -m vllm.entrypoints.openai.api_server --model <model_path> [OPTIONS]\n\n\
Common options:\n\
  --model, -m PATH                  Model directory (or positional <model_path>)\n\
  --served-model-name NAME [...]    Exposed model name(s) on /v1/models\n\
  --host IP                         Gateway bind address (default: 0.0.0.0)\n\
  --port PORT                       Gateway bind port (default: 8000)\n\
  --api-key KEY                     Optional Bearer token for vLLM inference paths (or VLLM_API_KEY)\n\
  -tp, --tensor-parallel-size N     Mapped to XEngine --world-size\n\
  -dp, --data-parallel-size N       Mapped to XEngine --attention-dp-width\n\
  --gpu-memory-utilization F        KV page calibration factor\n\
  --max-model-len N                 Max prompt + output tokens\n\
  --max-num-seqs N                  Mapped to XEngine --max-seqs\n\
  --max-num-batched-tokens N        Mapped to XEngine --max-step-tokens\n\
  --block-size N                    Mapped to XEngine --page-block-tokens\n\
  --kv-cache-dtype DTYPE            auto | fp8 | bf16\n\
  --enable-prefix-caching           Enable APC (or --no-enable-prefix-caching)\n\
  --enable-sleep-mode               Enable /sleep, /wake_up, /is_sleeping\n\
  --kv-events-config JSON           Mapped to --kv-events-endpoint / --kv-events-topic\n\
  --speculative-config JSON         Mapped to XEngine speculative flags\n\
  --otlp-traces-endpoint URL        OTLP HTTP traces endpoint\n\
  --config PATH                     Optional YAML file of default CLI options\n";

/// Returns `true` when invoked via a `vllm` executable name / symlink.
pub fn is_vllm_invoked(argv0: &str) -> bool {
    let base = Path::new(argv0)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(argv0);
    base == "vllm" || base.eq_ignore_ascii_case("vllm.exe")
}

/// Parsed and translated `vllm serve` / `api_server` execution plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VllmServePlan {
    pub host: String,
    pub port: u16,
    pub model_dir: String,
    pub served_model_name: String,
    pub served_model_aliases: Vec<String>,
    pub api_keys: Vec<String>,
    pub enable_sleep_mode: bool,
    pub world_size: Option<u32>,
    pub xengine_args: Vec<String>,
    pub ignored_flags: Vec<String>,
}

/// Dispatch `vllm ...` or `nebula vllm ...` arguments.
pub async fn dispatch_vllm_argv(args: &[String]) -> CliResult {
    let Some(first) = args.first().map(String::as_str) else {
        print!("{VLLM_USAGE}");
        return Ok(());
    };
    match first {
        "-h" | "--help" | "help" => {
            print!("{VLLM_USAGE}");
            Ok(())
        }
        "-v" | "--version" | "version" => {
            println!("{VLLM_COMPAT_VERSION}");
            Ok(())
        }
        "serve" | "api-server" => {
            let rest = &args[1..];
            if rest.iter().any(|a| a == "-h" || a == "--help") {
                print!("{VLLM_USAGE}");
                return Ok(());
            }
            let plan = parse_vllm_serve_args(rest, std::env::var("VLLM_API_KEY").ok().as_deref())
                .map_err(CliError::general)?;
            run_vllm_serve(plan).await
        }
        other => Err(CliError::general(format!(
            "unsupported vllm subcommand `{other}`; supported subcommands: serve, api-server, --version"
        ))),
    }
}

fn find_ephemeral_loopback_port() -> CliResult<u16> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    Ok(listener.local_addr()?.port())
}

fn write_vllm_health_descriptor(
    health_path: &Path,
    gateway_url: &str,
    engine_url: &str,
    model: &str,
    api_key: Option<&str>,
) -> CliResult {
    let payload = serde_json::json!({
        "gateway_url": gateway_url,
        "engine_url": engine_url,
        "model": model,
        "api_key": api_key,
    });
    let serialized = serde_json::to_vec(&payload)?;
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(health_path)?;
        f.write_all(&serialized)?;
    }
    #[cfg(not(unix))]
    {
        std::fs::write(health_path, serialized)?;
    }
    Ok(())
}

async fn run_vllm_serve(plan: VllmServePlan) -> CliResult {
    for flag in &plan.ignored_flags {
        tracing::info!(flag = %flag, "accepted vLLM compatibility flag as no-op for XEngine");
    }

    let meta_port = find_ephemeral_loopback_port()?;
    let scheduler_port = find_ephemeral_loopback_port()?;
    let engine_port = find_ephemeral_loopback_port()?;

    // Isolate vLLM inference auth from Nebula `/platform/v1/*` control-plane auth:
    // NEVER set `NEBULA_AUTH_DISABLED=1` and NEVER write admin keys into `NEBULA_AUTH_TOKENS`.
    // Gateway reads `NEBULA_VLLM_COMPAT=1` + `NEBULA_VLLM_API_KEYS` strictly for vLLM facade paths,
    // leaving `/platform/v1/*` protected by existing `NEBULA_AUTH_TOKENS` / MetaStore API keys.
    std::env::set_var("NEBULA_VLLM_COMPAT", "1");
    if plan.api_keys.is_empty() {
        std::env::remove_var("NEBULA_VLLM_API_KEYS");
    } else {
        let encoded = serde_json::to_string(&plan.api_keys)?;
        std::env::set_var("NEBULA_VLLM_API_KEYS", encoded);
    }

    if plan.enable_sleep_mode {
        std::env::set_var("NEBULA_VLLM_ENABLE_SLEEP_MODE", "1");
    } else {
        std::env::remove_var("NEBULA_VLLM_ENABLE_SLEEP_MODE");
    }
    if let Some(ws) = plan.world_size {
        std::env::set_var("NEBULA_VLLM_WORLD_SIZE", ws.to_string());
    }
    if !plan.served_model_aliases.is_empty() {
        std::env::set_var(
            "NEBULA_VLLM_MODEL_ALIASES",
            plan.served_model_aliases.join(","),
        );
    }

    let engine_url = format!("http://127.0.0.1:{engine_port}");
    std::env::set_var("NEBULA_VLLM_ENGINE_URL", &engine_url);

    let health_file_path = std::env::var("NEBULA_VLLM_HEALTH_FILE")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from);
    if let Some(ref path) = health_file_path {
        let probe_host = serve_cmd::probe_host_for_bind(&plan.host);
        let gateway_url = format!("http://{probe_host}:{}", plan.port);
        write_vllm_health_descriptor(
            path,
            &gateway_url,
            &engine_url,
            &plan.served_model_name,
            plan.api_keys.first().map(String::as_str),
        )?;
    }

    let stack = serve_cmd::run_up_with_options(serve_cmd::UpOptions {
        data_dir: None,
        meta_port,
        scheduler_port,
        gateway_host: plan.host.clone(),
        gateway_port: plan.port,
        auth_disabled: false,
        xengine: Some((engine_url, plan.served_model_name.clone())),
        allow_slash_model_name: true,
    });
    let res = xengine::run_local_on_port(
        engine_port,
        &plan.served_model_name,
        &plan.xengine_args,
        None,
        true,
        stack,
    )
    .await;
    if let Some(ref path) = health_file_path {
        let _ = std::fs::remove_file(path);
    }
    res
}

/// Flags from upstream vLLM that carry no separate value and are genuinely harmless no-ops on XEngine.
const IGNORED_BOOL_FLAGS: &[&str] = &[
    "--trust-remote-code",
    "--no-trust-remote-code",
    "--enable-chunked-prefill",
    "--no-enable-chunked-prefill",
    "--enable-auto-tool-choice",
    "--disable-log-requests",
    "--enable-log-requests",
    "--disable-log-stats",
    "--disable-uvicorn-access-log",
    "--enforce-eager",
    "--disable-custom-all-reduce",
    "--disable-frontend-multiprocessing",
    "--enable-reasoning",
    "--enable-expert-parallel",
    "--disable-sliding-window",
    "--disable-mm-preprocessor-cache",
    "--enable-prompt-tokens-details",
    "--enable-force-include-usage",
    "--async-scheduling",
    "--no-async-scheduling",
    "--use-v2-block-manager",
];

/// Flags from upstream vLLM that take one value and are harmless operational no-ops on XEngine.
/// Security-sensitive (TLS) and output/template/tokenizer-altering flags are intentionally
/// NOT listed here and fail closed in `parse_layer`.
const IGNORED_VALUE_FLAGS: &[&str] = &[
    "--uvicorn-log-level",
    "--download-dir",
    "--swap-space",
    "--cpu-offload-gb",
    "--distributed-executor-backend",
    "--scheduling-policy",
    "--preemption-mode",
    "--num-scheduler-steps",
    "--compilation-config",
    "-O",
    "--attention-backend",
    "--api-server-count",
    "-asc",
    "--max-num-partial-prefills",
    "--long-prefill-token-threshold",
    "--enable-metrics",
    "--dtype",
    "--quantization",
    "-q",
    "--load-format",
    "--tool-call-parser",
    "--reasoning-parser",
    "--max-logprobs",
    "--limit-mm-per-prompt",
    "--mm-processor-kwargs",
    "--seed",
];

/// Flags that alter transport security (TLS) or model tokenization/templating/output semantics
/// and MUST fail closed rather than being silently ignored.
const UNSUPPORTED_SECURITY_OR_SEMANTIC_VALUE_FLAGS: &[&str] = &[
    "--ssl-keyfile",
    "--ssl-certfile",
    "--ssl-ca-certs",
    "--ssl-cert-reqs",
    "--tokenizer",
    "--tokenizer-revision",
    "--chat-template",
    "--chat-template-content-format",
    "--default-chat-template-kwargs",
    "--override-generation-config",
    "--generation-config",
    "--hf-overrides",
    "--revision",
    "--code-revision",
    "--response-role",
    "--root-path",
    "--allowed-origins",
    "--allowed-methods",
    "--allowed-headers",
];

/// Native XEngine value flags allowed through unchanged for mixed/power-user launches.
const NATIVE_XENGINE_VALUE_FLAGS: &[&str] = &[
    "--world-size",
    "--attention-dp-width",
    "--max-seqs",
    "--max-step-tokens",
    "--max-prefill-chunk",
    "--page-block-tokens",
    "--num-kv-pages",
    "--tokenizer-mode",
    "--max-waiting-requests",
    "--drain-timeout-secs",
    "--python",
    "--worker-root",
    "--ready-timeout-secs",
    "--step-timeout-secs",
    "--hardware",
    "--kv-events-endpoint",
    "--kv-events-topic",
    "--speculative-method",
    "--num-speculative-tokens",
    "--prompt-lookup-max",
    "--prompt-lookup-min",
    "--apc-gdn-node-tokens",
    "--apc-eviction-policy",
    "--dram-kv-blocks",
];

/// Native XEngine boolean flags allowed through unchanged.
const NATIVE_XENGINE_BOOL_FLAGS: &[&str] = &[
    "--allow-remote-metrics",
    "--no-allow-remote-metrics",
    "--dynamic-prefill-budget",
    "--no-dynamic-prefill-budget",
    "--spec-mixed-prefill",
    "--spec-greedy-only",
    "--disable-vision",
    "--no-disable-vision",
    "--enable-hot-reload",
    "--no-enable-hot-reload",
];

fn expand_yaml_config_args(path: &Path) -> Result<Vec<String>, String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| format!("failed to read --config {}: {e}", path.display()))?;
    let val: serde_yaml::Value = serde_yaml::from_str(&raw)
        .map_err(|e| format!("invalid YAML in --config {}: {e}", path.display()))?;
    let Some(map) = val.as_mapping() else {
        return Err(format!(
            "--config {} must contain a YAML mapping",
            path.display()
        ));
    };
    let mut out = Vec::new();
    for (k, v) in map {
        let Some(key_raw) = k.as_str() else {
            continue;
        };
        let flag = format!("--{}", key_raw.replace('_', "-"));
        match v {
            serde_yaml::Value::Bool(true) => out.push(flag),
            serde_yaml::Value::Bool(false) => {
                if flag == "--enable-prefix-caching" {
                    out.push("--no-enable-prefix-caching".to_owned());
                } else if flag == "--enable-sleep-mode" {
                    out.push("--no-enable-sleep-mode".to_owned());
                }
            }
            serde_yaml::Value::Null => {}
            serde_yaml::Value::String(s) => {
                out.push(flag);
                out.push(s.clone());
            }
            serde_yaml::Value::Number(n) => {
                out.push(flag);
                out.push(n.to_string());
            }
            serde_yaml::Value::Sequence(seq) => {
                out.push(flag);
                for item in seq {
                    match item {
                        serde_yaml::Value::String(s) => out.push(s.clone()),
                        serde_yaml::Value::Number(n) => out.push(n.to_string()),
                        other => {
                            let encoded = serde_json::to_string(other).map_err(|e| {
                                format!("failed to serialize YAML sequence item: {e}")
                            })?;
                            out.push(encoded);
                        }
                    }
                }
            }
            serde_yaml::Value::Mapping(_) => {
                let encoded = serde_json::to_string(v)
                    .map_err(|e| format!("failed to serialize YAML object for {flag}: {e}"))?;
                out.push(flag);
                out.push(encoded);
            }
            serde_yaml::Value::Tagged(_) => {}
        }
    }
    Ok(out)
}

fn split_flag_and_inline_value(arg: &str) -> (&str, Option<&str>) {
    if arg.starts_with('-') {
        if let Some((flag, val)) = arg.split_once('=') {
            return (flag, Some(val));
        }
    }
    (arg, None)
}

fn take_value(
    flag: &str,
    inline: Option<&str>,
    tokens: &[String],
    idx: &mut usize,
) -> Result<String, String> {
    if let Some(v) = inline {
        return Ok(v.to_owned());
    }
    let Some(next) = tokens.get(*idx + 1) else {
        return Err(format!("missing value for `{flag}`"));
    };
    *idx += 1;
    Ok(next.clone())
}

fn normalize_kv_cache_dtype(raw: &str) -> Result<String, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "auto" => Ok("auto".to_owned()),
        "fp8" | "fp8_e4m3" | "fp8_e5m2" => Ok("fp8".to_owned()),
        "bf16" | "bfloat16" => Ok("bf16".to_owned()),
        other => Err(format!(
            "unsupported --kv-cache-dtype `{other}` (expected auto, fp8, or bf16)"
        )),
    }
}

fn parse_kv_events_config(raw: &str, out: &mut Vec<String>) -> Result<(), String> {
    let val: serde_json::Value = serde_json::from_str(raw)
        .map_err(|e| format!("invalid JSON for --kv-events-config: {e}"))?;
    let Some(obj) = val.as_object() else {
        return Err("--kv-events-config must be a JSON object".to_owned());
    };
    let enabled = obj
        .get("enable_kv_cache_events")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(true);
    if !enabled {
        return Ok(());
    }
    if let Some(endpoint) = obj.get("endpoint").and_then(serde_json::Value::as_str) {
        if !endpoint.trim().is_empty() {
            out.push("--kv-events-endpoint".to_owned());
            out.push(endpoint.trim().to_owned());
        }
    }
    if let Some(topic) = obj.get("topic").and_then(serde_json::Value::as_str) {
        if !topic.trim().is_empty() {
            out.push("--kv-events-topic".to_owned());
            out.push(topic.trim().to_owned());
        }
    }
    Ok(())
}

fn parse_speculative_config(raw: &str, out: &mut Vec<String>) -> Result<(), String> {
    let val: serde_json::Value = serde_json::from_str(raw)
        .map_err(|e| format!("invalid JSON for --speculative-config: {e}"))?;
    let Some(obj) = val.as_object() else {
        return Err("--speculative-config must be a JSON object".to_owned());
    };
    if let Some(method) = obj.get("method").and_then(serde_json::Value::as_str) {
        let mapped = match method.trim().to_ascii_lowercase().as_str() {
            "mtp" | "deepseek_mtp" | "qwen3_next_mtp" => "mtp",
            "ngram" | "prompt_lookup" => "ngram",
            "none" => "none",
            other => {
                return Err(format!(
                    "unsupported speculative method `{other}` in --speculative-config (supported: mtp, ngram, none)"
                ));
            }
        };
        out.push("--speculative-method".to_owned());
        out.push(mapped.to_owned());
    }
    if let Some(n) = obj
        .get("num_speculative_tokens")
        .and_then(serde_json::Value::as_u64)
    {
        out.push("--num-speculative-tokens".to_owned());
        out.push(n.to_string());
    }
    if let Some(max_k) = obj
        .get("prompt_lookup_max")
        .and_then(serde_json::Value::as_u64)
    {
        out.push("--prompt-lookup-max".to_owned());
        out.push(max_k.to_string());
    }
    if let Some(min_k) = obj
        .get("prompt_lookup_min")
        .and_then(serde_json::Value::as_u64)
    {
        out.push("--prompt-lookup-min".to_owned());
        out.push(min_k.to_string());
    }
    Ok(())
}

fn push_kv_flag(args: &mut Vec<String>, flag: &str, value: String) {
    args.push(flag.to_owned());
    args.push(value);
}

fn append_api_keys(raw: &str, source: &str, target: &mut Vec<String>) -> Result<(), String> {
    let mut added = 0usize;
    for part in raw.split(',') {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            return Err(format!(
                "invalid {source}: contains empty API key entry (refusing to fall back to open auth)"
            ));
        }
        if !target.iter().any(|k| k == trimmed) {
            target.push(trimmed.to_owned());
        }
        added += 1;
    }
    if added == 0 {
        return Err(format!(
            "invalid {source}: must specify at least one non-empty API key"
        ));
    }
    Ok(())
}

#[derive(Default)]
struct ParsedLayer {
    host: Option<String>,
    port: Option<u16>,
    model_dir: Option<String>,
    served_names: Vec<String>,
    api_keys: Vec<String>,
    enable_sleep_mode: Option<bool>,
    world_size: Option<u32>,
    xengine_args: Vec<String>,
    ignored_flags: Vec<String>,
}

fn parse_layer(tokens: &[String], ignore_unknown: bool) -> Result<ParsedLayer, String> {
    let mut layer = ParsedLayer::default();
    let mut idx = 0;
    while idx < tokens.len() {
        let token = &tokens[idx];
        if !token.starts_with('-') {
            if layer.model_dir.is_none() {
                layer.model_dir = Some(token.clone());
                idx += 1;
                continue;
            }
            return Err(format!("unexpected positional argument `{token}`"));
        }

        let (flag, inline) = split_flag_and_inline_value(token);
        match flag {
            "--model" | "-m" | "--model-dir" => {
                layer.model_dir = Some(take_value(flag, inline, tokens, &mut idx)?);
            }
            "--host" => {
                layer.host = Some(take_value(flag, inline, tokens, &mut idx)?);
            }
            "--port" => {
                let raw = take_value(flag, inline, tokens, &mut idx)?;
                let parsed = raw
                    .parse::<u16>()
                    .map_err(|_| format!("invalid --port `{raw}`"))?;
                layer.port = Some(parsed);
            }
            "--served-model-name" => {
                let first = take_value(flag, inline, tokens, &mut idx)?;
                for part in first.split(',') {
                    let trimmed = part.trim();
                    if !trimmed.is_empty() {
                        layer.served_names.push(trimmed.to_owned());
                    }
                }
                if inline.is_none() {
                    while let Some(next) = tokens.get(idx + 1) {
                        if next.starts_with('-') {
                            break;
                        }
                        idx += 1;
                        for part in next.split(',') {
                            let trimmed = part.trim();
                            if !trimmed.is_empty() {
                                layer.served_names.push(trimmed.to_owned());
                            }
                        }
                    }
                }
            }
            "--api-key" => {
                let raw = take_value(flag, inline, tokens, &mut idx)?;
                append_api_keys(&raw, "--api-key", &mut layer.api_keys)?;
            }
            "--tensor-parallel-size" | "-tp" | "--world-size" => {
                let raw = take_value(flag, inline, tokens, &mut idx)?;
                let n: u32 = raw.parse().map_err(|_| format!("invalid {flag} `{raw}`"))?;
                if n == 0 {
                    return Err(format!("{flag} must be >= 1"));
                }
                layer.world_size = Some(n);
                push_kv_flag(&mut layer.xengine_args, "--world-size", n.to_string());
            }
            "--data-parallel-size" | "-dp" | "--attention-dp-width" => {
                let raw = take_value(flag, inline, tokens, &mut idx)?;
                let n: u32 = raw.parse().map_err(|_| format!("invalid {flag} `{raw}`"))?;
                if n == 0 {
                    return Err(format!("{flag} must be >= 1"));
                }
                push_kv_flag(
                    &mut layer.xengine_args,
                    "--attention-dp-width",
                    n.to_string(),
                );
            }
            "--pipeline-parallel-size" | "-pp" => {
                let raw = take_value(flag, inline, tokens, &mut idx)?;
                let n: u32 = raw.parse().map_err(|_| format!("invalid {flag} `{raw}`"))?;
                if n != 1 {
                    return Err(format!(
                        "--pipeline-parallel-size={n} is not supported by XEngine (only 1 is supported)"
                    ));
                }
                layer.ignored_flags.push(format!("{flag}={n}"));
            }
            "--gpu-memory-utilization" => {
                let raw = take_value(flag, inline, tokens, &mut idx)?;
                push_kv_flag(&mut layer.xengine_args, "--gpu-memory-utilization", raw);
            }
            "--max-model-len" => {
                let raw = take_value(flag, inline, tokens, &mut idx)?;
                push_kv_flag(&mut layer.xengine_args, "--max-model-len", raw);
            }
            "--max-num-seqs" | "--max-seqs" => {
                let raw = take_value(flag, inline, tokens, &mut idx)?;
                push_kv_flag(&mut layer.xengine_args, "--max-seqs", raw);
            }
            "--max-num-batched-tokens" | "--max-step-tokens" => {
                let raw = take_value(flag, inline, tokens, &mut idx)?;
                push_kv_flag(&mut layer.xengine_args, "--max-step-tokens", raw);
            }
            "--block-size" | "--page-block-tokens" => {
                let raw = take_value(flag, inline, tokens, &mut idx)?;
                push_kv_flag(&mut layer.xengine_args, "--page-block-tokens", raw);
            }
            "--kv-cache-dtype" => {
                let raw = take_value(flag, inline, tokens, &mut idx)?;
                let normalized = normalize_kv_cache_dtype(&raw)?;
                push_kv_flag(&mut layer.xengine_args, "--kv-cache-dtype", normalized);
            }
            "--enable-prefix-caching" => {
                layer
                    .xengine_args
                    .push("--enable-prefix-caching".to_owned());
            }
            "--no-enable-prefix-caching" => {
                layer
                    .xengine_args
                    .push("--no-enable-prefix-caching".to_owned());
            }
            "--enable-sleep-mode" => {
                layer.enable_sleep_mode = Some(true);
                layer.xengine_args.push("--enable-sleep-mode".to_owned());
            }
            "--no-enable-sleep-mode" => {
                layer.enable_sleep_mode = Some(false);
                layer.xengine_args.push("--no-enable-sleep-mode".to_owned());
            }
            "--otlp-traces-endpoint" => {
                let raw = take_value(flag, inline, tokens, &mut idx)?;
                push_kv_flag(&mut layer.xengine_args, "--otlp-traces-endpoint", raw);
            }
            "--kv-events-config" => {
                let raw = take_value(flag, inline, tokens, &mut idx)?;
                parse_kv_events_config(&raw, &mut layer.xengine_args)?;
            }
            "--speculative-config" => {
                let raw = take_value(flag, inline, tokens, &mut idx)?;
                parse_speculative_config(&raw, &mut layer.xengine_args)?;
            }
            "--enable-lora" | "--headless" | "--grpc" => {
                return Err(format!(
                    "`{flag}` is not supported by the Nebula + XEngine vLLM wrapper"
                ));
            }
            f if UNSUPPORTED_SECURITY_OR_SEMANTIC_VALUE_FLAGS.contains(&f) => {
                let _ = take_value(flag, inline, tokens, &mut idx)?;
                return Err(format!(
                    "`{f}` is not supported by the Nebula + XEngine vLLM wrapper (refusing to silently ignore TLS or output-altering option)"
                ));
            }
            f if NATIVE_XENGINE_VALUE_FLAGS.contains(&f) => {
                let raw = take_value(flag, inline, tokens, &mut idx)?;
                push_kv_flag(&mut layer.xengine_args, f, raw);
            }
            f if NATIVE_XENGINE_BOOL_FLAGS.contains(&f) => {
                layer.xengine_args.push(f.to_owned());
            }
            f if IGNORED_BOOL_FLAGS.contains(&f) => {
                layer.ignored_flags.push(f.to_owned());
            }
            f if IGNORED_VALUE_FLAGS.contains(&f) => {
                let _ = take_value(flag, inline, tokens, &mut idx)?;
                layer.ignored_flags.push(f.to_owned());
            }
            unknown => {
                if ignore_unknown {
                    layer.ignored_flags.push(unknown.to_owned());
                    if inline.is_none()
                        && tokens
                            .get(idx + 1)
                            .is_some_and(|next| !next.starts_with('-'))
                    {
                        idx += 1;
                    }
                } else {
                    return Err(format!(
                        "unsupported vLLM option `{unknown}` (set NEBULA_VLLM_IGNORE_UNKNOWN_ARGS=1 to ignore unrecognized flags)"
                    ));
                }
            }
        }
        idx += 1;
    }
    Ok(layer)
}

/// Parse vLLM `serve` / `api_server` CLI arguments into a concrete [`VllmServePlan`],
/// with explicit CLI flags cleanly overriding any `--config <yaml>` defaults.
pub fn parse_vllm_serve_args(
    raw_args: &[String],
    env_api_key: Option<&str>,
) -> Result<VllmServePlan, String> {
    let mut yaml_tokens: Vec<String> = Vec::new();
    let mut cli_tokens: Vec<String> = Vec::new();
    let mut i = 0;
    while i < raw_args.len() {
        let (flag, inline) = split_flag_and_inline_value(&raw_args[i]);
        if flag == "--config" {
            let cfg_path = take_value(flag, inline, raw_args, &mut i)?;
            yaml_tokens.extend(expand_yaml_config_args(&PathBuf::from(cfg_path))?);
        } else {
            cli_tokens.push(raw_args[i].clone());
        }
        i += 1;
    }

    let ignore_unknown = std::env::var("NEBULA_VLLM_IGNORE_UNKNOWN_ARGS")
        .ok()
        .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes"));

    let yaml = parse_layer(&yaml_tokens, ignore_unknown)?;
    let cli = parse_layer(&cli_tokens, ignore_unknown)?;

    let host = cli
        .host
        .or(yaml.host)
        .unwrap_or_else(|| "0.0.0.0".to_owned());
    let port = cli.port.or(yaml.port).unwrap_or(8000);
    let model_dir = cli.model_dir.or(yaml.model_dir).ok_or_else(|| {
        "missing model path: pass `vllm serve <model_path>` or `--model <model_path>`".to_owned()
    })?;
    let served_names = if !cli.served_names.is_empty() {
        cli.served_names
    } else {
        yaml.served_names
    };
    let mut api_keys = if !cli.api_keys.is_empty() {
        cli.api_keys
    } else {
        yaml.api_keys
    };
    if api_keys.is_empty() {
        if let Some(env_key) = env_api_key {
            append_api_keys(env_key, "VLLM_API_KEY", &mut api_keys)?;
        }
    }
    let enable_sleep_mode = cli
        .enable_sleep_mode
        .or(yaml.enable_sleep_mode)
        .unwrap_or(false);
    let world_size = cli.world_size.or(yaml.world_size);

    let derived_default_name = Path::new(&model_dir)
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(&model_dir)
        .to_owned();
    let served_model_name = served_names
        .first()
        .cloned()
        .unwrap_or(derived_default_name);
    let served_model_aliases = if served_names.len() > 1 {
        served_names[1..].to_vec()
    } else {
        Vec::new()
    };

    let mut final_xengine_args = vec!["--model-dir".to_owned(), model_dir.clone()];
    final_xengine_args.extend(yaml.xengine_args);
    final_xengine_args.extend(cli.xengine_args);

    let mut ignored_flags = yaml.ignored_flags;
    ignored_flags.extend(cli.ignored_flags);

    Ok(VllmServePlan {
        host,
        port,
        model_dir,
        served_model_name,
        served_model_aliases,
        api_keys,
        enable_sleep_mode,
        world_size,
        xengine_args: final_xengine_args,
        ignored_flags,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|v| (*v).to_owned()).collect()
    }

    #[test]
    fn detects_vllm_argv0_basename() {
        assert!(is_vllm_invoked("vllm"));
        assert!(is_vllm_invoked("/usr/local/bin/vllm"));
        assert!(!is_vllm_invoked("/usr/local/bin/nebula"));
    }

    #[test]
    fn translates_standard_vllm_serve_flags_to_xengine() {
        let plan = parse_vllm_serve_args(
            &s(&[
                "/data/models/Qwen3.8-Flash-Next",
                "--host",
                "0.0.0.0",
                "--port=8000",
                "-tp",
                "8",
                "-dp",
                "2",
                "--max-model-len",
                "65536",
                "--max-num-seqs",
                "64",
                "--max-num-batched-tokens",
                "8192",
                "--block-size",
                "16",
                "--gpu-memory-utilization",
                "0.92",
                "--kv-cache-dtype",
                "fp8_e4m3",
                "--served-model-name",
                "qwen-prod",
                "qwen-alias",
                "--enable-prefix-caching",
                "--enable-sleep-mode",
                "--trust-remote-code",
                "--dtype",
                "bfloat16",
                "--enable-auto-tool-choice",
                "--tool-call-parser",
                "hermes",
                "--reasoning-parser",
                "qwen3",
                "--disable-log-requests",
                "--kv-events-config",
                r#"{"enable_kv_cache_events":true,"endpoint":"tcp://127.0.0.1:5557","topic":"kv/0"}"#,
                "--speculative-config",
                r#"{"method":"mtp","num_speculative_tokens":3}"#,
            ]),
            Some("env-secret"),
        )
        .expect("parse should succeed");

        assert_eq!(plan.host, "0.0.0.0");
        assert_eq!(plan.port, 8000);
        assert_eq!(plan.model_dir, "/data/models/Qwen3.8-Flash-Next");
        assert_eq!(plan.served_model_name, "qwen-prod");
        assert_eq!(plan.served_model_aliases, vec!["qwen-alias"]);
        assert_eq!(plan.api_keys, vec!["env-secret"]);
        assert!(plan.enable_sleep_mode);
        assert_eq!(plan.world_size, Some(8));
        assert!(plan
            .xengine_args
            .windows(2)
            .any(|w| w == ["--model-dir", "/data/models/Qwen3.8-Flash-Next"]));
        assert!(plan
            .xengine_args
            .windows(2)
            .any(|w| w == ["--world-size", "8"]));
        assert!(plan
            .xengine_args
            .windows(2)
            .any(|w| w == ["--attention-dp-width", "2"]));
        assert!(plan
            .xengine_args
            .windows(2)
            .any(|w| w == ["--max-seqs", "64"]));
        assert!(plan
            .xengine_args
            .windows(2)
            .any(|w| w == ["--max-step-tokens", "8192"]));
        assert!(plan
            .xengine_args
            .windows(2)
            .any(|w| w == ["--page-block-tokens", "16"]));
        assert!(plan
            .xengine_args
            .windows(2)
            .any(|w| w == ["--kv-cache-dtype", "fp8"]));
        assert!(plan
            .xengine_args
            .windows(2)
            .any(|w| w == ["--kv-events-endpoint", "tcp://127.0.0.1:5557"]));
        assert!(plan
            .xengine_args
            .windows(2)
            .any(|w| w == ["--kv-events-topic", "kv/0"]));
        assert!(plan
            .xengine_args
            .windows(2)
            .any(|w| w == ["--speculative-method", "mtp"]));
        assert!(plan
            .xengine_args
            .windows(2)
            .any(|w| w == ["--num-speculative-tokens", "3"]));
        assert!(plan
            .ignored_flags
            .iter()
            .any(|f| f == "--trust-remote-code"));
    }

    #[test]
    fn cli_explicitly_overrides_yaml_model_served_name_and_api_key() {
        let tmp = std::env::temp_dir().join(format!(
            "nebula_vllm_cfg_override_{}.yaml",
            std::process::id()
        ));
        std::fs::write(
            &tmp,
            "model: /weights/from-yaml\n\
             served_model_name: yaml-model\n\
             api_key: yaml-secret\n\
             tensor_parallel_size: 4\n\
             port: 9000\n\
             enable_prefix_caching: false\n",
        )
        .expect("write yaml");

        let plan = parse_vllm_serve_args(
            &s(&[
                "/weights/from-cli-positional",
                "--config",
                &tmp.display().to_string(),
                "--port",
                "8088",
                "--served-model-name",
                "cli-model",
                "--api-key",
                "cli-secret",
            ]),
            Some("env-secret"),
        )
        .expect("cli should cleanly override yaml");
        let _ = std::fs::remove_file(&tmp);

        assert_eq!(plan.model_dir, "/weights/from-cli-positional");
        assert_eq!(plan.served_model_name, "cli-model");
        assert!(plan.served_model_aliases.is_empty());
        assert_eq!(plan.api_keys, vec!["cli-secret"]);
        assert_eq!(plan.port, 8088);
        assert_eq!(plan.world_size, Some(4));
        assert!(plan
            .xengine_args
            .iter()
            .any(|a| a == "--no-enable-prefix-caching"));
    }

    #[test]
    fn rejects_tls_semantic_and_unsupported_capabilities_fail_closed() {
        assert!(parse_vllm_serve_args(&s(&[]), None).is_err());
        for bad in [
            s(&["/m", "--pipeline-parallel-size", "2"]),
            s(&["/m", "--enable-lora"]),
            s(&["/m", "--ssl-keyfile", "/k.pem"]),
            s(&["/m", "--ssl-certfile", "/c.pem"]),
            s(&["/m", "--tokenizer", "/other/tok"]),
            s(&["/m", "--chat-template", "/custom.jinja"]),
            s(&["/m", "--api-key", ""]),
            s(&["/m", "--api-key", " , "]),
            s(&["/m", "--api-key", "k1,"]),
            s(&["/m", "--definitely-not-a-real-flag"]),
        ] {
            assert!(
                parse_vllm_serve_args(&bad, None).is_err(),
                "expected fail-closed error for {bad:?}"
            );
        }
        assert!(parse_vllm_serve_args(&s(&["/m"]), Some("")).is_err());
        assert!(parse_vllm_serve_args(&s(&["/m"]), Some(" , ")).is_err());
    }
}
