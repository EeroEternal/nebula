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
  --device TYPE                     Hardware backend: auto|cuda|sm120|npu|ascend|rocm|hip|dcu|bw1000|ppu|sail\n\
  --config PATH                     Optional YAML file of default CLI options\n\n\
XEngine environment channels (lowest -> highest precedence: XENGINE_SERVE_CONFIG < XENGINE_EXTRA_ARGS < --config < CLI):\n\
  XENGINE_SERVE_CONFIG              Optional YAML defaults file for native XEngine / vLLM flags\n\
  XENGINE_EXTRA_ARGS                Optional shell-quoted extra XEngine / vLLM flags\n";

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
    pub xengine_backend: Option<String>,
    pub xengine_args: Vec<String>,
    pub ignored_flags: Vec<String>,
}

/// Environment inputs read by the vLLM-compatible wrapper.
#[derive(Debug, Default, Clone, Copy)]
pub struct VllmEnvConfig<'a> {
    pub vllm_api_key: Option<&'a str>,
    pub xengine_serve_config: Option<&'a str>,
    pub xengine_extra_args: Option<&'a str>,
    pub ignore_unknown_args: bool,
}

fn ignore_unknown_args_from_env() -> bool {
    std::env::var("NEBULA_VLLM_IGNORE_UNKNOWN_ARGS")
        .ok()
        .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes"))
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
            let vllm_api_key = std::env::var("VLLM_API_KEY").ok();
            let xengine_serve_config = std::env::var("XENGINE_SERVE_CONFIG").ok();
            let xengine_extra_args = std::env::var("XENGINE_EXTRA_ARGS").ok();
            let env_cfg = VllmEnvConfig {
                vllm_api_key: vllm_api_key.as_deref(),
                xengine_serve_config: xengine_serve_config.as_deref(),
                xengine_extra_args: xengine_extra_args.as_deref(),
                ignore_unknown_args: ignore_unknown_args_from_env(),
            };
            let plan = parse_vllm_serve_args_with_env(rest, &env_cfg).map_err(CliError::general)?;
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
    if let Some(ref backend) = plan.xengine_backend {
        std::env::set_var("XENGINE_BACKEND", backend);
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
    "--max-mixed-step-tokens",
    "--max-prefill-coalesce-wait-ms",
    "--fused-prefill-window-us",
    "--prefill-policy",
    "--prefill-starvation-cap-ms",
    "--max-consecutive-prefills",
    "--prefill-chunk-share",
    "--prefill-chunk-share-allowance",
    "--kv-loading-area-ratio",
    "--kv-soft-pin-max-depth-tokens",
    "--allreduce-blocks",
    "--allreduce-threads",
    "--ep-placement-scope",
    "--ep-active-extra-replicas",
    "--shared-l2-backend",
    "--shared-l2-master",
    "--shared-l2-metadata-server",
    "--shared-l2-protocol",
    "--shared-l2-rdma-devices",
    "--shared-l2-local-hostname",
    "--shared-l2-segment-mb",
    "--shared-l2-min-pull-tokens",
    "--hardware",
    "--kv-events-endpoint",
    "--kv-events-topic",
    "--speculative-method",
    "--num-speculative-tokens",
    "--max-spec-batch-size",
    "--spec-high-batch-threshold",
    "--spec-high-batch-tokens",
    "--spec-adaptive-policy",
    "--spec-adaptive-approval-registry",
    "--spec-adaptive-actual-wheel",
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

fn expand_yaml_config_args(path: &Path, source_label: &str) -> Result<Vec<String>, String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| format!("failed to read {source_label} {}: {e}", path.display()))?;
    let val: serde_yaml::Value = serde_yaml::from_str(&raw)
        .map_err(|e| format!("invalid YAML in {source_label} {}: {e}", path.display()))?;
    let Some(map) = val.as_mapping() else {
        return Err(format!(
            "{source_label} {} must contain a YAML mapping",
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
            serde_yaml::Value::Bool(false) => out.push(format!("{flag}=false")),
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

fn negated_bool_flag(flag: &str) -> Option<&'static str> {
    match flag {
        "--enable-prefix-caching" => Some("--no-enable-prefix-caching"),
        "--enable-sleep-mode" => Some("--no-enable-sleep-mode"),
        "--allow-remote-metrics" => Some("--no-allow-remote-metrics"),
        "--dynamic-prefill-budget" => Some("--no-dynamic-prefill-budget"),
        "--disable-vision" => Some("--no-disable-vision"),
        "--enable-hot-reload" => Some("--no-enable-hot-reload"),
        _ => None,
    }
}

fn normalize_device_to_xengine_backend(raw: &str) -> Result<String, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "auto" => Ok("auto".to_owned()),
        "cuda" => Ok("cuda".to_owned()),
        "sm120" => Ok("sm120".to_owned()),
        "npu" | "ascend" => Ok("ascend".to_owned()),
        "rocm" | "hip" | "dcu" | "bw1000" => Ok("dcu".to_owned()),
        "ppu" | "sail" => Ok("sail".to_owned()),
        other => Err(format!(
            "unsupported --device `{other}` (expected auto, cuda, sm120, npu, ascend, rocm, hip, dcu, bw1000, ppu, or sail)"
        )),
    }
}

/// Parse a POSIX-style shell argument string (e.g. `XENGINE_EXTRA_ARGS`), failing closed on
/// unterminated quotes or trailing escapes.
fn split_shell_args(raw: &str, source: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut token_started = false;
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = raw.chars().peekable();

    while let Some(ch) = chars.next() {
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                current.push(ch);
            }
            continue;
        }
        if in_double {
            match ch {
                '"' => in_double = false,
                '\\' => {
                    let Some(next) = chars.next() else {
                        return Err(format!(
                            "invalid {source}: unterminated escape in double quotes"
                        ));
                    };
                    if matches!(next, '"' | '\\' | '$' | '`') {
                        current.push(next);
                    } else {
                        current.push('\\');
                        current.push(next);
                    }
                }
                other => current.push(other),
            }
            continue;
        }
        match ch {
            '\'' => {
                in_single = true;
                token_started = true;
            }
            '"' => {
                in_double = true;
                token_started = true;
            }
            '\\' => {
                let Some(next) = chars.next() else {
                    return Err(format!("invalid {source}: trailing backslash"));
                };
                current.push(next);
                token_started = true;
            }
            c if c.is_ascii_whitespace() => {
                if token_started {
                    out.push(std::mem::take(&mut current));
                    token_started = false;
                }
            }
            other => {
                current.push(other);
                token_started = true;
            }
        }
    }

    if in_single {
        return Err(format!("invalid {source}: unterminated single quote"));
    }
    if in_double {
        return Err(format!("invalid {source}: unterminated double quote"));
    }
    if token_started {
        out.push(current);
    }
    Ok(out)
}

fn parse_optional_bool_inline(flag: &str, inline: Option<&str>) -> Result<bool, String> {
    match inline {
        None => Ok(true),
        Some(raw) => match raw.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" => Ok(true),
            "false" | "0" | "no" => Ok(false),
            other => Err(format!(
                "invalid boolean value `{other}` for `{flag}` (expected true or false)"
            )),
        },
    }
}

fn canonical_xengine_flag_key(flag: &str) -> &str {
    match flag {
        "--no-enable-prefix-caching" => "--enable-prefix-caching",
        "--no-enable-sleep-mode" => "--enable-sleep-mode",
        "--no-allow-remote-metrics" => "--allow-remote-metrics",
        "--no-dynamic-prefill-budget" => "--dynamic-prefill-budget",
        "--no-disable-vision" => "--disable-vision",
        "--no-enable-hot-reload" => "--enable-hot-reload",
        other => other,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum XEngineArgAction {
    SetValue { flag: String, value: String },
    SetBool { flag: String },
    ClearFlag { canonical_key: String },
}

const SPECULATIVE_ALL_DEPENDENT_FLAGS: &[&str] = &[
    "--num-speculative-tokens",
    "--max-spec-batch-size",
    "--spec-high-batch-threshold",
    "--spec-high-batch-tokens",
    "--spec-adaptive-policy",
    "--spec-adaptive-approval-registry",
    "--spec-adaptive-actual-wheel",
    "--prompt-lookup-max",
    "--prompt-lookup-min",
    "--spec-greedy-only",
    "--spec-mixed-prefill",
];

const SPECULATIVE_NGRAM_ONLY_FLAGS: &[&str] = &["--prompt-lookup-max", "--prompt-lookup-min"];

fn merge_xengine_args(model_dir: &str, layers: &[&ParsedLayer]) -> Vec<String> {
    let mut entries: Vec<(String, Vec<String>)> = vec![(
        "--model-dir".to_owned(),
        vec!["--model-dir".to_owned(), model_dir.to_owned()],
    )];

    for layer in layers {
        if let Some(ref method) = layer.speculative_method {
            if method == "none" {
                entries.retain(|(existing, _)| {
                    !SPECULATIVE_ALL_DEPENDENT_FLAGS.contains(&existing.as_str())
                });
            } else if method != "ngram" {
                entries.retain(|(existing, _)| {
                    !SPECULATIVE_NGRAM_ONLY_FLAGS.contains(&existing.as_str())
                });
            }
        }

        for action in &layer.xengine_args {
            match action {
                XEngineArgAction::SetValue { flag, value } => {
                    let key = flag.clone();
                    let tokens = vec![flag.clone(), value.clone()];
                    if let Some(pos) = entries.iter().position(|(existing, _)| existing == &key) {
                        entries[pos].1 = tokens;
                    } else {
                        entries.push((key, tokens));
                    }
                }
                XEngineArgAction::SetBool { flag } => {
                    let key = canonical_xengine_flag_key(flag).to_owned();
                    let tokens = vec![flag.clone()];
                    if let Some(pos) = entries.iter().position(|(existing, _)| existing == &key) {
                        entries[pos].1 = tokens;
                    } else {
                        entries.push((key, tokens));
                    }
                }
                XEngineArgAction::ClearFlag { canonical_key } => {
                    entries.retain(|(existing, _)| existing != canonical_key);
                }
            }
        }
    }

    entries.into_iter().flat_map(|(_, toks)| toks).collect()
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

fn parse_kv_events_config(raw: &str, out: &mut Vec<XEngineArgAction>) -> Result<(), String> {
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
        out.push(XEngineArgAction::ClearFlag {
            canonical_key: "--kv-events-endpoint".to_owned(),
        });
        out.push(XEngineArgAction::ClearFlag {
            canonical_key: "--kv-events-topic".to_owned(),
        });
        return Ok(());
    }
    if let Some(endpoint) = obj.get("endpoint").and_then(serde_json::Value::as_str) {
        if !endpoint.trim().is_empty() {
            push_kv_flag(out, "--kv-events-endpoint", endpoint.trim().to_owned());
        }
    }
    if let Some(topic) = obj.get("topic").and_then(serde_json::Value::as_str) {
        if !topic.trim().is_empty() {
            push_kv_flag(out, "--kv-events-topic", topic.trim().to_owned());
        }
    }
    Ok(())
}

fn parse_speculative_config(
    raw: &str,
    out: &mut Vec<XEngineArgAction>,
    speculative_method: &mut Option<String>,
) -> Result<(), String> {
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
        *speculative_method = Some(mapped.to_owned());
        push_kv_flag(out, "--speculative-method", mapped.to_owned());
    }
    if let Some(n) = obj
        .get("num_speculative_tokens")
        .and_then(serde_json::Value::as_u64)
    {
        push_kv_flag(out, "--num-speculative-tokens", n.to_string());
    }
    if let Some(max_k) = obj
        .get("prompt_lookup_max")
        .and_then(serde_json::Value::as_u64)
    {
        push_kv_flag(out, "--prompt-lookup-max", max_k.to_string());
    }
    if let Some(min_k) = obj
        .get("prompt_lookup_min")
        .and_then(serde_json::Value::as_u64)
    {
        push_kv_flag(out, "--prompt-lookup-min", min_k.to_string());
    }
    Ok(())
}

fn validate_layer_speculative_consistency(layer: &ParsedLayer) -> Result<(), String> {
    let Some(ref method) = layer.speculative_method else {
        return Ok(());
    };
    let forbidden: &[&str] = if method == "none" {
        SPECULATIVE_ALL_DEPENDENT_FLAGS
    } else if method != "ngram" {
        SPECULATIVE_NGRAM_ONLY_FLAGS
    } else {
        return Ok(());
    };

    // Track net active flags set within this layer (so a later ClearFlag in the same layer clears an earlier Set).
    let mut active: Vec<String> = Vec::new();
    for action in &layer.xengine_args {
        match action {
            XEngineArgAction::SetValue { flag, .. } => {
                if !active.contains(flag) {
                    active.push(flag.clone());
                }
            }
            XEngineArgAction::SetBool { flag } => {
                let key = canonical_xengine_flag_key(flag).to_owned();
                if !active.contains(&key) {
                    active.push(key);
                }
            }
            XEngineArgAction::ClearFlag { canonical_key } => {
                active.retain(|existing| existing != canonical_key);
            }
        }
    }

    for flag in &active {
        if forbidden.contains(&flag.as_str()) {
            return Err(format!(
                "`{flag}` is incompatible with `--speculative-method {method}` in the same configuration layer"
            ));
        }
    }
    Ok(())
}

fn push_kv_flag(args: &mut Vec<XEngineArgAction>, flag: &str, value: String) {
    args.push(XEngineArgAction::SetValue {
        flag: flag.to_owned(),
        value,
    });
}

fn push_bool_action(args: &mut Vec<XEngineArgAction>, flag: &str, enabled: bool) {
    if flag.starts_with("--no-") {
        let chosen = if enabled {
            flag
        } else {
            canonical_xengine_flag_key(flag)
        };
        args.push(XEngineArgAction::SetBool {
            flag: chosen.to_owned(),
        });
    } else if enabled {
        args.push(XEngineArgAction::SetBool {
            flag: flag.to_owned(),
        });
    } else if let Some(negated) = negated_bool_flag(flag) {
        args.push(XEngineArgAction::SetBool {
            flag: negated.to_owned(),
        });
    } else {
        args.push(XEngineArgAction::ClearFlag {
            canonical_key: flag.to_owned(),
        });
    }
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
    xengine_backend: Option<String>,
    speculative_method: Option<String>,
    xengine_args: Vec<XEngineArgAction>,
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
                let enabled = parse_optional_bool_inline(flag, inline)?;
                push_bool_action(&mut layer.xengine_args, flag, enabled);
            }
            "--no-enable-prefix-caching" => {
                let negated = parse_optional_bool_inline(flag, inline)?;
                push_bool_action(&mut layer.xengine_args, flag, negated);
            }
            "--enable-sleep-mode" => {
                let enabled = parse_optional_bool_inline(flag, inline)?;
                layer.enable_sleep_mode = Some(enabled);
                push_bool_action(&mut layer.xengine_args, flag, enabled);
            }
            "--no-enable-sleep-mode" => {
                let negated = parse_optional_bool_inline(flag, inline)?;
                layer.enable_sleep_mode = Some(!negated);
                push_bool_action(&mut layer.xengine_args, flag, negated);
            }
            "--otlp-traces-endpoint" => {
                let raw = take_value(flag, inline, tokens, &mut idx)?;
                push_kv_flag(&mut layer.xengine_args, "--otlp-traces-endpoint", raw);
            }
            "--device" => {
                let raw = take_value(flag, inline, tokens, &mut idx)?;
                layer.xengine_backend = Some(normalize_device_to_xengine_backend(&raw)?);
            }
            "--config" => {
                return Err(
                    "`--config` cannot be nested inside XENGINE_SERVE_CONFIG, XENGINE_EXTRA_ARGS, or another --config file"
                        .to_owned(),
                );
            }
            "--kv-events-config" => {
                let raw = take_value(flag, inline, tokens, &mut idx)?;
                parse_kv_events_config(&raw, &mut layer.xengine_args)?;
            }
            "--speculative-config" => {
                let raw = take_value(flag, inline, tokens, &mut idx)?;
                parse_speculative_config(
                    &raw,
                    &mut layer.xengine_args,
                    &mut layer.speculative_method,
                )?;
            }
            "--speculative-method" => {
                let raw = take_value(flag, inline, tokens, &mut idx)?;
                let normalized = raw.trim().to_ascii_lowercase();
                layer.speculative_method = Some(normalized.clone());
                push_kv_flag(&mut layer.xengine_args, "--speculative-method", normalized);
            }
            "--enable-lora" | "--headless" | "--grpc" => {
                let enabled = parse_optional_bool_inline(flag, inline)?;
                if enabled {
                    return Err(format!(
                        "`{flag}` is not supported by the Nebula + XEngine vLLM wrapper"
                    ));
                }
                layer.ignored_flags.push(format!("{flag}=false"));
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
                let enabled = parse_optional_bool_inline(f, inline)?;
                push_bool_action(&mut layer.xengine_args, f, enabled);
            }
            f if IGNORED_BOOL_FLAGS.contains(&f) => {
                let enabled = parse_optional_bool_inline(f, inline)?;
                layer.ignored_flags.push(if enabled {
                    f.to_owned()
                } else {
                    format!("{f}=false")
                });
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
    validate_layer_speculative_consistency(&layer)?;
    Ok(layer)
}

/// Parse vLLM `serve` / `api_server` CLI arguments into a concrete [`VllmServePlan`],
/// applying strict 4-layer precedence:
/// `XENGINE_SERVE_CONFIG` < `XENGINE_EXTRA_ARGS` < `--config <yaml>` < explicit CLI.
pub fn parse_vllm_serve_args_with_env(
    raw_args: &[String],
    env: &VllmEnvConfig<'_>,
) -> Result<VllmServePlan, String> {
    let env_yaml_tokens = match env.xengine_serve_config {
        None => Vec::new(),
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err("invalid XENGINE_SERVE_CONFIG: path must not be empty".to_owned());
            }
            expand_yaml_config_args(Path::new(trimmed), "XENGINE_SERVE_CONFIG")?
        }
    };
    let env_extra_tokens = match env.xengine_extra_args {
        None => Vec::new(),
        Some(raw) => split_shell_args(raw, "XENGINE_EXTRA_ARGS")?,
    };

    let mut cli_yaml_tokens: Vec<String> = Vec::new();
    let mut cli_tokens: Vec<String> = Vec::new();
    let mut i = 0;
    while i < raw_args.len() {
        let (flag, inline) = split_flag_and_inline_value(&raw_args[i]);
        if flag == "--config" {
            let cfg_path = take_value(flag, inline, raw_args, &mut i)?;
            cli_yaml_tokens.extend(expand_yaml_config_args(Path::new(&cfg_path), "--config")?);
        } else {
            cli_tokens.push(raw_args[i].clone());
        }
        i += 1;
    }

    let env_yaml = parse_layer(&env_yaml_tokens, env.ignore_unknown_args)?;
    let env_extra = parse_layer(&env_extra_tokens, env.ignore_unknown_args)?;
    let cli_yaml = parse_layer(&cli_yaml_tokens, env.ignore_unknown_args)?;
    let cli = parse_layer(&cli_tokens, env.ignore_unknown_args)?;

    let layers = [&env_yaml, &env_extra, &cli_yaml, &cli];

    let host = layers
        .iter()
        .rev()
        .find_map(|l| l.host.clone())
        .unwrap_or_else(|| "0.0.0.0".to_owned());
    let port = layers.iter().rev().find_map(|l| l.port).unwrap_or(8000);
    let model_dir = layers
        .iter()
        .rev()
        .find_map(|l| l.model_dir.clone())
        .ok_or_else(|| {
            "missing model path: pass `vllm serve <model_path>` or `--model <model_path>`"
                .to_owned()
        })?;
    let served_names = layers
        .iter()
        .rev()
        .find(|l| !l.served_names.is_empty())
        .map(|l| l.served_names.clone())
        .unwrap_or_default();
    let mut api_keys = layers
        .iter()
        .rev()
        .find(|l| !l.api_keys.is_empty())
        .map(|l| l.api_keys.clone())
        .unwrap_or_default();
    if api_keys.is_empty() {
        if let Some(env_key) = env.vllm_api_key {
            append_api_keys(env_key, "VLLM_API_KEY", &mut api_keys)?;
        }
    }
    let enable_sleep_mode = layers
        .iter()
        .rev()
        .find_map(|l| l.enable_sleep_mode)
        .unwrap_or(false);
    let world_size = layers.iter().rev().find_map(|l| l.world_size);
    let xengine_backend = layers.iter().rev().find_map(|l| l.xengine_backend.clone());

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

    let final_xengine_args = merge_xengine_args(&model_dir, &layers);

    let mut ignored_flags = Vec::new();
    for layer in &layers {
        ignored_flags.extend(layer.ignored_flags.iter().cloned());
    }

    Ok(VllmServePlan {
        host,
        port,
        model_dir,
        served_model_name,
        served_model_aliases,
        api_keys,
        enable_sleep_mode,
        world_size,
        xengine_backend,
        xengine_args: final_xengine_args,
        ignored_flags,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_vllm_serve_args(
        raw_args: &[String],
        env_api_key: Option<&str>,
    ) -> Result<VllmServePlan, String> {
        parse_vllm_serve_args_with_env(
            raw_args,
            &VllmEnvConfig {
                vllm_api_key: env_api_key,
                xengine_serve_config: None,
                xengine_extra_args: None,
                ignore_unknown_args: false,
            },
        )
    }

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

    #[test]
    fn maps_device_flag_to_xengine_backend_and_rejects_unknown_devices() {
        for (device, expected) in [
            ("auto", "auto"),
            ("cuda", "cuda"),
            ("sm120", "sm120"),
            ("npu", "ascend"),
            ("ascend", "ascend"),
            ("rocm", "dcu"),
            ("hip", "dcu"),
            ("dcu", "dcu"),
            ("bw1000", "dcu"),
            ("ppu", "sail"),
            ("sail", "sail"),
        ] {
            let plan = parse_vllm_serve_args(&s(&["/m", "--device", device]), None)
                .expect("valid device should parse");
            assert_eq!(plan.xengine_backend.as_deref(), Some(expected));
        }

        let no_device = parse_vllm_serve_args(&s(&["/m"]), None).expect("default parse");
        assert_eq!(no_device.xengine_backend, None);

        for bad_device in ["", "tpu", "xpu", "cpu", "unknown-npu"] {
            assert!(
                parse_vllm_serve_args(&s(&["/m", "--device", bad_device]), None).is_err(),
                "expected fail-closed error for --device {bad_device:?}"
            );
        }
    }

    #[test]
    fn env_channels_and_native_xengine_flags_follow_strict_four_layer_precedence() {
        let pid = std::process::id();
        let env_yaml = std::env::temp_dir().join(format!("nebula_vllm_env_cfg_{pid}.yaml"));
        let cli_yaml = std::env::temp_dir().join(format!("nebula_vllm_cli_cfg_{pid}.yaml"));
        std::fs::write(
            &env_yaml,
            "model: /weights/env-yaml\n\
             port: 8100\n\
             device: ascend\n\
             hardware: 910c\n\
             prefill_policy: fifo\n\
             fused_prefill_window_us: 100\n\
             ep_placement_scope: node\n\
             ep_active_extra_replicas: 2\n\
             allreduce_blocks: 16\n\
             allreduce_threads: 512\n\
             dynamic_prefill_budget: false\n\
             enable_sleep_mode: true\n",
        )
        .expect("write env yaml");
        std::fs::write(
            &cli_yaml,
            "port: 8200\n\
             hardware: bw1000\n\
             prefill_policy: srpt\n\
             spec_high_batch_threshold: 32\n\
             spec_high_batch_tokens: 2\n",
        )
        .expect("write cli yaml");

        let env_yaml_str = env_yaml.display().to_string();
        let cli_yaml_str = cli_yaml.display().to_string();
        let plan = parse_vllm_serve_args_with_env(
            &s(&[
                "/weights/cli-final",
                "--config",
                &cli_yaml_str,
                "--device",
                "ppu",
                "--allreduce-blocks",
                "8",
                "--no-enable-sleep-mode",
            ]),
            &VllmEnvConfig {
                vllm_api_key: None,
                xengine_serve_config: Some(&env_yaml_str),
                xengine_extra_args: Some(
                    "--device dcu --hardware 'rtx-6000d pro' --fused-prefill-window-us 250 \
                     --shared-l2-backend mooncake --shared-l2-master 10.0.0.1:50051 \
                     --spec-adaptive-policy /opt/policy.json",
                ),
                ignore_unknown_args: false,
            },
        )
        .expect("4-layer config should parse");
        let _ = std::fs::remove_file(&env_yaml);
        let _ = std::fs::remove_file(&cli_yaml);

        assert_eq!(plan.model_dir, "/weights/cli-final");
        assert_eq!(plan.port, 8200);
        assert_eq!(plan.xengine_backend.as_deref(), Some("sail"));
        assert!(!plan.enable_sleep_mode);

        // Verify higher layers deduplicated/overrode lower layers cleanly.
        assert!(plan
            .xengine_args
            .windows(2)
            .any(|w| w == ["--hardware", "bw1000"]));
        assert_eq!(
            plan.xengine_args
                .iter()
                .filter(|a| a.as_str() == "--hardware")
                .count(),
            1
        );
        assert!(plan
            .xengine_args
            .windows(2)
            .any(|w| w == ["--prefill-policy", "srpt"]));
        assert!(plan
            .xengine_args
            .windows(2)
            .any(|w| w == ["--fused-prefill-window-us", "250"]));
        assert!(plan
            .xengine_args
            .windows(2)
            .any(|w| w == ["--allreduce-blocks", "8"]));
        assert!(plan
            .xengine_args
            .windows(2)
            .any(|w| w == ["--allreduce-threads", "512"]));
        assert!(plan
            .xengine_args
            .windows(2)
            .any(|w| w == ["--ep-placement-scope", "node"]));
        assert!(plan
            .xengine_args
            .windows(2)
            .any(|w| w == ["--ep-active-extra-replicas", "2"]));
        assert!(plan
            .xengine_args
            .windows(2)
            .any(|w| w == ["--shared-l2-backend", "mooncake"]));
        assert!(plan
            .xengine_args
            .windows(2)
            .any(|w| w == ["--shared-l2-master", "10.0.0.1:50051"]));
        assert!(plan
            .xengine_args
            .windows(2)
            .any(|w| w == ["--spec-adaptive-policy", "/opt/policy.json"]));
        assert!(plan
            .xengine_args
            .windows(2)
            .any(|w| w == ["--spec-high-batch-threshold", "32"]));
        assert!(plan
            .xengine_args
            .windows(2)
            .any(|w| w == ["--spec-high-batch-tokens", "2"]));
        assert!(plan
            .xengine_args
            .iter()
            .any(|a| a == "--no-dynamic-prefill-budget"));
        assert!(plan
            .xengine_args
            .iter()
            .any(|a| a == "--no-enable-sleep-mode"));
        assert!(!plan.xengine_args.iter().any(|a| a == "--enable-sleep-mode"));
    }

    #[test]
    fn env_channels_fail_closed_on_malformed_inputs() {
        // Empty XENGINE_SERVE_CONFIG fails closed.
        assert!(parse_vllm_serve_args_with_env(
            &s(&["/m"]),
            &VllmEnvConfig {
                xengine_serve_config: Some("   "),
                ..VllmEnvConfig::default()
            },
        )
        .is_err());

        // Non-existent XENGINE_SERVE_CONFIG fails closed.
        assert!(parse_vllm_serve_args_with_env(
            &s(&["/m"]),
            &VllmEnvConfig {
                xengine_serve_config: Some("/nonexistent/xengine_serve_config.yaml"),
                ..VllmEnvConfig::default()
            },
        )
        .is_err());

        // Malformed quoting/escapes, unknown flags, or nested --config in XENGINE_EXTRA_ARGS fail closed.
        for bad_extra in [
            "--hardware 'unterminated",
            "--hardware \"unterminated",
            "--hardware trailing\\",
            "--definitely-unknown 1",
            "--config /tmp/nested.yaml",
            "--api-key \"\"",
        ] {
            assert!(
                parse_vllm_serve_args_with_env(
                    &s(&["/m"]),
                    &VllmEnvConfig {
                        xengine_extra_args: Some(bad_extra),
                        ..VllmEnvConfig::default()
                    },
                )
                .is_err(),
                "expected fail-closed error for XENGINE_EXTRA_ARGS={bad_extra:?}"
            );
        }

        // Empty/whitespace XENGINE_EXTRA_ARGS is treated as no extra args (standard container template default).
        let empty_extra = parse_vllm_serve_args_with_env(
            &s(&["/m"]),
            &VllmEnvConfig {
                xengine_extra_args: Some("   "),
                ..VllmEnvConfig::default()
            },
        )
        .expect("whitespace XENGINE_EXTRA_ARGS should succeed");
        assert_eq!(empty_extra.model_dir, "/m");
    }

    #[test]
    fn higher_layer_false_clears_positive_only_bool_flags_and_handles_inline_bools() {
        let pid = std::process::id();
        let cli_yaml = std::env::temp_dir().join(format!("nebula_vllm_bool_clear_{pid}.yaml"));
        std::fs::write(
            &cli_yaml,
            "spec_greedy_only: false\n\
             spec_mixed_prefill: false\n\
             enable_hot_reload: false\n",
        )
        .expect("write yaml");

        let cli_yaml_str = cli_yaml.display().to_string();
        let cleared = parse_vllm_serve_args_with_env(
            &s(&["/m", "--config", &cli_yaml_str]),
            &VllmEnvConfig {
                xengine_extra_args: Some(
                    "--spec-greedy-only --spec-mixed-prefill --enable-hot-reload",
                ),
                ..VllmEnvConfig::default()
            },
        )
        .expect("yaml false should clear lower-layer positive-only flags");
        assert!(!cleared
            .xengine_args
            .iter()
            .any(|a| a == "--spec-greedy-only"));
        assert!(!cleared
            .xengine_args
            .iter()
            .any(|a| a == "--spec-mixed-prefill"));
        assert!(!cleared
            .xengine_args
            .iter()
            .any(|a| a == "--enable-hot-reload"));
        assert!(cleared
            .xengine_args
            .iter()
            .any(|a| a == "--no-enable-hot-reload"));

        // Explicit CLI can re-enable a cleared flag or toggle via inline `=true`/`=false`.
        let inline_plan = parse_vllm_serve_args_with_env(
            &s(&[
                "/m",
                "--config",
                &cli_yaml_str,
                "--spec-greedy-only=true",
                "--enable-hot-reload=false",
                "--enable-sleep-mode=false",
                "--enable-prefix-caching=false",
                "--no-dynamic-prefill-budget=false",
                "--trust-remote-code=false",
                "--enable-lora=false",
            ]),
            &VllmEnvConfig {
                xengine_extra_args: Some("--spec-mixed-prefill --enable-sleep-mode"),
                ..VllmEnvConfig::default()
            },
        )
        .expect("inline bools should parse accurately");
        let _ = std::fs::remove_file(&cli_yaml);

        assert!(inline_plan
            .xengine_args
            .iter()
            .any(|a| a == "--spec-greedy-only"));
        assert!(!inline_plan
            .xengine_args
            .iter()
            .any(|a| a == "--spec-mixed-prefill"));
        assert!(inline_plan
            .xengine_args
            .iter()
            .any(|a| a == "--no-enable-hot-reload"));
        assert!(!inline_plan
            .xengine_args
            .iter()
            .any(|a| a == "--enable-hot-reload"));
        assert!(!inline_plan.enable_sleep_mode);
        assert!(inline_plan
            .xengine_args
            .iter()
            .any(|a| a == "--no-enable-sleep-mode"));
        assert!(inline_plan
            .xengine_args
            .iter()
            .any(|a| a == "--no-enable-prefix-caching"));
        assert!(inline_plan
            .xengine_args
            .iter()
            .any(|a| a == "--dynamic-prefill-budget"));

        // Inline `--spec-greedy-only=false` on CLI clears lower-layer `--spec-greedy-only`.
        let cli_cleared = parse_vllm_serve_args_with_env(
            &s(&["/m", "--spec-greedy-only=false"]),
            &VllmEnvConfig {
                xengine_extra_args: Some("--spec-greedy-only"),
                ..VllmEnvConfig::default()
            },
        )
        .expect("cli inline false should clear positive-only flag");
        assert!(!cli_cleared
            .xengine_args
            .iter()
            .any(|a| a == "--spec-greedy-only"));

        // Invalid inline boolean values and unsupported `=true` must fail closed.
        for bad in [
            s(&["/m", "--enable-hot-reload=maybe"]),
            s(&["/m", "--spec-greedy-only=2"]),
            s(&["/m", "--enable-sleep-mode=invalid"]),
            s(&["/m", "--trust-remote-code=bogus"]),
            s(&["/m", "--enable-lora=true"]),
            s(&["/m", "--enable-lora=maybe"]),
        ] {
            assert!(
                parse_vllm_serve_args(&bad, None).is_err(),
                "expected fail-closed error for {bad:?}"
            );
        }
    }

    #[test]
    fn higher_layer_kv_events_disable_and_speculative_method_changes_clear_lower_layer_deps() {
        // 1. Disabling kv events in a higher layer clears both endpoint and topic from lower layers.
        let kv_disabled = parse_vllm_serve_args_with_env(
            &s(&[
                "/m",
                "--kv-events-config",
                r#"{"enable_kv_cache_events":false}"#,
            ]),
            &VllmEnvConfig {
                xengine_extra_args: Some(
                    "--kv-events-endpoint tcp://127.0.0.1:5557 --kv-events-topic old",
                ),
                ..VllmEnvConfig::default()
            },
        )
        .expect("disabling kv events should clear lower-layer endpoint/topic");
        assert!(!kv_disabled
            .xengine_args
            .iter()
            .any(|a| a == "--kv-events-endpoint" || a == "--kv-events-topic"));

        // 2. Disabling speculative decoding (`method: none`) in a higher layer clears all lower-layer
        //    speculative-dependent flags so xe-server never rejects startup.
        let spec_disabled = parse_vllm_serve_args_with_env(
            &s(&["/m", "--speculative-config", r#"{"method":"none"}"#]),
            &VllmEnvConfig {
                xengine_extra_args: Some(
                    "--speculative-method ngram --num-speculative-tokens 2 \
                     --prompt-lookup-max 4 --prompt-lookup-min 2 \
                     --max-spec-batch-size 16 --spec-high-batch-threshold 8 \
                     --spec-high-batch-tokens 1 --spec-adaptive-policy /opt/p.json \
                     --spec-greedy-only --spec-mixed-prefill",
                ),
                ..VllmEnvConfig::default()
            },
        )
        .expect("speculative method=none should clear all lower-layer dependent flags");
        assert!(spec_disabled
            .xengine_args
            .windows(2)
            .any(|w| w == ["--speculative-method", "none"]));
        for dep in SPECULATIVE_ALL_DEPENDENT_FLAGS {
            assert!(
                !spec_disabled.xengine_args.iter().any(|a| a == dep),
                "stale dependent flag `{dep}` remained after method=none"
            );
        }

        // 3. Switching from ngram (lower layer) to mtp (higher layer) clears ngram-only lookup flags
        //    while applying the higher layer's mtp token width.
        let spec_switched = parse_vllm_serve_args_with_env(
            &s(&[
                "/m",
                "--speculative-config",
                r#"{"method":"mtp","num_speculative_tokens":3}"#,
            ]),
            &VllmEnvConfig {
                xengine_extra_args: Some(
                    "--speculative-method ngram --num-speculative-tokens 2 \
                     --prompt-lookup-max 5 --prompt-lookup-min 2 --spec-greedy-only",
                ),
                ..VllmEnvConfig::default()
            },
        )
        .expect("switching ngram -> mtp should clear ngram-only lookup flags");
        assert!(spec_switched
            .xengine_args
            .windows(2)
            .any(|w| w == ["--speculative-method", "mtp"]));
        assert!(spec_switched
            .xengine_args
            .windows(2)
            .any(|w| w == ["--num-speculative-tokens", "3"]));
        assert!(!spec_switched
            .xengine_args
            .iter()
            .any(|a| a == "--prompt-lookup-max" || a == "--prompt-lookup-min"));
        assert!(spec_switched
            .xengine_args
            .iter()
            .any(|a| a == "--spec-greedy-only"));

        // 4. Native `--speculative-method none` on CLI also clears lower-layer speculative deps.
        let native_disabled = parse_vllm_serve_args_with_env(
            &s(&["/m", "--speculative-method", "none"]),
            &VllmEnvConfig {
                xengine_extra_args: Some("--speculative-method mtp --num-speculative-tokens 3"),
                ..VllmEnvConfig::default()
            },
        )
        .expect("native --speculative-method none should clear lower-layer deps");
        assert!(native_disabled
            .xengine_args
            .windows(2)
            .any(|w| w == ["--speculative-method", "none"]));
        assert!(!native_disabled
            .xengine_args
            .iter()
            .any(|a| a == "--num-speculative-tokens"));

        // 5. Same-layer contradictions fail closed rather than silently dropping flags.
        for bad in [
            s(&[
                "/m",
                "--speculative-config",
                r#"{"method":"none","num_speculative_tokens":2}"#,
            ]),
            s(&[
                "/m",
                "--speculative-config",
                r#"{"method":"mtp","prompt_lookup_max":4}"#,
            ]),
            s(&[
                "/m",
                "--speculative-method",
                "none",
                "--num-speculative-tokens",
                "2",
            ]),
            s(&[
                "/m",
                "--speculative-method",
                "mtp",
                "--prompt-lookup-max",
                "4",
            ]),
        ] {
            assert!(
                parse_vllm_serve_args(&bad, None).is_err(),
                "expected same-layer conflict error for {bad:?}"
            );
        }
    }
}
