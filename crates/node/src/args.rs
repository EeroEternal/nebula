use clap::Parser;

#[derive(Debug, Clone, Parser)]
pub struct Args {
    #[arg(long, default_value = "node_1")]
    pub node_id: String,

    #[arg(long, default_value = "/tmp/nebula/engine.env")]
    pub engine_env_path: String,

    #[arg(long, default_value_t = 60_000)]
    pub heartbeat_ttl_ms: u64,

    #[arg(long, default_value_t = 3_000)]
    pub heartbeat_interval_ms: u64,

    #[arg(long, default_value_t = 180)]
    pub ready_timeout_secs: u64,

    /// xengine launch command (used in local binary and container modes).
    #[arg(long, default_value = "xe-server serve")]
    pub xengine_bin: String,

    /// Working directory for xengine local binary mode.
    #[arg(long, default_value = ".")]
    pub xengine_cwd: String,

    /// Host for xengine to bind to.
    #[arg(long, default_value = "0.0.0.0")]
    pub xengine_host: String,

    /// If set, launch xengine via `docker run` using this image.
    #[arg(long)]
    pub xengine_docker_image: Option<String>,

    /// Host path to mount as /model inside the xengine container.
    #[arg(long, default_value = "/DATA/Model")]
    pub xengine_model_dir: String,

    /// Tensor parallel world size for xengine (1..=8).
    #[arg(long)]
    pub xengine_tensor_parallel_size: Option<u32>,

    /// GPU memory utilization for xengine.
    #[arg(long)]
    pub xengine_gpu_memory_utilization: Option<f32>,

    /// Max number of concurrent sequences for xengine (1..=128).
    #[arg(long)]
    pub xengine_max_num_seqs: Option<u32>,

    /// Python xengine_worker package root inside the xengine container or host.
    #[arg(long, env = "XENGINE_WORKER_ROOT")]
    pub xengine_worker_root: Option<String>,

    /// Port for the Node HTTP API (containers, metrics).
    #[arg(long, default_value_t = 9090)]
    pub api_port: u16,

    #[command(flatten)]
    pub common: common::CommonArgs,
}
