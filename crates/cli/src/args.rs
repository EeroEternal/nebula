use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum OutputFormat {
    Table,
    Json,
}

#[derive(Debug, Parser)]
#[command(name = "nebula", version)]
#[command(
    about = "Nebula CLI — headless cluster orchestration, observability, and control-plane management",
    long_about = None
)]
pub struct Args {
    /// Gateway URL
    #[arg(
        long,
        env = "NEBULA_GATEWAY_URL",
        default_value = "http://127.0.0.1:8081"
    )]
    pub gateway_url: String,

    /// Router URL (for direct router health & metrics inspection)
    #[arg(
        long,
        env = "NEBULA_ROUTER_URL",
        default_value = "http://127.0.0.1:8080"
    )]
    pub router_url: String,

    /// Scheduler URL (for direct scheduler health & metrics inspection)
    #[arg(
        long,
        env = "NEBULA_SCHEDULER_URL",
        default_value = "http://127.0.0.1:8082"
    )]
    pub scheduler_url: String,

    /// Observe (xtrace) URL for trace queries
    #[arg(
        long,
        env = "NEBULA_OBSERVE_URL",
        default_value = "http://127.0.0.1:8742"
    )]
    pub observe_url: String,

    /// Nebula KV Cache Manager URL (`nebula serve kv`)
    #[arg(
        long,
        env = "NEBULA_KV_MANAGER_URL",
        default_value = "http://127.0.0.1:9000",
        global = true
    )]
    pub kv_url: String,

    /// MetaStore endpoint(s): `nebula://host:2380`, `etcd://host:2379`, `local:///path`, `memory://`
    #[arg(
        long = "meta-endpoint",
        visible_alias = "etcd-endpoint",
        env = "NEBULA_META_ENDPOINT",
        default_value = "nebula://127.0.0.1:2380"
    )]
    pub meta_endpoint: String,

    /// Gateway API token (Authorization: Bearer)
    #[arg(long, env = "NEBULA_GATEWAY_TOKEN")]
    pub token: Option<String>,

    /// Default HTTP request timeout in seconds (prevents hanging in scripts/agents)
    #[arg(
        long,
        env = "NEBULA_REQUEST_TIMEOUT_SECS",
        default_value_t = 15,
        global = true
    )]
    pub request_timeout: u64,

    /// Output format: `table` (human-readable) or `json` (machine/agent-readable)
    #[arg(
        long,
        short = 'o',
        value_enum,
        default_value_t = OutputFormat::Table,
        global = true
    )]
    pub output: OutputFormat,

    /// Shorthand for `--output json`
    #[arg(long = "json", default_value_t = false, global = true)]
    pub json: bool,

    #[command(subcommand)]
    pub command: Command,
}

impl Args {
    pub fn effective_output(&self) -> OutputFormat {
        if self.json {
            OutputFormat::Json
        } else {
            self.output
        }
    }

    pub fn meta_endpoints(&self) -> Vec<String> {
        if self.meta_endpoint == "nebula://127.0.0.1:2380" {
            if let Ok(legacy) = std::env::var("ETCD_ENDPOINT") {
                if !legacy.trim().is_empty() {
                    return common::parse_etcd_endpoints(&legacy);
                }
            }
        }
        common::parse_etcd_endpoints(&self.meta_endpoint)
    }
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Run Nebula control-plane services from the unified CLI binary (e.g. `nebula serve meta`)
    Serve {
        #[command(subcommand)]
        subcommand: crate::serve_cmd::ServeCommand,
    },
    /// Manage the native Rust Nebula KV Cache Manager (`stats`, `lookup`, `pin`, `unpin`, `clear`)
    Kv {
        #[command(subcommand)]
        subcommand: crate::kv_cmd::KvCommand,
    },
    /// Start a zero-dependency local Nebula stack (embedded MetaStore + Scheduler + Gateway w/ embedded Router)
    Up {
        /// WAL persistence directory (omit for pure in-memory ephemeral stack)
        #[arg(long)]
        data_dir: Option<PathBuf>,
        /// Embedded MetaStore port
        #[arg(long, default_value_t = 2380)]
        meta_port: u16,
        /// Scheduler listen port
        #[arg(long, default_value_t = 8082)]
        scheduler_port: u16,
        /// Gateway listen port
        #[arg(long, default_value_t = 8081)]
        gateway_port: u16,
        /// Disable Gateway bearer token auth for local dev
        #[arg(long, default_value_t = false)]
        auth_disabled: bool,
        /// Attach one externally managed XEngine server to the in-memory stack.
        #[arg(long, requires = "xengine_model", conflicts_with = "data_dir")]
        xengine_url: Option<String>,
        /// Exact --served-model-name exposed by the attached XEngine.
        #[arg(long, requires = "xengine_url")]
        xengine_model: Option<String>,
    },
    /// Run a lightweight streaming latency & throughput benchmark against Gateway
    Benchmark {
        /// Model name/UID to benchmark
        #[arg(long, short = 'm')]
        model: String,
        /// Prompt text to send
        #[arg(
            long,
            default_value = "Explain KV cache prefix sharing in 2 sentences."
        )]
        prompt: String,
        /// Total requests to send
        #[arg(long, default_value_t = 8)]
        requests: usize,
        /// Concurrent requests
        #[arg(long, short = 'c', default_value_t = 2)]
        concurrency: usize,
        /// Max output tokens per request
        #[arg(long, default_value_t = 64)]
        max_tokens: u32,
    },
    /// Generate shell completion scripts (bash, zsh, fish, powershell, elvish)
    Completions {
        /// Target shell
        shell: clap_complete::Shell,
    },
    /// Manage named multi-cluster CLI contexts (`~/.config/nebula/contexts.json`)
    Context {
        #[command(subcommand)]
        subcommand: crate::context_cmd::ContextCommand,
    },
    /// Show CLI version and build metadata
    Version,
    /// Probe reachable backends and report supported CLI capabilities (Agent self-discovery)
    Capabilities,
    /// Rich cluster observability (overview, doctor, kv, latency, metrics, watch)
    Observe {
        #[command(subcommand)]
        subcommand: ObserveCommand,
    },
    /// Live refreshing terminal dashboard for GPUs, endpoints, KV cache, and latency
    Top {
        /// Refresh interval in seconds
        #[arg(long, default_value_t = 2)]
        interval: u64,
        /// Run a single snapshot iteration and exit (ideal for `--json` or scripts)
        #[arg(long, default_value_t = false)]
        once: bool,
    },
    /// Compute GPU/VRAM capacity and allocatable headroom across nodes and pools
    Capacity,
    /// Inspect registered GPU nodes directly from MetaStore
    Node {
        #[command(subcommand)]
        subcommand: NodeCommand,
    },
    /// Inspect active model endpoints and live engine telemetry
    Endpoint {
        #[command(subcommand)]
        subcommand: EndpointCommand,
    },
    /// Direct MetaStore & Raft consensus inspection/management
    Meta {
        #[command(subcommand)]
        subcommand: MetaCommand,
    },
    /// Preview GitOps diff & GPU/VRAM capacity pre-check for a YAML/JSON cluster manifest
    Plan {
        /// Path to a YAML or JSON cluster manifest (or legacy single-model ModelLoadRequest)
        #[arg(short = 'f', long = "file")]
        file: PathBuf,
    },
    /// Declaratively apply a YAML/JSON cluster manifest (pools, slos, models) or single-model JSON
    Apply {
        /// Path to cluster manifest (YAML/JSON) or legacy model deployment JSON file
        #[arg(short = 'f', long = "file")]
        file: PathBuf,
        /// Validate and preview request without mutating cluster state
        #[arg(long, default_value_t = false)]
        dry_run: bool,
        /// Wait until desired replicas become Ready
        #[arg(long, default_value_t = false)]
        wait: bool,
        /// Max wait timeout in seconds (used with `--wait`)
        #[arg(long, default_value_t = 120)]
        timeout: u64,
        /// Optional idempotency key for safe retries
        #[arg(long)]
        idempotency_key: Option<String>,
    },
    /// Cluster management
    Cluster {
        #[command(subcommand)]
        subcommand: ClusterCommand,
    },
    /// Model management (zero-BFF via Gateway Platform API & MetaStore)
    Model {
        #[command(subcommand)]
        subcommand: ModelCommand,
    },
    /// SLO configuration and live compliance evaluation
    Slo {
        #[command(subcommand)]
        subcommand: SloCommand,
    },
    /// Canary release inspection
    Canary {
        #[command(subcommand)]
        subcommand: CanaryCommand,
    },
    /// Inspect Gateway audit logs
    Audit {
        /// Maximum number of audit entries to display
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// Inspect async platform operations and their events
    Operation {
        #[command(subcommand)]
        subcommand: OperationCommand,
    },
    /// Node model weight cache inspection (direct from MetaStore)
    Cache {
        #[command(subcommand)]
        subcommand: CacheCommand,
    },
    /// Node disk usage & alerts inspection (direct from MetaStore)
    Disk {
        #[command(subcommand)]
        subcommand: DiskCommand,
    },
    /// Show current auth identity
    Whoami,
    /// Fetch raw Gateway Prometheus metrics
    Metrics,
    /// Interactive or single-shot chat via Gateway
    Chat {
        /// Model name to use
        #[arg(long, short = 'm')]
        model: Option<String>,
        /// System prompt
        #[arg(long)]
        system: Option<String>,
        /// Single-shot message (non-interactive)
        #[arg(long)]
        message: Option<String>,
        /// Max tokens for response
        #[arg(long, default_value_t = 2048)]
        max_tokens: u32,
    },
    /// Scale model replicas (alias for `model scale`)
    Scale {
        /// Model UID
        #[arg(long)]
        id: String,
        /// New replica count
        #[arg(long)]
        replicas: u32,
        /// Preview without mutating
        #[arg(long, default_value_t = false)]
        dry_run: bool,
        /// Wait until Ready replica count matches target
        #[arg(long, default_value_t = false)]
        wait: bool,
        /// Max wait timeout in seconds
        #[arg(long, default_value_t = 120)]
        timeout: u64,
    },
    /// Drain an endpoint or entire node (graceful shutdown)
    Drain {
        /// model_uid of the endpoint (required if not draining by node)
        #[arg(long, default_value = "")]
        model_uid: String,
        /// replica_id of the endpoint
        #[arg(long, default_value_t = 0)]
        replica_id: u32,
        /// Drain all replicas on a specific node
        #[arg(long)]
        node_id: Option<String>,
        /// Preview without mutating
        #[arg(long, default_value_t = false)]
        dry_run: bool,
    },
    /// Hardware pool management
    Pool {
        #[command(subcommand)]
        subcommand: PoolCommand,
    },
}

#[derive(Debug, Subcommand)]
pub enum ObserveCommand {
    /// Unified cluster snapshot: nodes, GPUs, models, endpoints, telemetry, Raft & component health
    Overview {
        /// Omit detailed endpoint list to keep output compact on large clusters
        #[arg(long, default_value_t = false)]
        summary: bool,
    },
    /// Run automated health & consistency diagnostics (exits code 2 on FAIL)
    Doctor {
        /// Only check MetaStore/Raft/Scheduler/Nodes/Endpoints (skip Gateway/Router HTTP probes)
        #[arg(long, default_value_t = false)]
        meta_only: bool,
    },
    /// KV cache, prefix-affinity, pd_split, circuit-breaker & Tool-Pause telemetry summary
    Kv,
    /// Compute p50/p95/p99 TTFT, TPOT, and E2E latency quantiles from Router/Gateway histograms
    Latency {
        /// Source component: `router` or `gateway`
        #[arg(long, default_value = "router")]
        component: String,
    },
    /// Fetch and parse Prometheus metrics from Gateway, Router, Scheduler, and/or Nodes
    Metrics {
        /// Target component: `gateway`, `router`, `scheduler`, `nodes`, or `all`
        #[arg(long, default_value = "all")]
        component: String,
        /// Substring filter for metric names or labels (e.g. `kv`, `ttft`, `5xx`, `queue`)
        #[arg(long)]
        filter: Option<String>,
    },
    /// Stream real-time MetaStore key mutations (NDJSON when `--json` is set)
    Watch {
        /// Key prefix to watch (e.g. `/endpoints/`, `/nodes/`, `/placements/`, `/`)
        #[arg(long, default_value = "/")]
        prefix: String,
        /// Optional maximum number of events to print before exiting
        #[arg(long)]
        limit: Option<usize>,
    },
    /// Query distributed traces directly from `observe` (xtrace)
    Traces {
        /// Optional exact trace_id filter
        #[arg(long)]
        trace_id: Option<String>,
        /// Optional model filter
        #[arg(long)]
        model: Option<String>,
        /// Max traces to return
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Summarize sanitized zero-PII shadow request shape JSONL (for Evolith calibration)
    ShadowShapes {
        /// Path to JSONL recorded via `NEBULA_SHADOW_SHAPE_LOG_PATH`
        #[arg(long, short = 'f', env = "NEBULA_SHADOW_SHAPE_LOG_PATH")]
        file: PathBuf,
    },
}

#[derive(Debug, Subcommand)]
pub enum SloCommand {
    /// Get SLO configuration for a model
    Get { model_uid: String },
    /// Evaluate live SLO compliance for a model (exits code 2 on breach)
    Eval { model_uid: String },
}

#[derive(Debug, Subcommand)]
pub enum CanaryCommand {
    /// List all canary releases
    List,
    /// Get a single canary release
    Get { canary_id: String },
}

#[derive(Debug, Subcommand)]
pub enum OperationCommand {
    /// Get status of an async platform operation
    Get { operation_id: String },
    /// List events for an async platform operation
    Events { operation_id: String },
}

#[derive(Debug, Subcommand)]
pub enum NodeCommand {
    /// List all registered GPU nodes and hardware utilization
    List,
    /// Inspect detailed GPU, DRAM, and disk status of a single node
    Get {
        /// Node ID
        node_id: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum EndpointCommand {
    /// List active endpoints merged with live `/stats/` telemetry
    List {
        /// Filter by model UID
        #[arg(long)]
        model: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum MetaCommand {
    /// Get a single key from MetaStore
    Get {
        /// Exact key path (e.g. `/nebula/election/scheduler`)
        key: String,
    },
    /// List keys under a prefix from MetaStore
    List {
        /// Key prefix (default `/`)
        #[arg(default_value = "/")]
        prefix: String,
        /// Include values in output
        #[arg(long, default_value_t = false)]
        values: bool,
        /// Limit number of returned keys (protects context windows on large clusters)
        #[arg(long)]
        limit: Option<usize>,
    },
    /// Put a key/value into MetaStore (supports CAS fencing via `--expected-revision`)
    Put {
        /// Key path
        key: String,
        /// UTF-8 value payload
        value: String,
        /// Optional TTL in milliseconds
        #[arg(long)]
        ttl_ms: Option<u64>,
        /// Require current key mod_revision to equal this value (atomic CAS; 0 = must not exist)
        #[arg(long)]
        expected_revision: Option<u64>,
        /// Preview without mutating
        #[arg(long, default_value_t = false)]
        dry_run: bool,
    },
    /// Delete a key from MetaStore
    Delete {
        /// Key path
        key: String,
        /// Preview without mutating
        #[arg(long, default_value_t = false)]
        dry_run: bool,
    },
    /// Query Raft consensus status across all `nebula://` meta endpoints
    RaftStatus,
}

#[derive(Debug, Subcommand)]
pub enum PoolCommand {
    /// List all hardware pools
    List,
    /// Get details of a hardware pool
    Get {
        /// Pool ID
        pool_id: String,
    },
    /// Create a new hardware pool
    Create {
        /// Pool ID
        pool_id: String,
        /// Display name
        #[arg(long)]
        display_name: Option<String>,
        /// Platform constraint (e.g. nvidia-cuda)
        #[arg(long)]
        platform: Option<String>,
        /// Member node IDs
        #[arg(long)]
        nodes: Vec<String>,
        /// Preview without mutating
        #[arg(long, default_value_t = false)]
        dry_run: bool,
    },
    /// Delete a hardware pool
    Delete {
        /// Pool ID
        pool_id: String,
        /// Preview without mutating
        #[arg(long, default_value_t = false)]
        dry_run: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum ClusterCommand {
    /// Show cluster status
    Status,
}

#[derive(Debug, Subcommand)]
pub enum ModelCommand {
    /// List all models (directly from MetaStore specs + deployments + endpoints)
    List,
    /// Get detailed spec, deployment, and live endpoints for a model
    Get {
        /// Model UID
        model_uid: String,
    },
    /// Load/deploy a model via Gateway Platform Control API
    Load {
        /// User-facing model name (e.g. "Qwen/Qwen2.5-7B-Instruct")
        #[arg(long)]
        name: String,
        /// Internal model UID
        #[arg(long)]
        uid: String,
        /// Number of replicas
        #[arg(long, default_value_t = 1)]
        replicas: u32,
        /// Required VRAM in MB (capacity check)
        #[arg(long)]
        required_vram_mb: Option<u64>,
        /// vLLM tensor parallel size
        #[arg(long)]
        tensor_parallel_size: Option<u32>,
        /// vLLM GPU memory utilization (0-1)
        #[arg(long)]
        gpu_memory_utilization: Option<f32>,
        /// vLLM max model length
        #[arg(long)]
        max_model_len: Option<u32>,
        /// LoRA modules (comma-separated)
        #[arg(long, value_delimiter = ',')]
        lora: Option<Vec<String>>,
        /// Preview without mutating
        #[arg(long, default_value_t = false)]
        dry_run: bool,
        /// Wait until desired replicas are Ready
        #[arg(long, default_value_t = false)]
        wait: bool,
        /// Max wait timeout in seconds
        #[arg(long, default_value_t = 120)]
        timeout: u64,
        /// Optional idempotency key for safe retries
        #[arg(long)]
        idempotency_key: Option<String>,
    },
    /// Stop a running model
    Stop {
        /// Model UID
        model_uid: String,
        /// Preview without mutating
        #[arg(long, default_value_t = false)]
        dry_run: bool,
    },
    /// Scale model replicas
    #[command(visible_alias = "scale-model")]
    Scale {
        /// Model UID
        model_uid: String,
        /// Desired replica count
        #[arg(long)]
        replicas: u32,
        /// Preview without mutating
        #[arg(long, default_value_t = false)]
        dry_run: bool,
        /// Wait until Ready replicas match target
        #[arg(long, default_value_t = false)]
        wait: bool,
        /// Max wait timeout in seconds
        #[arg(long, default_value_t = 120)]
        timeout: u64,
    },
}

#[derive(Debug, Subcommand)]
pub enum CacheCommand {
    /// List cached model weights across nodes (direct from MetaStore `/model_cache/`)
    List {
        /// Filter by node ID
        #[arg(long)]
        node: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum DiskCommand {
    /// Show node disk usage and active disk alerts (direct from MetaStore)
    Status,
}
