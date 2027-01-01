//! MetaStore-backed API keys for machine integration (zero PostgreSQL).
//!
//! Env tokens (`NEBULA_AUTH_TOKENS`) remain supported; Bearer tokens are also
//! looked up in MetaStore under `/platform/api_keys/{sha256_hash}`.

use std::collections::HashSet;
use std::sync::Arc;

use axum::{
    body::Body,
    extract::State,
    http::{Request, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    Json,
};
use common::auth::{
    self, parse_auth_from_env, AuthConfig, AuthContext, RateWindow, Role, TokenBinding,
};
use meta::{MetaStore, MetaStoreHandle};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::state::AppState;

const API_KEY_PREFIX: &str = "/platform/api_keys/";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ApiKeyScope {
    Inference,
    Control,
    Admin,
}

impl ApiKeyScope {
    fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "inference" => Some(Self::Inference),
            "control" => Some(Self::Control),
            "admin" => Some(Self::Admin),
            _ => None,
        }
    }

    fn allows_path(self, path: &str) -> bool {
        match self {
            ApiKeyScope::Admin => true,
            ApiKeyScope::Control => path.starts_with("/platform/v1"),
            ApiKeyScope::Inference => {
                path.starts_with("/v1/")
                    && !path.starts_with("/v1/admin")
                    && !path.starts_with("/platform/")
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct ApiKeyRecord {
    pub principal: String,
    pub role: Role,
    pub scopes: HashSet<ApiKeyScope>,
    pub tenant_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredApiKey {
    name: String,
    role: String,
    #[serde(default)]
    scopes: Vec<String>,
    #[serde(default)]
    tenant_id: Option<String>,
    #[serde(default)]
    revoked: bool,
}

#[derive(Clone)]
pub struct ApiKeyStore {
    meta: Arc<MetaStoreHandle>,
}

impl ApiKeyStore {
    pub fn new(meta: Arc<MetaStoreHandle>) -> Self {
        Self { meta }
    }

    pub fn hash_key(raw: &str) -> String {
        let digest = Sha256::digest(raw.as_bytes());
        hex::encode(digest)
    }

    pub async fn lookup(&self, raw_token: &str) -> anyhow::Result<Option<ApiKeyRecord>> {
        let key_hash = Self::hash_key(raw_token);
        let key = format!("{API_KEY_PREFIX}{key_hash}");
        let Some((bytes, _)) = self.meta.get(&key).await? else {
            return Ok(None);
        };
        let stored: StoredApiKey = serde_json::from_slice(&bytes)?;
        if stored.revoked {
            return Ok(None);
        }
        let role = match stored.role.to_ascii_lowercase().as_str() {
            "admin" => Role::Admin,
            "operator" => Role::Operator,
            _ => Role::Viewer,
        };
        let scopes = stored
            .scopes
            .iter()
            .filter_map(|s| ApiKeyScope::parse(s))
            .collect();
        Ok(Some(ApiKeyRecord {
            principal: stored.name,
            role,
            scopes,
            tenant_id: stored.tenant_id,
        }))
    }
}

#[derive(Debug, Clone)]
pub enum VllmInferenceAuth {
    /// Default Nebula mode (`NEBULA_VLLM_COMPAT` not set): standard auth rules apply.
    Disabled,
    /// `vllm serve` without `--api-key`: read-only/inference vLLM paths are open (`Role::Viewer`),
    /// while mutating engine controls (`/sleep`, `/wake_up`, `/pause`, `/resume`,
    /// `/reset_prefix_cache`) and `/platform/v1/*` remain strictly protected by standard auth.
    Open,
    /// `vllm serve --api-key ...`: keys grant access to vLLM inference & control paths only,
    /// and are explicitly forbidden (`403`) on `/platform/v1/*`.
    ApiKeys(Arc<HashSet<String>>),
    /// `NEBULA_VLLM_API_KEYS` was explicitly set but malformed or empty after filtering.
    /// Fails closed on all vLLM paths (never falls back to `Open`).
    Misconfigured,
}

impl VllmInferenceAuth {
    pub fn parse_env_values(compat_raw: Option<&str>, keys_raw: Option<&str>) -> Self {
        let compat = compat_raw.is_some_and(|v| {
            matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes")
        });
        if !compat {
            return Self::Disabled;
        }
        let Some(raw) = keys_raw else {
            return Self::Open;
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            tracing::error!("NEBULA_VLLM_API_KEYS is set but empty; failing closed");
            return Self::Misconfigured;
        }
        let parsed: Option<Vec<String>> = if trimmed.starts_with('[') {
            serde_json::from_str::<Vec<String>>(trimmed).ok()
        } else {
            Some(trimmed.split(',').map(|s| s.trim().to_owned()).collect())
        };
        let Some(items) = parsed else {
            tracing::error!("NEBULA_VLLM_API_KEYS is malformed; failing closed");
            return Self::Misconfigured;
        };
        if items.is_empty() || items.iter().any(|k| k.trim().is_empty()) {
            tracing::error!("NEBULA_VLLM_API_KEYS contains empty entries; failing closed");
            return Self::Misconfigured;
        }
        let keys: HashSet<String> = items.into_iter().map(|k| k.trim().to_owned()).collect();
        Self::ApiKeys(Arc::new(keys))
    }

    pub fn from_env() -> Self {
        let compat = std::env::var("NEBULA_VLLM_COMPAT").ok();
        let keys = std::env::var("NEBULA_VLLM_API_KEYS").ok();
        Self::parse_env_values(compat.as_deref(), keys.as_deref())
    }
}

fn is_vllm_open_inference_path(path: &str) -> bool {
    if path.starts_with("/platform/") || path == "/platform" || path.starts_with("/v1/admin") {
        return false;
    }
    path.starts_with("/v1/")
        || matches!(
            path,
            "/tokenize" | "/detokenize" | "/is_sleeping" | "/is_paused"
        )
}

fn is_vllm_mutating_control_path(path: &str) -> bool {
    matches!(
        path,
        "/sleep" | "/wake_up" | "/pause" | "/resume" | "/reset_prefix_cache"
    )
}

#[derive(Clone)]
pub struct GatewayAuth {
    pub env: AuthConfig,
    pub api_keys: Option<Arc<ApiKeyStore>>,
    pub webhooks: Option<Arc<crate::platform_webhooks::WebhookStore>>,
    pub vllm_inference_auth: VllmInferenceAuth,
}

impl AsRef<AuthConfig> for GatewayAuth {
    fn as_ref(&self) -> &AuthConfig {
        &self.env
    }
}

pub fn build_gateway_auth(meta: Arc<MetaStoreHandle>) -> GatewayAuth {
    let env = parse_auth_from_env();
    let api_keys = Some(Arc::new(ApiKeyStore::new(meta.clone())));
    let webhooks = Some(Arc::new(crate::platform_webhooks::WebhookStore::new(meta)));
    let vllm_inference_auth = VllmInferenceAuth::from_env();
    tracing::info!("platform API key & webhook stores enabled (MetaStore)");
    GatewayAuth {
        env,
        api_keys,
        webhooks,
        vllm_inference_auth,
    }
}

fn extract_bearer(req: &Request<Body>) -> Option<String> {
    req.headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(|s| s.to_string())
        .or_else(|| {
            req.headers()
                .get("x-api-key")
                .and_then(|v| v.to_str().ok())
                .map(|s| s.to_string())
        })
}

fn scope_allows(record: &ApiKeyRecord, path: &str) -> bool {
    if record.scopes.contains(&ApiKeyScope::Admin) {
        return true;
    }
    record.scopes.iter().any(|scope| scope.allows_path(path))
}

pub async fn gateway_auth_middleware(
    State(st): State<AppState>,
    mut req: Request<Body>,
    next: Next,
) -> Result<Response, std::convert::Infallible> {
    let auth = &st.auth;
    let path = req.uri().path().to_string();

    if !auth.env.enabled {
        let ctx = AuthContext {
            principal: "guest".into(),
            role: Role::Admin,
            tenant_id: None,
        };
        req.extensions_mut().insert(ctx);
        return Ok(next.run(req).await);
    }

    // Isolated vLLM auth:
    // - Open mode allows unauthenticated access ONLY to inference/read paths (`/v1/*`, `/tokenize`,
    //   `/detokenize`, `/is_sleeping`, `/is_paused`), keeping mutating engine controls (`/sleep`,
    //   `/wake_up`, `/pause`, `/resume`, `/reset_prefix_cache`) and `/platform/v1/*` protected.
    // - ApiKeys mode allows configured vLLM keys on inference & vLLM control paths, and explicitly
    //   forbids them (403) on `/platform/v1/*`.
    // - Misconfigured mode fails closed on all vLLM paths (never falls back to Open).
    let is_vllm_open_path = is_vllm_open_inference_path(&path);
    let is_vllm_mut_path = is_vllm_mutating_control_path(&path);
    if is_vllm_open_path || is_vllm_mut_path {
        match &auth.vllm_inference_auth {
            VllmInferenceAuth::Disabled => {}
            VllmInferenceAuth::Misconfigured => {
                return Ok(auth::forbidden(
                    "invalid NEBULA_VLLM_API_KEYS configuration",
                ));
            }
            VllmInferenceAuth::Open => {
                if is_vllm_open_path && extract_bearer(&req).is_none() {
                    let ctx = AuthContext {
                        principal: "vllm-open".into(),
                        role: Role::Viewer,
                        tenant_id: None,
                    };
                    req.extensions_mut().insert(ctx);
                    return Ok(next.run(req).await);
                }
            }
            VllmInferenceAuth::ApiKeys(keys) => {
                if let Some(token) = extract_bearer(&req) {
                    if keys.contains(&token) {
                        let ctx = AuthContext {
                            principal: "vllm-api-key".into(),
                            role: Role::Viewer,
                            tenant_id: None,
                        };
                        req.extensions_mut().insert(ctx);
                        return Ok(next.run(req).await);
                    }
                }
            }
        }
    } else if let VllmInferenceAuth::ApiKeys(keys) = &auth.vllm_inference_auth {
        if let Some(token) = extract_bearer(&req) {
            if keys.contains(&token) && !auth.env.tokens.contains_key(&token) {
                return Ok(forbidden_scope());
            }
        }
    }

    let Some(token) = extract_bearer(&req) else {
        return Ok(auth::unauthorized("missing token"));
    };

    if let Some(binding) = auth.env.tokens.get(&token).cloned() {
        return apply_env_token(auth, req, next, token, binding).await;
    }

    if let Some(store) = &auth.api_keys {
        match store.lookup(&token).await {
            Ok(Some(record)) if scope_allows(&record, &path) => {
                if auth.env.limit_per_minute > 0 {
                    let key =
                        common::admission::rate_limit_key(record.tenant_id.as_deref(), &token);
                    let mut guard = auth.env.rate_limits.lock().await;
                    let entry = guard.entry(key).or_insert(RateWindow {
                        window_start: std::time::Instant::now(),
                        count: 0,
                    });
                    let now = std::time::Instant::now();
                    if now.duration_since(entry.window_start) >= std::time::Duration::from_secs(60)
                    {
                        entry.window_start = now;
                        entry.count = 0;
                    }
                    if entry.count >= auth.env.limit_per_minute {
                        return Ok(auth::quota_denied("tenant_rps_exceeded", "rate limited"));
                    }
                    entry.count += 1;
                }
                let ctx = AuthContext {
                    principal: record.principal,
                    role: record.role,
                    tenant_id: record.tenant_id,
                };
                req.extensions_mut().insert(ctx);
                return Ok(next.run(req).await);
            }
            Ok(Some(_)) => {
                return Ok(forbidden_scope());
            }
            Ok(None) => {}
            Err(e) => {
                tracing::warn!(error=%e, "api key lookup failed");
            }
        }
    }

    Ok(auth::forbidden("invalid token"))
}

async fn apply_env_token(
    auth: &GatewayAuth,
    mut req: Request<Body>,
    next: Next,
    token: String,
    binding: TokenBinding,
) -> Result<Response, std::convert::Infallible> {
    if auth.env.limit_per_minute > 0 {
        let key = common::admission::rate_limit_key(binding.tenant_id.as_deref(), &token);
        let mut guard = auth.env.rate_limits.lock().await;
        let entry = guard.entry(key).or_insert(RateWindow {
            window_start: std::time::Instant::now(),
            count: 0,
        });
        let now = std::time::Instant::now();
        if now.duration_since(entry.window_start) >= std::time::Duration::from_secs(60) {
            entry.window_start = now;
            entry.count = 0;
        }
        if entry.count >= auth.env.limit_per_minute {
            return Ok(auth::quota_denied("tenant_rps_exceeded", "rate limited"));
        }
        entry.count += 1;
    }

    let ctx = AuthContext {
        principal: token,
        role: binding.role,
        tenant_id: binding.tenant_id,
    };
    req.extensions_mut().insert(ctx);
    Ok(next.run(req).await)
}

fn forbidden_scope() -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(json!({
            "error": {
                "message": "api key scope does not allow this path",
                "code": "forbidden",
                "type": "authentication_error",
            }
        })),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{middleware, routing::get, Router};
    use std::collections::HashMap;
    use tokio::sync::Mutex;

    fn test_state_with_auth(
        env_tokens: HashMap<String, TokenBinding>,
        vllm_inference_auth: VllmInferenceAuth,
    ) -> AppState {
        let store = Arc::new(meta::MetaStoreHandle::in_memory());
        let http = reqwest::Client::builder().no_proxy().build().expect("http");
        let auth = GatewayAuth {
            env: AuthConfig {
                enabled: true,
                multi_tenant: false,
                tokens: Arc::new(env_tokens),
                rate_limits: Arc::new(Mutex::new(HashMap::new())),
                limit_per_minute: 0,
            },
            api_keys: None,
            webhooks: None,
            vllm_inference_auth,
        };
        AppState {
            _noop: Arc::new(()),
            router_base_url: String::new(),
            router: None,
            retry_max: 0,
            retry_backoff_ms: 10,
            stage_timing: false,
            queues: None,
            http: http.clone(),
            upstream: Arc::new(common::ReqwestTransport::new(http)),
            store,
            auth,
            metrics: Arc::new(crate::metrics::Metrics::default()),
            max_request_body_bytes: 1024 * 1024,
            log_path: String::new(),
            audit: None,
            bff_url: String::new(),
            tenant_admission: common::TenantAdmission::new(),
            meta_snapshot: crate::sync::GatewayMetaSnapshot::new(),
            response_state: Arc::new(crate::responses::ResponseStateStore::default()),
            member_registry: None,
            session_extract: common::SessionExtractConfig::default(),
            vllm_compat: crate::vllm_compat::VllmCompatState::default(),
        }
    }

    async fn spawn_auth_app(st: AppState) -> String {
        let app = Router::new()
            .route("/v1/models", get(|| async { StatusCode::OK }))
            .route("/sleep", axum::routing::post(|| async { StatusCode::OK }))
            .route("/pause", axum::routing::post(|| async { StatusCode::OK }))
            .route(
                "/reset_prefix_cache",
                axum::routing::post(|| async { StatusCode::OK }),
            )
            .route("/platform/v1/models", get(|| async { StatusCode::OK }))
            .layer(middleware::from_fn_with_state(
                st.clone(),
                gateway_auth_middleware,
            ))
            .with_state(st);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}")
    }

    #[test]
    fn vllm_auth_env_parser_fails_closed_on_malformed_or_empty_keys() {
        assert!(matches!(
            VllmInferenceAuth::parse_env_values(None, None),
            VllmInferenceAuth::Disabled
        ));
        assert!(matches!(
            VllmInferenceAuth::parse_env_values(Some("1"), None),
            VllmInferenceAuth::Open
        ));
        for bad in ["", "   ", ",", "k1,,k2", "[bad json", "[]", r#"[""]"#] {
            assert!(
                matches!(
                    VllmInferenceAuth::parse_env_values(Some("1"), Some(bad)),
                    VllmInferenceAuth::Misconfigured
                ),
                "expected Misconfigured for NEBULA_VLLM_API_KEYS={bad:?}"
            );
        }
        assert!(matches!(
            VllmInferenceAuth::parse_env_values(Some("1"), Some(r#"["k1","k2"]"#)),
            VllmInferenceAuth::ApiKeys(_)
        ));
    }

    #[tokio::test]
    async fn vllm_open_mode_allows_v1_inference_but_protects_mutations_and_platform() {
        let mut ops = HashMap::new();
        ops.insert(
            "ops-admin".to_owned(),
            TokenBinding {
                role: Role::Admin,
                tenant_id: None,
            },
        );
        let base = spawn_auth_app(test_state_with_auth(ops, VllmInferenceAuth::Open)).await;
        let client = reqwest::Client::builder().no_proxy().build().expect("http");

        // Inference path open without token in vLLM open mode.
        assert_eq!(
            client
                .get(format!("{base}/v1/models"))
                .send()
                .await
                .expect("v1")
                .status(),
            200
        );
        // Mutating engine control paths MUST NOT be open unauthenticated in open mode.
        for mut_path in ["/sleep", "/pause", "/reset_prefix_cache"] {
            assert_eq!(
                client
                    .post(format!("{base}{mut_path}"))
                    .send()
                    .await
                    .expect("mut unauth")
                    .status(),
                401,
                "{mut_path} must reject unauthenticated requests in Open mode"
            );
            assert_eq!(
                client
                    .post(format!("{base}{mut_path}"))
                    .bearer_auth("ops-admin")
                    .send()
                    .await
                    .expect("mut admin")
                    .status(),
                200
            );
        }
        // Control-plane path MUST remain protected (401 without token, 200 with admin token).
        assert_eq!(
            client
                .get(format!("{base}/platform/v1/models"))
                .send()
                .await
                .expect("plat unauth")
                .status(),
            401
        );
        assert_eq!(
            client
                .get(format!("{base}/platform/v1/models"))
                .bearer_auth("ops-admin")
                .send()
                .await
                .expect("plat admin")
                .status(),
            200
        );
    }

    #[tokio::test]
    async fn vllm_misconfigured_keys_fail_closed_on_inference() {
        let base = spawn_auth_app(test_state_with_auth(
            HashMap::new(),
            VllmInferenceAuth::Misconfigured,
        ))
        .await;
        let client = reqwest::Client::builder().no_proxy().build().expect("http");
        assert_eq!(
            client
                .get(format!("{base}/v1/models"))
                .send()
                .await
                .expect("misconf")
                .status(),
            403
        );
    }

    #[tokio::test]
    async fn vllm_api_key_grants_v1_only_and_is_forbidden_on_platform_control_plane() {
        let mut ops = HashMap::new();
        ops.insert(
            "ops-admin".to_owned(),
            TokenBinding {
                role: Role::Admin,
                tenant_id: None,
            },
        );
        let vllm_keys: HashSet<String> = ["vllm-secret".to_owned()].into_iter().collect();
        let base = spawn_auth_app(test_state_with_auth(
            ops,
            VllmInferenceAuth::ApiKeys(Arc::new(vllm_keys)),
        ))
        .await;
        let client = reqwest::Client::builder().no_proxy().build().expect("http");

        // Missing token on /v1/models -> 401.
        assert_eq!(
            client
                .get(format!("{base}/v1/models"))
                .send()
                .await
                .expect("unauth")
                .status(),
            401
        );
        // vLLM key works on /v1/models -> 200.
        assert_eq!(
            client
                .get(format!("{base}/v1/models"))
                .bearer_auth("vllm-secret")
                .send()
                .await
                .expect("v1 key")
                .status(),
            200
        );
        // vLLM key MUST be forbidden (403) on /platform/v1/*.
        assert_eq!(
            client
                .get(format!("{base}/platform/v1/models"))
                .bearer_auth("vllm-secret")
                .send()
                .await
                .expect("plat vllm key")
                .status(),
            403
        );
        // Control-plane admin token still works on /platform/v1/*.
        assert_eq!(
            client
                .get(format!("{base}/platform/v1/models"))
                .bearer_auth("ops-admin")
                .send()
                .await
                .expect("plat admin")
                .status(),
            200
        );
    }
}
