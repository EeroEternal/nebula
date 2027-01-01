use std::sync::Arc;

use common::admission::TenantAdmission;
use meta::MetaStoreHandle;

use crate::audit::AuditWriter;
use crate::metrics::Metrics;
use crate::platform_auth::GatewayAuth;
use crate::sync::GatewayMetaSnapshot;

#[derive(Clone)]
pub struct AppState {
    pub _noop: Arc<()>,
    pub router_base_url: String,
    /// Present when `NEBULA_ROUTER_MODE=embedded`: route in-process instead of
    /// forwarding to a standalone `nebula-router` over HTTP (saves one hop).
    pub router: Option<Arc<router::Router>>,
    /// Embedded-mode upstream retry policy (parity with `nebula-router`).
    pub retry_max: u32,
    pub retry_backoff_ms: u64,
    /// When set (`NEBULA_GATEWAY_STAGE_TIMING=1`), log per-stage latencies.
    pub stage_timing: bool,
    /// Engine-level bounded fair queue admission (`NEBULA_GATEWAY_QUEUE_*`).
    pub queues: Option<Arc<common::queue::EngineQueues>>,
    /// Gateway → Router hop and control-plane HTTP.
    pub http: reqwest::Client,
    /// Engine data-plane transport (`NEBULA_UPSTREAM_TRANSPORT`); one attempt per call.
    pub upstream: std::sync::Arc<dyn common::UpstreamTransport>,
    pub store: Arc<MetaStoreHandle>,
    pub auth: GatewayAuth,
    pub metrics: Arc<Metrics>,
    pub max_request_body_bytes: usize,
    #[allow(dead_code)]
    pub log_path: String,
    pub audit: Option<Arc<AuditWriter>>,
    #[allow(dead_code)]
    pub bff_url: String,
    pub tenant_admission: TenantAdmission,
    /// In-memory reactive snapshot for hot-path tenant & model spec resolution.
    pub meta_snapshot: GatewayMetaSnapshot,
    /// Gateway-side bounded state store for `/v1/responses` `previous_response_id` continuation.
    pub response_state: Arc<crate::responses::ResponseStateStore>,
    /// `/gateways/` lease registry, present unless the divisor is pinned.
    pub member_registry: Option<Arc<crate::quota_members::MemberRegistry>>,
    pub session_extract: common::SessionExtractConfig,
    /// vLLM drop-in compatibility facade state (probes, sleep/cache control, metrics, aliases).
    pub vllm_compat: crate::vllm_compat::VllmCompatState,
}

impl AsRef<common::auth::AuthConfig> for AppState {
    fn as_ref(&self) -> &common::auth::AuthConfig {
        &self.auth.env
    }
}
