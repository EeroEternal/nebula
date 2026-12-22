use std::sync::Arc;

use common::auth::AuthConfig;
use common::{SessionExtractConfig, UpstreamTransport};

use crate::metrics::Metrics;

#[derive(Clone)]
pub struct AppState {
    pub model_uid: String,
    pub router: Arc<crate::Router>,
    pub upstream: Arc<dyn UpstreamTransport>,
    pub metrics: Arc<Metrics>,
    pub max_request_body_bytes: usize,
    pub retry_max: u32,
    pub retry_backoff_ms: u64,
    pub auth: AuthConfig,
    pub session_extract: SessionExtractConfig,
}

impl AsRef<AuthConfig> for AppState {
    fn as_ref(&self) -> &AuthConfig {
        &self.auth
    }
}
