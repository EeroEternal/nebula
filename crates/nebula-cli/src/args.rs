use clap::{Parser, Subcommand, ValueEnum};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum OutputFormat {
    Table,
    Json,
}

#[derive(Debug, Parser)]
#[command(name = "nebula")]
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

    /// BFF URL (optional control API for templates, cache, v2 model CRUD)
    #[arg(long, env = "NEBULA_BFF_URL", default_value = "http://127.0.0.1:18090")]
    pub bff_url: String,

    /// MetaStore endpoint(s): `nebula://host:2380`, `etcd://host:2379`, `local:///path`, `memory://`
    #[arg(
        long = "meta-endpoint",
        visible_alias = "etcd-endpoint",
        env = "NEBULA_META_ENDPOINT",
        default_value = "http://127.0.0.1:2379"
    )]
    pub meta_endpoint: String,

    /// Gateway API token (Authorization: Bearer)
    #[arg(long, env = "NEBULA_GATEWAY_TOKEN")]
    pub token: Option<String>,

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
        if self.meta_endpoint == "http://127.0.0.1:2379" {
            if let Ok(legacy) = std::env::var("ETCD_ENDPOINT") {
                if !legacy.trim().is_empty() {
                    return nebula_common::parse_etcd_endpoints(&legacy);
                }
            }
        }
        nebula_common::parse_etcd_endpoints(&self.meta_endpoint)
    }
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Rich cluster observability (overview, doctor, metrics, watch)
    Observe {
        #[command(subcommand)]
        subcommand: ObserveCommand,
    },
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
    /// Cluster management
    Cluster {
        #[command(subcommand)]
        subcommand: ClusterCommand,
    },
    /// Model management
    Model {
        #[command(subcommand)]
        subcommand: ModelCommand,
    },
    /// Template management
    Template {
        #[command(subcommand)]
        subcommand: TemplateCommand,
    },
    /// Cache management
    Cache {
        #[command(subcommand)]
        subcommand: CacheCommand,
    },
    /// Disk management
    Disk {
        #[command(subcommand)]
        subcommand: DiskCommand,
    },
    /// Show current auth identity
    Whoami,
    /// Fetch gateway metrics (raw Prometheus text)
    Metrics,
    /// Tail gateway logs
    Logs {
        /// Lines to return (default 200, max 2000)
        #[arg(long)]
        lines: Option<u32>,
        /// Follow log output (stream new lines via SSE)
        #[arg(long, short = 'f', default_value_t = false)]
        follow: bool,
    },
    /// Interactive chat via Gateway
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
    /// Scale model replicas (uses platform API; id is model_uid)
    Scale {
        /// Model request ID
        #[arg(long)]
        id: String,
        /// New replica count
        #[arg(long)]
        replicas: u32,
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
    },
    /// Hardware pool management
    Pool {
        #[command(subcommand)]
        subcommand: PoolCommand,
    },
    /// Admin operations
    Admin {
        #[command(subcommand)]
        subcommand: AdminCommand,
    },
}

#[derive(Debug, Subcommand)]
pub enum ObserveCommand {
    /// Unified cluster snapshot: nodes, GPUs, models, endpoints, telemetry, Raft & component health
    Overview,
    /// Run automated health & consistency diagnostics (exits non-zero on FAIL)
    Doctor,
    /// Fetch and parse Prometheus metrics from Gateway and/or Router
    Metrics {
        /// Target component: `gateway`, `router`, or `all`
        #[arg(long, default_value = "all")]
        component: String,
        /// Substring filter for metric names (e.g. `kv`, `ttft`, `5xx`, `queue`)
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
    },
    /// Put a key/value into MetaStore
    Put {
        /// Key path
        key: String,
        /// UTF-8 value payload
        value: String,
        /// Optional TTL in milliseconds
        #[arg(long)]
        ttl_ms: Option<u64>,
    },
    /// Delete a key from MetaStore
    Delete {
        /// Key path
        key: String,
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
    },
    /// Delete a hardware pool
    Delete {
        /// Pool ID
        pool_id: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum ClusterCommand {
    /// Show cluster status
    Status,
}

#[derive(Debug, Subcommand)]
pub enum ModelCommand {
    /// List all models with aggregated state (v2 API)
    List,
    /// Get model detail
    Get {
        /// Model UID
        model_uid: String,
    },
    /// Create a new model
    Create {
        /// Model name (e.g. "Qwen/Qwen2.5-7B-Instruct")
        #[arg(long)]
        name: String,
        /// Model UID (auto-generated if not provided)
        #[arg(long)]
        uid: Option<String>,
        /// Engine type (default: vllm)
        #[arg(long, default_value = "vllm")]
        engine: String,
        /// Model source: huggingface, modelscope, local
        #[arg(long, default_value = "huggingface")]
        source: String,
        /// Start the model immediately after creation
        #[arg(long)]
        start: bool,
        /// Number of replicas (when --start is used)
        #[arg(long, default_value_t = 1)]
        replicas: u32,
    },
    /// Start a stopped model
    Start {
        /// Model UID
        model_uid: String,
        /// Number of replicas
        #[arg(long, default_value_t = 1)]
        replicas: u32,
    },
    /// Stop a running model
    Stop {
        /// Model UID
        model_uid: String,
    },
    /// Delete a model
    Delete {
        /// Model UID
        model_uid: String,
    },
    /// Scale model replicas (v2)
    ScaleModel {
        /// Model UID
        model_uid: String,
        /// Desired replica count
        #[arg(long)]
        replicas: u32,
    },
    /// Load a new model (platform control API)
    Load {
        /// User-facing model name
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

        /// LoRA modules (repeatable)
        #[arg(long, value_delimiter = ',')]
        lora: Option<Vec<String>>,
    },
    /// Unload a model by request ID (legacy v1 API)
    Unload {
        /// Request ID to unload
        id: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum TemplateCommand {
    /// List all templates
    List,
    /// Create a new template
    Create {
        /// Template name
        #[arg(long)]
        name: String,
        /// Model name (e.g. "Qwen/Qwen2.5-7B-Instruct")
        #[arg(long)]
        model_name: String,
        /// Engine type (default: vllm)
        #[arg(long, default_value = "vllm")]
        engine: String,
        /// Model source: huggingface, modelscope, local
        #[arg(long, default_value = "huggingface")]
        source: String,
    },
    /// Deploy a template as a running model
    Deploy {
        /// Template ID
        template_id: String,
        /// Model UID (auto-generated if not provided)
        #[arg(long)]
        uid: Option<String>,
        /// Number of replicas
        #[arg(long, default_value_t = 1)]
        replicas: u32,
    },
    /// Save a running model as a template
    Save {
        /// Model UID to save
        model_uid: String,
        /// Template name
        #[arg(long)]
        name: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum CacheCommand {
    /// List cached models
    List {
        /// Filter by node ID
        #[arg(long)]
        node: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum DiskCommand {
    /// Show disk status
    Status,
}

#[derive(Debug, Subcommand)]
pub enum AdminCommand {
    /// Migrate v1 model_requests to v2 ModelSpec + ModelDeployment
    Migrate,
}
