pub mod admission;
pub mod benchmark;
pub mod capability;
pub mod capacity;
pub mod cluster;
pub mod compat;
pub mod endpoint;
pub mod engine_args;
pub mod engine_image;
pub mod engine_metrics;
pub mod execution_context;
pub mod json_model;
pub mod model_cache;
pub mod model_deployment;
pub mod model_request;
pub mod model_spec;
pub mod node_status;
pub mod placement;
pub mod pool;
pub mod queue;
pub mod quota_shard;
pub mod slo;
pub mod tenant;

pub use admission::{rate_limit_key, TenantAdmission};
pub use benchmark::{CanaryRelease, CanaryState};
pub use capability::{
    is_allowed_engine_env_entry, parse_version_tuple, resolve_engine_type, score_api_for_engine,
    static_capability, static_capability_xengine, static_version_support, tool_calling_for_engine,
    validate_engine_and_config, validate_engine_extra_env, validate_engine_type,
    validate_engine_version, validate_model_config, CapabilitySource, EngineCapability,
    EngineVersionSupport, ObservabilityCapability, QuantFormat, ReplicaCapability,
    ServingTopologyKind, SupportLevel, DEFAULT_ENGINE_TYPE, KNOWN_ENGINE_TYPES,
};
pub use capacity::{build_capacity_snapshot, CapacitySnapshot, ModelCapacityRow};
pub use cluster::ClusterStatus;
pub use compat::{
    default_compatibility_rules, evaluate_compatibility, CompatCheckInput, CompatVerdict,
    CompatibilityRule, PlacementRejectReason,
};
pub use endpoint::{
    EndpointInfo, EndpointKind, EndpointLifecycleState, EndpointStats, EndpointStatus,
    LoadObservation, WorkloadSnapshot,
};
pub use engine_args::{build_engine_extra_args, build_engine_extra_args_lenient};
pub use engine_image::{EngineImage, ImagePullStatus, NodeImageStatus, VersionPolicy};
pub use engine_metrics::{
    diagnose_hybrid_prefix_cache, is_valid_render_fingerprint, parse_engine_metrics,
    parse_engine_scrape_diagnostics, EngineScrapeDiagnostics, MAX_RENDER_FINGERPRINT_LEN,
};
pub use execution_context::{
    build_execution_context, build_gateway_execution_context, extract_session_id_from_json,
    extract_session_id_with_config, inject_execution_context, parse_and_sanitize_inference_hint,
    sign_trusted_tenant_header, verify_trusted_tenant_header, ExecutionContext, InferenceHint,
    SessionExtractConfig, SessionIdSource, ENV_TRUSTED_PROXY_SECRET, HEADER_BUDGET_TOKENS,
    HEADER_DEADLINE_MS, HEADER_HINT_TRUSTED, HEADER_INFERENCE_HINT, HEADER_INTERNAL_AUTH,
    HEADER_PRIORITY, HEADER_REPLICA_ID, HEADER_REQUEST_ID, HEADER_SESSION_ID, HEADER_TENANT_ID,
    HEADER_TENANT_SIG, MAX_SESSION_ID_LEN,
};
pub use json_model::{
    peek_json_model_field, rewrite_json_model_field, HEADER_NEBULA_MODEL, HEADER_NEBULA_MODEL_UID,
};
pub use model_cache::{
    AlertType, DiskAlert, DownloadPhase, DownloadProgress, EngineAlertType, EngineProbeAlert,
    ModelCacheEntry, NodeDiskStatus,
};
pub use model_deployment::{
    effective_replica_config, effective_replica_image, hardware_family_of_platform,
    merge_model_config, validate_replica_specs, DesiredState, ModelDeployment,
    ReplicaPlacementSpec, ReplicaRole,
};

pub use model_request::*;
pub use model_spec::{ModelSource, ModelSpec};
pub use node_status::{
    image_platforms_match, resolve_node_platform, GpuStatus, NodeStatus, DEFAULT_NODE_PLATFORM,
};
pub use placement::{next_placement_version, PlacementAssignment, PlacementPlan};
pub use pool::{HardwarePool, PoolRole};
pub use slo::{
    evaluate_slo, evaluate_slo_with_pools, DiagnosticEvent, ModelSlo, PdPoolTelemetry,
    SloComplianceStatus, SloEvaluation, SloMetricSample, SloSuggestion,
};
pub use tenant::{
    admit_static, estimate_cost, summarize_usage, usage_window_start_ms, AdmitDecision,
    CostPriceConfig, Tenant, TenantCostSummary, TenantDenyBreakdown, TenantDenyCode, TenantQuota,
    UsageWindow,
};

pub mod args;
pub mod auth;
pub mod http;
pub mod telemetry;
pub mod upstream;
pub use args::{parse_meta_endpoints, CommonArgs};
pub use http::{
    audit_http_client, build_http_client, control_plane_http_client, first_byte_timeout,
    first_byte_total_budget, health_http_client, proxy_http_client, stream_idle_timeout,
    ChunkDeadline, HttpClientOptions, DEFAULT_FIRST_BYTE_TOTAL_BUDGET_MS,
    DEFAULT_PROXY_FIRST_BYTE_TIMEOUT_MS, DEFAULT_STREAM_IDLE_TIMEOUT_MS,
};
pub use upstream::{
    reqwest_error_kind, upstream_transport_from_env, ReqwestTransport, UpstreamBody, UpstreamError,
    UpstreamRequest, UpstreamResponse, UpstreamStats, UpstreamTransport,
};
