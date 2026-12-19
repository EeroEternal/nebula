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

/// Per-replica role for pd_split topology (pool.md §pd_split v1.1).
/// `mixed` = full-request serving (today's behavior); `prefill`/`decode` =
/// role-biased with shared KV. serde default = mixed for backward compat.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ReplicaRole {
    #[default]
    Mixed,
    Prefill,
    Decode,
}

/// Deployment topology (pool.md §pd_split v1.1). Default = replicated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum DeploymentTopology {
    #[default]
    Replicated,
    PdSplit,
}

/// Unified Shared Host DRAM L2 pool specification (`Phase 2`, `EvolvingInfra` style).
///
/// Allows deployments to declare a cluster-wide shared L2 segment pool (backed by Nebula's
/// native `crates/kv` or Mooncake GPUDirect RDMA) with explicit high-watermark eviction and
/// soft-pin TTL defaults. Uses exact integer percentages so `PlacementAssignment` retains `Eq`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SharedL2PoolSpec {
    /// Backend identifier (e.g. `"nebula_kv"` or `"mooncake_rdma"`).
    #[serde(default = "default_shared_l2_backend")]
    pub backend: String,
    /// Optional Mooncake master RPC endpoint (`host:port`) or mock root path.
    #[serde(default)]
    pub master_addr: Option<String>,
    /// Optional Mooncake HTTP/MetaStore metadata server URL (`http://host:port/metadata`).
    #[serde(default)]
    pub metadata_server: Option<String>,
    /// Shared L2 transport protocol (`"rdma"` or `"tcp"`, default `"rdma"`).
    #[serde(default = "default_shared_l2_protocol")]
    pub protocol: String,
    /// Optional comma-separated RDMA HCA list (empty = auto-discover).
    #[serde(default)]
    pub rdma_devices: Option<String>,
    /// Per-node shared L2 host DRAM segment size in GiB.
    #[serde(default = "default_shared_l2_segment_gb")]
    pub segment_gb_per_node: u32,
    /// Optional head-node segment size in GiB (`0` = same as `segment_gb_per_node`).
    #[serde(default)]
    pub head_segment_gb: u32,
    /// Allocation strategy across pool segments (default `"free_ratio_first"`).
    #[serde(default = "default_shared_l2_alloc_strategy")]
    pub allocation_strategy: String,
    /// Eviction trigger watermark percentage in `1..=99` (default `85` = 0.85).
    #[serde(default = "default_shared_l2_evict_watermark_pct")]
    pub eviction_high_watermark_pct: u8,
    /// Fraction of segment reclaimed per eviction pass in `1..=50` (default `5` = 0.05).
    #[serde(default = "default_shared_l2_evict_ratio_pct")]
    pub eviction_ratio_pct: u8,
    /// Client liveness TTL in seconds (default `600`).
    #[serde(default = "default_shared_l2_client_ttl_secs")]
    pub client_ttl_secs: u64,
    /// Active branch lease TTL in milliseconds (default `60_000`).
    #[serde(default = "default_shared_l2_lease_ttl_ms")]
    pub lease_ttl_ms: u64,
    /// Shared-root soft-pin TTL in milliseconds (default `3_600_000`).
    #[serde(default = "default_shared_l2_soft_pin_ttl_ms")]
    pub soft_pin_ttl_ms: u64,
}

impl SharedL2PoolSpec {
    pub fn eviction_high_watermark(&self) -> f64 {
        (self.eviction_high_watermark_pct.clamp(1, 99) as f64) / 100.0
    }

    pub fn eviction_ratio(&self) -> f64 {
        (self.eviction_ratio_pct.clamp(1, 50) as f64) / 100.0
    }
}

impl Default for SharedL2PoolSpec {
    fn default() -> Self {
        Self {
            backend: default_shared_l2_backend(),
            master_addr: None,
            metadata_server: None,
            protocol: default_shared_l2_protocol(),
            rdma_devices: None,
            segment_gb_per_node: default_shared_l2_segment_gb(),
            head_segment_gb: 0,
            allocation_strategy: default_shared_l2_alloc_strategy(),
            eviction_high_watermark_pct: default_shared_l2_evict_watermark_pct(),
            eviction_ratio_pct: default_shared_l2_evict_ratio_pct(),
            client_ttl_secs: default_shared_l2_client_ttl_secs(),
            lease_ttl_ms: default_shared_l2_lease_ttl_ms(),
            soft_pin_ttl_ms: default_shared_l2_soft_pin_ttl_ms(),
        }
    }
}

fn default_shared_l2_backend() -> String {
    "nebula_kv".to_string()
}
fn default_shared_l2_protocol() -> String {
    "rdma".to_string()
}
fn default_shared_l2_segment_gb() -> u32 {
    64
}
fn default_shared_l2_alloc_strategy() -> String {
    "free_ratio_first".to_string()
}
fn default_shared_l2_evict_watermark_pct() -> u8 {
    85
}
fn default_shared_l2_evict_ratio_pct() -> u8 {
    5
}
fn default_shared_l2_client_ttl_secs() -> u64 {
    600
}
fn default_shared_l2_lease_ttl_ms() -> u64 {
    60_000
}
fn default_shared_l2_soft_pin_ttl_ms() -> u64 {
    3_600_000
}

/// Shared-KV orchestration params for replicated prefix sharing (e.g. multi-replica
/// `xengine`/`vllm`/`sglang`) and `pd_split` topologies, backed by Nebula's native
/// Rust KV Cache Manager (`crates/kv`, `nebula serve kv`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct KvSharingSpec {
    /// HTTP(S) base URL of the Nebula KV Cache Manager (`http://host:9000`).
    pub remote_url: String,
    /// Wire encoding format (default `"naive"`).
    #[serde(default = "default_kv_serde")]
    pub serde: String,

    /// **L1 tier**: host DRAM cache size in GB.
    ///
    /// `None` keeps the default (5 GB). Explicit `Some(0)` disables L1 DRAM
    /// (requires an L2 NVMe tier).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_cpu_size_gb: Option<u32>,

    /// **L2 tier**: local NVMe path for the disk tier. `None` = L2 disabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_disk_path: Option<String>,

    /// L2 tier size in GB (required when `local_disk_path` is set).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_disk_size_gb: Option<u32>,

    /// Lease TTL in seconds for Nebula KV Manager `POST /v1/kv/pin` (Tool-Pause spine pins).
    ///
    /// `None` uses [`DEFAULT_PIN_TIMEOUT_SEC`] (300 s). Pins can also be released early
    /// via `POST /v1/kv/unpin`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pin_timeout_sec: Option<u32>,

    /// Host DRAM reserved for Tool-Pause pinned prefixes, inside the declared L1 tier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pin_budget_gb: Option<u32>,

    /// Optional cluster-wide Unified Shared Host DRAM L2 pool specification (Phase 2).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_l2: Option<SharedL2PoolSpec>,
}

/// Default `pin_timeout_sec` for Nebula KV pin leases.
pub const DEFAULT_PIN_TIMEOUT_SEC: u32 = 300;
/// Accepted `pin_timeout_sec` range (30 s ..= 1800 s).
pub const PIN_TIMEOUT_SEC_RANGE: std::ops::RangeInclusive<u32> = 30..=1800;

/// Canonical KV chunk alignment in tokens used for prefix hashing, lookup, and pinning.
pub const KV_CHUNK_TOKENS: usize = 256;

/// Default L1 tier name used by `POST /v1/kv/pin` and `POST /v1/kv/clear`.
pub const DEFAULT_KV_TIER: &str = "L1Dram";

fn default_kv_serde() -> String {
    "naive".to_string()
}

/// Per-replica placement desired state (subset of runtime `PlacementAssignment`).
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
    /// Role for pd_split topology (ignored when replicated).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<ReplicaRole>,
}

/// Declares how a model should run — similar to a K8s Deployment spec.
///
/// Stored in MetaStore under `/deployments/{model_uid}`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelDeployment {
    /// References the ModelSpec's model_uid.
    pub model_uid: String,

    /// User-writable desired state: `running` or `stopped`.
    pub desired_state: DesiredState,

    /// Number of desired replicas.
    #[serde(default = "default_replicas")]
    pub replicas: u32,

    /// Minimum replicas for autoscaling. None means use `replicas` as fixed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_replicas: Option<u32>,

    /// Maximum replicas for autoscaling. None means use `replicas` as fixed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_replicas: Option<u32>,

    /// Optional node affinity constraint. None means Scheduler decides.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_affinity: Option<String>,

    /// Optional GPU affinity constraint. None means Scheduler decides.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_affinity: Option<Vec<u32>>,

    /// Per-replica placement overrides; length must equal `replicas` when set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replica_specs: Option<Vec<ReplicaPlacementSpec>>,

    /// Overrides for ModelSpec.config fields (merge semantics — only specified fields override).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_overrides: Option<ModelConfig>,

    /// Pin to a registered `EngineImage.id` (preferred over free-form docker_image).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_id: Option<String>,

    /// Optional pool affinity constraints. If non-empty, Scheduler only assigns to nodes in these pools.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_pools: Option<Vec<String>>,

    /// Human reason when forcing an image / platform override past defaults.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_override_reason: Option<String>,

    /// Compatibility rule ids applied when this deployment was last validated.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub compat_rule_ids: Vec<String>,

    /// Deployment topology. `None` = replicated (today's behavior).
    /// `pd_split` requires kv_sharing + role-complete replica_specs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topology: Option<DeploymentTopology>,

    /// Shared-KV orchestration for pd_split topology.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kv_sharing: Option<KvSharingSpec>,

    /// Monotonically increasing version; bumped on every change.
    /// Scheduler uses this to detect whether a re-plan is needed.
    #[serde(default)]
    pub version: u64,

    /// Last update timestamp (ms since epoch).
    #[serde(default)]
    pub updated_at_ms: u64,
}

fn default_replicas() -> u32 {
    1
}

/// Validate heterogeneous per-replica placement specs.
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

/// Convert a `SharedL2PoolSpec` into `xengine` worker environment variables for cross-node Shared L2.
pub fn xengine_shared_l2_env(spec: &SharedL2PoolSpec) -> Vec<(&'static str, String)> {
    let normalized = spec.backend.trim().to_ascii_lowercase();
    let xengine_backend = match normalized.as_str() {
        "nebula_kv" | "nebula" => "nebula_kv",
        "mooncake" | "mooncake_rdma" => "mooncake",
        "file_mock" => "file_mock",
        _ => return Vec::new(),
    };
    let mut env = vec![
        ("XENGINE_SHARED_L2_BACKEND", xengine_backend.to_string()),
        (
            "XENGINE_SHARED_L2_PROTOCOL",
            if xengine_backend == "nebula_kv" {
                "http".to_string()
            } else if spec.protocol.trim().is_empty() {
                "rdma".to_string()
            } else {
                spec.protocol.trim().to_ascii_lowercase()
            },
        ),
        (
            "XENGINE_SHARED_L2_SEGMENT_MB",
            (u64::from(spec.segment_gb_per_node) * 1024).to_string(),
        ),
    ];
    if let Some(master) = spec
        .master_addr
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        env.push(("XENGINE_SHARED_L2_MASTER", master.to_string()));
    }
    if let Some(meta) = spec
        .metadata_server
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        env.push(("XENGINE_SHARED_L2_METADATA_SERVER", meta.to_string()));
    }
    if let Some(devs) = spec
        .rdma_devices
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        env.push(("XENGINE_SHARED_L2_RDMA_DEVICES", devs.to_string()));
    }
    env
}

/// Nebula KV Cache Manager environment variables for a replica (works across
/// `vllm`, `sglang`, and `xengine` for both `Mixed` replicated prefix sharing/dedup
/// and `Prefill`/`Decode` `pd_split` roles).
///
/// Single source of truth for BOTH execution planes (`k8s-controller` pod env
/// and `node` engine launch env).
pub fn kv_sharing_env(role: ReplicaRole, kv: &KvSharingSpec) -> Vec<(&'static str, String)> {
    let mut env = vec![
        ("NEBULA_KV_MANAGER_URL", kv.remote_url.clone()),
        ("NEBULA_KV_SERDE", kv.serde.clone()),
        ("NEBULA_KV_CHUNK_TOKENS", KV_CHUNK_TOKENS.to_string()),
    ];
    match kv.local_cpu_size_gb {
        Some(0) => {
            env.push(("NEBULA_KV_L1_ENABLED", "false".to_string()));
        }
        other => {
            let local_cpu_size = other.unwrap_or(5);
            env.push(("NEBULA_KV_L1_ENABLED", "true".to_string()));
            env.push(("NEBULA_KV_L1_MAX_GB", local_cpu_size.to_string()));
        }
    }
    if let Some(sec) = kv.pin_timeout_sec {
        env.push(("NEBULA_KV_PIN_TIMEOUT_SEC", sec.to_string()));
    }
    if let Some(path) = kv
        .local_disk_path
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
    {
        env.push(("NEBULA_KV_L2_DISK_PATH", path.to_string()));
        env.push((
            "NEBULA_KV_L2_MAX_GB",
            kv.local_disk_size_gb.unwrap_or(0).to_string(),
        ));
    }
    match role {
        ReplicaRole::Prefill => {
            env.push(("NEBULA_KV_ROLE", "prefill".to_string()));
            env.push(("NEBULA_KV_SHARE_MODE", "pd_split".to_string()));
        }
        ReplicaRole::Decode => {
            env.push(("NEBULA_KV_ROLE", "decode".to_string()));
            env.push(("NEBULA_KV_SHARE_MODE", "pd_split".to_string()));
        }
        ReplicaRole::Mixed => {
            env.push(("NEBULA_KV_ROLE", "mixed".to_string()));
            env.push(("NEBULA_KV_SHARE_MODE", "shared".to_string()));
        }
    }
    env
}

/// The Nebula KV instance id a replica registers with (`{model_uid}-{replica_id}`).
pub fn kv_instance_id(model_uid: &str, replica_id: u32) -> String {
    format!("{model_uid}-{replica_id}")
}

/// Per-replica identity env vars injected alongside [`kv_sharing_env`].
pub fn nebula_kv_instance_env(model_uid: &str, replica_id: u32) -> Vec<(&'static str, String)> {
    vec![
        ("NEBULA_KV_MODEL_UID", model_uid.to_string()),
        (
            "NEBULA_KV_INSTANCE_ID",
            kv_instance_id(model_uid, replica_id),
        ),
    ]
}

/// Deepest `["<Tier>", n]` entry belonging to `model_uid`'s instances in a
/// Nebula KV manager `/v1/kv/lookup` response.
///
/// Instances registered via [`kv_instance_id`] are named `{model_uid}-{replica_id}`,
/// so filtering by `{model_uid}-` (or exact `model_uid`) prevents a shared
/// KV manager from reporting another model's cached prefix as a hit for
/// `model_uid`. Shared by both `control` and `router`.
pub fn max_matched_tokens_for_model(v: &serde_json::Value, model_uid: &str) -> u64 {
    let prefix = format!("{model_uid}-");
    fn scan(value: &serde_json::Value, model_uid: &str, prefix: &str) -> Option<u64> {
        match value {
            serde_json::Value::Array(a) => a.get(1).and_then(|n| n.as_u64()),
            serde_json::Value::Object(inner) => {
                // The prefix names *instances*; wrappers like `layout_info` must still be
                // traversed, so the filter only applies on the level whose values are
                // token lists.
                let instance_level = inner.values().any(|v| v.is_array());
                inner
                    .iter()
                    .filter(|(k, _)| k.as_str() != "event_id")
                    .filter(|(k, val)| {
                        !(instance_level && val.is_array())
                            || k.as_str() == model_uid
                            || k.as_str().starts_with(prefix)
                    })
                    .filter_map(|(_, val)| scan(val, model_uid, prefix))
                    .max()
            }
            _ => None,
        }
    }
    scan(v, model_uid, &prefix).unwrap_or(0)
}

/// Deepest `["<Backend>", n]` entry across all instances in a `/lookup` response
/// (`layout_info` nested or flat shape). Returns `None` when no positive match exists.
pub fn max_matched_tokens(v: &serde_json::Value) -> Option<u64> {
    fn scan(value: &serde_json::Value) -> Option<u64> {
        match value {
            serde_json::Value::Array(a) => a.get(1).and_then(|n| n.as_u64()).filter(|&n| n > 0),
            serde_json::Value::Object(inner) => inner
                .iter()
                .filter(|(k, _)| k.as_str() != "event_id")
                .filter_map(|(_, val)| scan(val))
                .max(),
            _ => None,
        }
    }
    scan(v)
}

/// Extract `host:port` from a Nebula KV Manager URL (`http://h:9000`, `h:9000/`, `h:9000`).
pub fn controller_addr(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    let without_scheme = trimmed
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(trimmed);
    let host_port = without_scheme.split('/').next()?.trim();
    if host_port.is_empty() {
        return None;
    }
    Some(host_port.to_string())
}

/// Wait until the Nebula KV Manager (`nebula serve kv`) accepts a TCP connection,
/// or `timeout` elapses. Returns `Ok(())` immediately when `manager_url` is `None`.
pub async fn wait_for_kv_manager(
    manager_url: Option<&str>,
    timeout: std::time::Duration,
) -> Result<(), String> {
    let Some(url) = manager_url.map(str::trim).filter(|u| !u.is_empty()) else {
        return Ok(());
    };
    let Some(addr) = controller_addr(url) else {
        return Err(format!("unparseable NEBULA_KV_MANAGER_URL: {url}"));
    };
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if tokio::net::TcpStream::connect(&addr).await.is_ok() {
            return Ok(());
        }
        if std::time::Instant::now() >= deadline {
            return Err(format!(
                "nebula kv manager not reachable at {addr} after {}s",
                timeout.as_secs()
            ));
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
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

/// Effective merged ModelConfig for a specific replica index:
/// `base_config` -> `deployment.config_overrides` -> `replica_specs[replica_id].config_overrides`.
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

/// Effective image reference (image_id or docker_image) for a specific replica index:
/// `replica_specs[replica_id].image_id` -> `deployment.image_id` -> `spec_docker_image`.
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

/// Normalize a platform identifier into its canonical hardware family
/// (`"nvidia-cuda"` / `"cuda-12.4-sm89"` -> `"cuda"`,
/// `"ascend-cann8.0-910b"` / `"huawei-ascend"` -> `"ascend"`,
/// `"amd-rocm"` -> `"rocm"`).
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

/// Validate a [`KvSharingSpec`] (used for both `Replicated` shared-prefix
/// deployments such as multi-replica `xengine` and `PdSplit` deployments).
pub fn validate_kv_sharing_spec(kv: &KvSharingSpec) -> Result<(), String> {
    let url = kv.remote_url.trim();
    let has_standalone_shared_l2 = kv.shared_l2.as_ref().is_some_and(|s| {
        let env = xengine_shared_l2_env(s);
        !env.is_empty()
            && env
                .iter()
                .any(|(k, v)| *k == "XENGINE_SHARED_L2_MASTER" && !v.is_empty())
    });
    if url.is_empty() {
        if !has_standalone_shared_l2 {
            return Err(
                "kv_sharing.remote_url must start with http:// or https:// (pointing to `nebula serve kv`, or declare a standalone shared_l2 backend with non-empty `master_addr`)"
                    .into(),
            );
        }
    } else if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err(format!(
            "kv_sharing.remote_url must start with http:// or https:// (pointing to `nebula serve kv`, got '{}')",
            kv.remote_url
        ));
    }
    if kv.serde != "naive" {
        return Err(format!(
            "kv_sharing.serde must be 'naive' (got '{}')",
            kv.serde
        ));
    }
    let has_disk_tier = kv
        .local_disk_path
        .as_deref()
        .map(str::trim)
        .is_some_and(|p| !p.is_empty())
        && kv.local_disk_size_gb.unwrap_or(0) > 0;
    if let Some(gb) = kv.local_cpu_size_gb {
        if gb == 0 && !has_disk_tier {
            return Err(
                "kv_sharing.local_cpu_size_gb must be > 0 unless an L2 NVMe tier (local_disk_path + local_disk_size_gb > 0) is declared"
                    .into(),
            );
        }
    }
    if let Some(sec) = kv.pin_timeout_sec {
        if !PIN_TIMEOUT_SEC_RANGE.contains(&sec) {
            return Err(format!(
                "kv_sharing.pin_timeout_sec must be within {}..={} (got {sec})",
                PIN_TIMEOUT_SEC_RANGE.start(),
                PIN_TIMEOUT_SEC_RANGE.end()
            ));
        }
    }
    if let Some(pin_gb) = kv.pin_budget_gb {
        let tier_gb = kv.local_cpu_size_gb.unwrap_or(5);
        if pin_gb == 0 {
            return Err(
                "kv_sharing.pin_budget_gb must be > 0 (unset it to disable the reserve)".into(),
            );
        }
        if pin_gb >= tier_gb {
            return Err(format!(
                "kv_sharing.pin_budget_gb ({pin_gb} GB) must be smaller than the L1 tier ({tier_gb} GB): pins are unevictable, so the remainder is the whole cache working set"
            ));
        }
    }
    if let Some(path) = kv.local_disk_path.as_deref() {
        if path.trim().is_empty() {
            return Err("kv_sharing.local_disk_path is empty".into());
        }
        match kv.local_disk_size_gb {
            Some(0) | None => {
                return Err("kv_sharing.local_disk_path requires local_disk_size_gb > 0".into())
            }
            Some(_) => {}
        }
    }
    Ok(())
}

/// Shared validation for deployments with `kv_sharing` or `pd_split` topology.
///
/// Rules:
/// 1. `replicated` deployments reject explicit prefill/decode roles, but MAY
///    declare `kv_sharing` to enable cross-replica KV prefix sharing/dedup
///    (supported for `vllm`, `sglang`, and `xengine`).
/// 2. `pd_split` requires `kv_sharing` (pointing to `nebula serve kv`),
///    explicit non-mixed roles (at least 1 prefill + 1 decode), and a supported
///    engine (`vllm`, `sglang`, or `xengine`).
/// 3. `pd_split` v1 forbids autoscaling (`min_replicas` / `max_replicas` != `replicas`).
/// 4. `pd_split` enforces uniform KV compatibility across replicas.
#[cfg(test)]
pub fn validate_pd_split(
    deployment: &ModelDeployment,
    engine_type: Option<&str>,
) -> Result<(), String> {
    validate_pd_split_with_context(deployment, engine_type, None, &[])
}

pub fn validate_pd_split_with_context(
    deployment: &ModelDeployment,
    engine_type: Option<&str>,
    base_config: Option<&ModelConfig>,
    replica_platforms: &[Option<String>],
) -> Result<(), String> {
    let topology = deployment
        .topology
        .unwrap_or(DeploymentTopology::Replicated);

    match topology {
        DeploymentTopology::Replicated => {
            if let Some(specs) = deployment.replica_specs.as_ref() {
                if specs.iter().any(|s| s.role.is_some()) {
                    return Err(
                        "replica role is only valid with topology=pd_split; remove role fields or set topology".into(),
                    );
                }
            }
            if let Some(ref kv) = deployment.kv_sharing {
                validate_kv_sharing_spec(kv)?;
            }
            Ok(())
        }
        DeploymentTopology::PdSplit => {
            let engine = engine_type.unwrap_or("vllm");
            if !matches!(engine, "vllm" | "sglang" | "xengine") {
                return Err(format!(
                    "pd_split requires engine_type in [vllm, sglang, xengine]; got '{engine}'"
                ));
            }

            if let Some(min) = deployment.min_replicas {
                if min != deployment.replicas {
                    return Err(format!(
                        "pd_split v1 does not support autoscaling; min_replicas ({min}) must equal replicas ({})",
                        deployment.replicas
                    ));
                }
            }
            if let Some(max) = deployment.max_replicas {
                if max != deployment.replicas {
                    return Err(format!(
                        "pd_split v1 does not support autoscaling; max_replicas ({max}) must equal replicas ({})",
                        deployment.replicas
                    ));
                }
            }

            let kv = deployment
                .kv_sharing
                .as_ref()
                .ok_or_else(|| "pd_split requires kv_sharing (remote_url + serde)".to_string())?;
            validate_kv_sharing_spec(kv)?;

            let specs = deployment.replica_specs.as_ref().ok_or_else(|| {
                "pd_split requires replica_specs with explicit roles (at least 1 prefill and 1 decode)"
                    .to_string()
            })?;
            if specs.len() != deployment.replicas as usize {
                return Err(format!(
                    "replica_specs length {} must match replicas {}",
                    specs.len(),
                    deployment.replicas
                ));
            }
            let mut has_prefill = false;
            let mut has_decode = false;
            let mut expected_dtype: Option<String> = None;
            let mut expected_block_size: Option<u32> = None;
            let mut expected_hw_family: Option<String> = None;

            for (idx, spec) in specs.iter().enumerate() {
                match spec.role {
                    Some(ReplicaRole::Prefill) => has_prefill = true,
                    Some(ReplicaRole::Decode) => has_decode = true,
                    Some(ReplicaRole::Mixed) | None => {
                        return Err(format!(
                            "pd_split replica_specs[{idx}] must have role=prefill or decode (not mixed)"
                        ));
                    }
                }

                // Rule 7: conservative KV-compatibility scope per replica
                let cfg = effective_replica_config(deployment, base_config, idx);
                let tp = cfg
                    .as_ref()
                    .and_then(|c| c.tensor_parallel_size)
                    .unwrap_or(1);
                if tp != 1 {
                    return Err(format!(
                        "pd_split v1 requires tensor_parallel_size=1 per replica (replica_specs[{idx}] has tensor_parallel_size={tp})"
                    ));
                }
                let gpus = spec
                    .gpu_indices
                    .as_ref()
                    .or(deployment.gpu_affinity.as_ref());
                if let Some(g) = gpus {
                    if g.len() > 1 {
                        return Err(format!(
                            "pd_split v1 requires 1 GPU per replica (TP=1); replica_specs[{idx}] specifies {} GPUs",
                            g.len()
                        ));
                    }
                }

                let dtype = cfg
                    .as_ref()
                    .and_then(|c| c.kv_cache_dtype.as_deref())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("auto")
                    .to_ascii_lowercase();
                if let Some(ref exp) = expected_dtype {
                    if exp != &dtype {
                        return Err(format!(
                            "pd_split requires identical kv_cache_dtype across all replicas (replica 0 has '{exp}', replica {idx} has '{dtype}')"
                        ));
                    }
                } else {
                    expected_dtype = Some(dtype);
                }

                let block_size = cfg.as_ref().and_then(|c| c.block_size).unwrap_or(16);
                if let Some(exp) = expected_block_size {
                    if exp != block_size {
                        return Err(format!(
                            "pd_split requires identical block_size across all replicas (replica 0 has {exp}, replica {idx} has {block_size})"
                        ));
                    }
                } else {
                    expected_block_size = Some(block_size);
                }
                if block_size != 16 {
                    return Err(format!(
                        "pd_split v1 requires block_size=16 (replica {idx} has block_size={block_size})"
                    ));
                }

                if let Some(Some(plat)) = replica_platforms.get(idx) {
                    let fam = hardware_family_of_platform(plat);
                    if !fam.is_empty() {
                        if fam != "cuda" {
                            return Err(format!(
                                "pd_split v1 KV sharing is only verified on CUDA hardware family (replica {idx} resolved to platform '{plat}')"
                            ));
                        }
                        if let Some(ref exp) = expected_hw_family {
                            if exp != &fam {
                                return Err(format!(
                                    "pd_split requires identical hardware family across all replicas (replica 0 has '{exp}', replica {idx} has '{fam}')"
                                ));
                            }
                        } else {
                            expected_hw_family = Some(fam);
                        }
                    }
                }
            }
            if !has_prefill {
                return Err("pd_split requires at least 1 prefill replica".into());
            }
            if !has_decode {
                return Err("pd_split requires at least 1 decode replica".into());
            }

            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pd_dep() -> ModelDeployment {
        ModelDeployment {
            model_uid: "m1".into(),
            desired_state: DesiredState::Running,
            replicas: 2,
            min_replicas: None,
            max_replicas: None,
            node_affinity: None,
            gpu_affinity: None,
            replica_specs: Some(vec![
                ReplicaPlacementSpec {
                    role: Some(ReplicaRole::Prefill),
                    ..Default::default()
                },
                ReplicaPlacementSpec {
                    role: Some(ReplicaRole::Decode),
                    ..Default::default()
                },
            ]),
            config_overrides: None,
            image_id: None,
            allowed_pools: None,
            image_override_reason: None,
            compat_rule_ids: vec![],
            topology: Some(DeploymentTopology::PdSplit),
            kv_sharing: Some(KvSharingSpec {
                remote_url: "http://host:9000".into(),
                serde: "naive".into(),
                ..Default::default()
            }),
            version: 1,
            updated_at_ms: 0,
        }
    }

    #[test]
    fn kv_sharing_env_emits_nebula_kv_vars_for_all_roles() {
        let kv = KvSharingSpec {
            remote_url: "http://h:9000".into(),
            serde: "naive".into(),
            ..Default::default()
        };
        let get = |env: &Vec<(&str, String)>, k: &str| {
            env.iter().find(|(n, _)| *n == k).map(|(_, v)| v.clone())
        };

        let prefill = kv_sharing_env(ReplicaRole::Prefill, &kv);
        assert_eq!(
            get(&prefill, "NEBULA_KV_MANAGER_URL"),
            Some("http://h:9000".into())
        );
        assert_eq!(get(&prefill, "NEBULA_KV_ROLE"), Some("prefill".into()));
        assert_eq!(
            get(&prefill, "NEBULA_KV_SHARE_MODE"),
            Some("pd_split".into())
        );

        let decode = kv_sharing_env(ReplicaRole::Decode, &kv);
        assert_eq!(get(&decode, "NEBULA_KV_ROLE"), Some("decode".into()));
        assert_eq!(
            get(&decode, "NEBULA_KV_SHARE_MODE"),
            Some("pd_split".into())
        );

        // Mixed (replicated prefix sharing/dedup for xengine/vllm/sglang)
        let mixed = kv_sharing_env(ReplicaRole::Mixed, &kv);
        assert_eq!(get(&mixed, "NEBULA_KV_ROLE"), Some("mixed".into()));
        assert_eq!(get(&mixed, "NEBULA_KV_SHARE_MODE"), Some("shared".into()));
    }

    #[test]
    fn kv_sharing_env_declares_pin_lease_only_when_set() {
        let mut kv = KvSharingSpec {
            remote_url: "http://h:9000".into(),
            ..Default::default()
        };
        let env = kv_sharing_env(ReplicaRole::Decode, &kv);
        assert!(
            !env.iter().any(|(k, _)| *k == "NEBULA_KV_PIN_TIMEOUT_SEC"),
            "undeclared pin TTL must keep the default"
        );
        kv.pin_timeout_sec = Some(600);
        let env = kv_sharing_env(ReplicaRole::Prefill, &kv);
        let ttl = env
            .iter()
            .find(|(k, _)| *k == "NEBULA_KV_PIN_TIMEOUT_SEC")
            .map(|(_, v)| v.as_str());
        assert_eq!(ttl, Some("600"));
        assert_eq!(DEFAULT_PIN_TIMEOUT_SEC, 300);
    }

    #[test]
    fn instance_env_matches_nebula_kv_keys() {
        let env = nebula_kv_instance_env("xengine-qwen", 2);
        let get = |k: &str| env.iter().find(|(n, _)| *n == k).map(|(_, v)| v.clone());
        assert_eq!(get("NEBULA_KV_MODEL_UID"), Some("xengine-qwen".into()));
        assert_eq!(get("NEBULA_KV_INSTANCE_ID"), Some("xengine-qwen-2".into()));
    }

    /// Wire format is the documented contract (pool.md): lowercase
    /// `prefill`/`decode`/`mixed` and `pd_split`.
    #[test]
    fn role_and_topology_wire_format_is_snake_case() {
        assert_eq!(
            serde_json::to_string(&ReplicaRole::Prefill).unwrap(),
            "\"prefill\""
        );
        assert_eq!(
            serde_json::to_string(&ReplicaRole::Decode).unwrap(),
            "\"decode\""
        );
        assert_eq!(
            serde_json::to_string(&ReplicaRole::Mixed).unwrap(),
            "\"mixed\""
        );
        assert_eq!(
            serde_json::to_string(&DeploymentTopology::PdSplit).unwrap(),
            "\"pd_split\""
        );
        let d: ModelDeployment = serde_json::from_str(
            r#"{"model_uid":"m","desired_state":"running","replicas":2,
                "replica_specs":[{"role":"prefill"},{"role":"decode"}],
                "topology":"pd_split",
                "kv_sharing":{"remote_url":"http://h:9000"}}"#,
        )
        .unwrap();
        assert_eq!(d.topology, Some(DeploymentTopology::PdSplit));
        assert_eq!(
            d.replica_specs.as_ref().unwrap()[1].role,
            Some(ReplicaRole::Decode)
        );
    }

    #[test]
    fn pd_split_valid_for_vllm_sglang_and_xengine() {
        assert!(validate_pd_split(&pd_dep(), Some("vllm")).is_ok());
        assert!(validate_pd_split(&pd_dep(), Some("sglang")).is_ok());
        assert!(validate_pd_split(&pd_dep(), Some("xengine")).is_ok());
        assert!(validate_pd_split(&pd_dep(), Some("unknown-engine")).is_err());
    }

    #[test]
    fn pd_split_requires_kv_sharing() {
        let mut d = pd_dep();
        d.kv_sharing = None;
        assert!(validate_pd_split(&d, Some("vllm")).is_err());
    }

    #[test]
    fn pd_split_rejects_mixed_role() {
        let mut d = pd_dep();
        d.replica_specs.as_mut().unwrap()[0].role = Some(ReplicaRole::Mixed);
        assert!(validate_pd_split(&d, Some("vllm")).is_err());
    }

    #[test]
    fn pd_split_requires_both_roles() {
        let mut d = pd_dep();
        d.replica_specs.as_mut().unwrap()[1].role = Some(ReplicaRole::Prefill);
        assert!(validate_pd_split(&d, Some("vllm")).is_err()); // no decode
    }

    #[test]
    fn pd_split_rejects_non_naive_serde() {
        let mut d = pd_dep();
        d.kv_sharing.as_mut().unwrap().serde = "cachegen".into();
        assert!(validate_pd_split(&d, Some("vllm")).is_err());
    }

    #[test]
    fn replicated_rejects_explicit_roles() {
        let mut d = pd_dep();
        d.topology = None; // replicated
        assert!(validate_pd_split(&d, Some("vllm")).is_err());
    }

    #[test]
    fn replicated_without_roles_is_fine() {
        let d = ModelDeployment {
            topology: None,
            kv_sharing: None,
            replica_specs: None,
            ..pd_dep()
        };
        assert!(validate_pd_split(&d, Some("vllm")).is_ok());
    }

    #[test]
    fn replicated_allows_kv_sharing_for_xengine_prefix_dedup() {
        let d = ModelDeployment {
            topology: Some(DeploymentTopology::Replicated),
            replica_specs: None,
            ..pd_dep()
        };
        assert!(validate_pd_split(&d, Some("xengine")).is_ok());
        assert!(validate_pd_split(&d, Some("vllm")).is_ok());
    }

    #[test]
    fn lookup_max_matched_tokens_filters_by_model_prefix() {
        let v = serde_json::json!({
            "event_id": "Lookup99",
            "layout_info": {
                "qwen-0": ["LocalCPUBackend", 256],
                "qwen-1": ["LocalCPUBackend", 768],
                "llama-0": ["LocalCPUBackend", 4096]
            }
        });
        assert_eq!(max_matched_tokens_for_model(&v, "qwen"), 768);
        assert_eq!(max_matched_tokens_for_model(&v, "llama"), 4096);
        assert_eq!(max_matched_tokens_for_model(&v, "deepseek"), 0);
        assert_eq!(max_matched_tokens(&v), Some(4096));
    }

    #[test]
    fn validate_replica_specs_length_mismatch() {
        let err = validate_replica_specs(2, &[ReplicaPlacementSpec::default()]).unwrap_err();
        assert!(err.contains("must match replicas"));
    }

    #[test]
    fn validate_replica_specs_rejects_duplicate_gpu() {
        let specs = vec![
            ReplicaPlacementSpec {
                node_id: Some("n1".into()),
                gpu_indices: Some(vec![0, 1]),
                ..Default::default()
            },
            ReplicaPlacementSpec {
                node_id: Some("n1".into()),
                gpu_indices: Some(vec![1]),
                ..Default::default()
            },
        ];
        let err = validate_replica_specs(2, &specs).unwrap_err();
        assert!(err.contains("duplicates gpu 1"));
    }

    #[test]
    fn pd_split_rejects_autoscaling_bounds() {
        let mut d = pd_dep();
        d.min_replicas = Some(1);
        assert!(validate_pd_split(&d, Some("vllm")).is_err());

        let mut d2 = pd_dep();
        d2.max_replicas = Some(4);
        assert!(validate_pd_split(&d2, Some("vllm")).is_err());

        let mut d3 = pd_dep();
        d3.min_replicas = Some(2);
        d3.max_replicas = Some(2);
        assert!(validate_pd_split(&d3, Some("vllm")).is_ok());
    }

    #[test]
    fn pd_split_enforces_kv_compat_scope() {
        // TP > 1 in base config rejected
        let base_tp2 = ModelConfig {
            tensor_parallel_size: Some(2),
            ..Default::default()
        };
        let err = validate_pd_split_with_context(&pd_dep(), Some("vllm"), Some(&base_tp2), &[])
            .unwrap_err();
        assert!(err.contains("tensor_parallel_size=1"), "{err}");

        // TP > 1 in replica override rejected
        let mut d_tp = pd_dep();
        d_tp.replica_specs.as_mut().unwrap()[1].config_overrides = Some(ModelConfig {
            tensor_parallel_size: Some(2),
            ..Default::default()
        });
        assert!(validate_pd_split(&d_tp, Some("vllm")).is_err());

        // Mismatched kv_cache_dtype across replicas rejected
        let mut d_dtype = pd_dep();
        d_dtype.replica_specs.as_mut().unwrap()[0].config_overrides = Some(ModelConfig {
            kv_cache_dtype: Some("fp8".into()),
            ..Default::default()
        });
        let err = validate_pd_split(&d_dtype, Some("vllm")).unwrap_err();
        assert!(err.contains("kv_cache_dtype"), "{err}");

        // Uniform kv_cache_dtype across replicas accepted
        d_dtype.replica_specs.as_mut().unwrap()[1].config_overrides = Some(ModelConfig {
            kv_cache_dtype: Some("fp8".into()),
            ..Default::default()
        });
        assert!(validate_pd_split(&d_dtype, Some("vllm")).is_ok());

        // Non-16 block_size rejected
        let mut d_bs = pd_dep();
        d_bs.config_overrides = Some(ModelConfig {
            block_size: Some(32),
            ..Default::default()
        });
        let err = validate_pd_split(&d_bs, Some("vllm")).unwrap_err();
        assert!(err.contains("block_size=16"), "{err}");

        // Non-CUDA hardware family rejected
        let err = validate_pd_split_with_context(
            &pd_dep(),
            Some("vllm"),
            None,
            &[
                Some(crate::DEFAULT_NODE_PLATFORM.into()),
                Some("huawei-ascend".into()),
            ],
        )
        .unwrap_err();
        assert!(err.contains("CUDA hardware family"), "{err}");

        // Real production platform identifier ("nvidia-cuda") and CUDA variants accepted
        assert_eq!(
            hardware_family_of_platform(crate::DEFAULT_NODE_PLATFORM),
            "cuda"
        );
        assert!(validate_pd_split_with_context(
            &pd_dep(),
            Some("vllm"),
            None,
            &[
                Some(crate::DEFAULT_NODE_PLATFORM.into()),
                Some("nvidia-cuda".into()),
            ],
        )
        .is_ok());
        assert!(validate_pd_split_with_context(
            &pd_dep(),
            Some("vllm"),
            None,
            &[Some("cuda-12.4-sm89".into()), Some("cuda-12.4-sm90".into())],
        )
        .is_ok());
    }

    #[test]
    fn controller_url_is_reduced_to_a_socket_address() {
        assert_eq!(
            controller_addr("http://127.0.0.1:9000").as_deref(),
            Some("127.0.0.1:9000")
        );
        assert_eq!(
            controller_addr("127.0.0.1:9001/").as_deref(),
            Some("127.0.0.1:9001")
        );
        assert_eq!(
            controller_addr(" http://nebula-kv.ns:9000 ").as_deref(),
            Some("nebula-kv.ns:9000")
        );
        assert_eq!(controller_addr("   "), None);
    }

    #[tokio::test]
    async fn kv_manager_gate_fails_fast_when_nothing_listens() {
        assert!(
            wait_for_kv_manager(None, std::time::Duration::from_millis(10))
                .await
                .is_ok()
        );

        let started = std::time::Instant::now();
        let err = wait_for_kv_manager(Some("127.0.0.1:9"), std::time::Duration::from_millis(300))
            .await
            .expect_err("must not succeed without a listener");
        assert!(err.contains("not reachable"), "{err}");
        assert!(
            started.elapsed() >= std::time::Duration::from_millis(300),
            "the gate must wait for its budget, not give up instantly"
        );
    }

    #[tokio::test]
    async fn kv_manager_gate_passes_once_something_listens() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = listener.accept().await;
        });
        assert!(wait_for_kv_manager(
            Some(&format!("http://{addr}")),
            std::time::Duration::from_secs(2)
        )
        .await
        .is_ok());
    }

    #[test]
    fn kv_tier_declaration_maps_to_nebula_kv_env() {
        let kv = KvSharingSpec {
            remote_url: "http://store:9000".into(),
            serde: "naive".into(),
            ..Default::default()
        };
        let env = kv_sharing_env(ReplicaRole::Prefill, &kv);
        let get = |k: &str| env.iter().find(|(n, _)| *n == k).map(|(_, v)| v.clone());
        assert_eq!(get("NEBULA_KV_L1_MAX_GB").as_deref(), Some("5"));
        assert!(!env.iter().any(|(n, _)| *n == "NEBULA_KV_L2_DISK_PATH"));

        // Declared L1 + L2.
        let kv = KvSharingSpec {
            remote_url: "http://store:9000".into(),
            serde: "naive".into(),
            local_cpu_size_gb: Some(24),
            local_disk_path: Some("/nvme/kv".into()),
            local_disk_size_gb: Some(512),
            pin_timeout_sec: None,
            pin_budget_gb: None,
            shared_l2: None,
        };
        let env = kv_sharing_env(ReplicaRole::Decode, &kv);
        let get = |k: &str| env.iter().find(|(n, _)| *n == k).map(|(_, v)| v.clone());
        assert_eq!(get("NEBULA_KV_L1_MAX_GB").as_deref(), Some("24"));
        assert_eq!(get("NEBULA_KV_L2_DISK_PATH").as_deref(), Some("/nvme/kv"));
        assert_eq!(get("NEBULA_KV_L2_MAX_GB").as_deref(), Some("512"));
        assert_eq!(get("NEBULA_KV_ROLE").as_deref(), Some("decode"));
    }

    #[test]
    fn pin_budget_must_fit_inside_the_declared_tier() {
        let mut d = pd_dep();
        d.kv_sharing = Some(KvSharingSpec {
            remote_url: "http://store:9000".into(),
            serde: "naive".into(),
            local_cpu_size_gb: Some(8),
            pin_budget_gb: Some(0),
            ..Default::default()
        });
        assert!(validate_pd_split(&d, Some("vllm"))
            .unwrap_err()
            .contains("pin_budget_gb"));

        let mut full = pd_dep();
        full.kv_sharing = Some(KvSharingSpec {
            remote_url: "http://store:9000".into(),
            serde: "naive".into(),
            local_cpu_size_gb: Some(8),
            pin_budget_gb: Some(8),
            ..Default::default()
        });
        assert!(validate_pd_split(&full, Some("vllm"))
            .unwrap_err()
            .contains("must be smaller than the L1 tier"));

        let mut implicit = pd_dep();
        implicit.kv_sharing = Some(KvSharingSpec {
            remote_url: "http://store:9000".into(),
            serde: "naive".into(),
            pin_budget_gb: Some(5),
            ..Default::default()
        });
        assert!(validate_pd_split(&implicit, Some("vllm"))
            .unwrap_err()
            .contains("must be smaller than the L1 tier"));

        let mut ok = pd_dep();
        ok.kv_sharing = Some(KvSharingSpec {
            remote_url: "http://store:9000".into(),
            serde: "naive".into(),
            local_cpu_size_gb: Some(8),
            pin_budget_gb: Some(2),
            ..Default::default()
        });
        assert!(validate_pd_split(&ok, Some("vllm")).is_ok());
    }

    #[test]
    fn kv_tier_declaration_is_validated() {
        let mut d = pd_dep();
        d.kv_sharing = Some(KvSharingSpec {
            remote_url: "http://store:9000".into(),
            serde: "naive".into(),
            local_cpu_size_gb: Some(0),
            ..Default::default()
        });
        assert!(validate_pd_split(&d, Some("vllm"))
            .unwrap_err()
            .contains("local_cpu_size_gb"));

        let mut d2 = pd_dep();
        d2.kv_sharing = Some(KvSharingSpec {
            remote_url: "http://store:9000".into(),
            serde: "naive".into(),
            local_disk_path: Some("/nvme/kv".into()),
            local_disk_size_gb: None,
            ..Default::default()
        });
        assert!(validate_pd_split(&d2, Some("vllm"))
            .unwrap_err()
            .contains("local_disk_size_gb"));

        let mut ok = pd_dep();
        ok.kv_sharing = Some(KvSharingSpec {
            remote_url: "http://store:9000".into(),
            serde: "naive".into(),
            local_cpu_size_gb: Some(8),
            local_disk_path: Some("/nvme/kv".into()),
            local_disk_size_gb: Some(64),
            pin_timeout_sec: None,
            pin_budget_gb: None,
            shared_l2: None,
        });
        assert!(validate_pd_split(&ok, Some("vllm")).is_ok());

        let mut nvme_only = pd_dep();
        nvme_only.kv_sharing = Some(KvSharingSpec {
            remote_url: "http://store:9000".into(),
            serde: "naive".into(),
            local_cpu_size_gb: Some(0),
            local_disk_path: Some("/nvme/kv".into()),
            local_disk_size_gb: Some(128),
            pin_timeout_sec: None,
            pin_budget_gb: None,
            shared_l2: None,
        });
        assert!(validate_pd_split(&nvme_only, Some("vllm")).is_ok());
        let env = kv_sharing_env(ReplicaRole::Prefill, nvme_only.kv_sharing.as_ref().unwrap());
        assert!(env
            .iter()
            .any(|(k, v)| *k == "NEBULA_KV_L1_ENABLED" && v == "false"));
        assert!(!env.iter().any(|(k, _)| *k == "NEBULA_KV_L1_MAX_GB"));
        assert!(env
            .iter()
            .any(|(k, v)| *k == "NEBULA_KV_L2_DISK_PATH" && v == "/nvme/kv"));
        assert!(env
            .iter()
            .any(|(k, v)| *k == "NEBULA_KV_L2_MAX_GB" && v == "128"));
    }

    #[test]
    fn effective_replica_image_precedence() {
        let mut d = pd_dep();
        assert_eq!(
            effective_replica_image(&d, Some("spec/img:1"), 0),
            Some("spec/img:1")
        );
        d.image_id = Some("dep/img:2".into());
        assert_eq!(
            effective_replica_image(&d, Some("spec/img:1"), 0),
            Some("dep/img:2")
        );
        d.replica_specs.as_mut().unwrap()[1].image_id = Some("rep/img:3".into());
        assert_eq!(
            effective_replica_image(&d, Some("spec/img:1"), 0),
            Some("dep/img:2")
        );
        assert_eq!(
            effective_replica_image(&d, Some("spec/img:1"), 1),
            Some("rep/img:3")
        );
    }

    #[test]
    fn validate_kv_sharing_allows_empty_remote_url_only_for_standalone_shared_l2() {
        let mut standalone = KvSharingSpec {
            remote_url: String::new(),
            serde: "naive".into(),
            local_cpu_size_gb: None,
            local_disk_path: None,
            local_disk_size_gb: None,
            pin_timeout_sec: None,
            pin_budget_gb: None,
            shared_l2: Some(SharedL2PoolSpec {
                backend: "mooncake_rdma".into(),
                master_addr: Some("10.0.0.1:50051".into()),
                metadata_server: Some("http://10.0.0.1:8080/metadata".into()),
                ..SharedL2PoolSpec::default()
            }),
        };
        assert!(validate_kv_sharing_spec(&standalone).is_ok());

        // Standalone nebula_kv Shared L2 with master_addr also validates with empty remote_url.
        standalone.shared_l2 = Some(SharedL2PoolSpec {
            backend: "nebula_kv".into(),
            master_addr: Some("http://10.0.0.1:9000".into()),
            ..SharedL2PoolSpec::default()
        });
        assert!(validate_kv_sharing_spec(&standalone).is_ok());

        // Missing master_addr with empty remote_url must be rejected.
        standalone.shared_l2 = Some(SharedL2PoolSpec {
            backend: "nebula_kv".into(),
            master_addr: None,
            ..SharedL2PoolSpec::default()
        });
        assert!(validate_kv_sharing_spec(&standalone).is_err());

        // Unknown backend or absent shared_l2 still requires http(s) remote_url.
        standalone.shared_l2 = Some(SharedL2PoolSpec {
            backend: "unknown_backend".into(),
            ..SharedL2PoolSpec::default()
        });
        assert!(validate_kv_sharing_spec(&standalone).is_err());

        standalone.shared_l2 = None;
        assert!(validate_kv_sharing_spec(&standalone).is_err());
    }
}
