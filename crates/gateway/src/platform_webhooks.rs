//! Operation webhook subscriptions and delivery backed by MetaStore (zero PostgreSQL).

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use control::{get_operation, Operation, OperationStatus};
use hmac::{Hmac, Mac};
use meta::{MetaStore, MetaStoreHandle};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use uuid::Uuid;

type HmacSha256 = Hmac<Sha256>;

const WEBHOOK_PREFIX: &str = "/platform/webhooks/";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebhookSubscription {
    pub id: String,
    pub name: String,
    pub url: String,
    pub principal: String,
    pub created_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredWebhook {
    pub id: String,
    pub name: String,
    pub url: String,
    pub secret: String,
    pub principal: String,
    pub created_at_ms: i64,
}

#[derive(Debug, Deserialize)]
pub struct CreateWebhookRequest {
    pub name: String,
    pub url: String,
    pub secret: String,
}

#[derive(Clone)]
pub struct WebhookStore {
    meta: Arc<MetaStoreHandle>,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

impl WebhookStore {
    pub fn new(meta: Arc<MetaStoreHandle>) -> Self {
        Self { meta }
    }

    fn validate_url(url: &str) -> Result<(), String> {
        if !url.starts_with("https://") {
            return Err("webhook url must use https://".to_string());
        }
        Ok(())
    }

    pub async fn create(
        &self,
        principal: &str,
        req: CreateWebhookRequest,
    ) -> Result<WebhookSubscription, String> {
        Self::validate_url(&req.url)?;
        if req.secret.len() < 16 {
            return Err("secret must be at least 16 characters".to_string());
        }
        let id = Uuid::new_v4().to_string();
        let created_at_ms = now_ms();
        let stored = StoredWebhook {
            id: id.clone(),
            name: req.name.clone(),
            url: req.url.clone(),
            secret: req.secret,
            principal: principal.to_string(),
            created_at_ms,
        };
        let bytes = serde_json::to_vec(&stored).map_err(|e| e.to_string())?;
        self.meta
            .put(&format!("{WEBHOOK_PREFIX}{id}"), bytes, None)
            .await
            .map_err(|e| e.to_string())?;

        Ok(WebhookSubscription {
            id,
            name: req.name,
            url: req.url,
            principal: principal.to_string(),
            created_at_ms,
        })
    }

    pub async fn list(&self, principal: &str) -> anyhow::Result<Vec<WebhookSubscription>> {
        let items = self.meta.list_prefix(WEBHOOK_PREFIX).await?;
        let mut out: Vec<WebhookSubscription> = items
            .into_iter()
            .filter_map(|(_, bytes, _)| serde_json::from_slice::<StoredWebhook>(&bytes).ok())
            .filter(|w| w.principal == principal)
            .map(|w| WebhookSubscription {
                id: w.id,
                name: w.name,
                url: w.url,
                principal: w.principal,
                created_at_ms: w.created_at_ms,
            })
            .collect();
        out.sort_by(|a, b| b.created_at_ms.cmp(&a.created_at_ms));
        Ok(out)
    }

    pub async fn revoke(&self, principal: &str, id: &str) -> anyhow::Result<bool> {
        let key = format!("{WEBHOOK_PREFIX}{id}");
        let Some((bytes, _)) = self.meta.get(&key).await? else {
            return Ok(false);
        };
        let stored: StoredWebhook = serde_json::from_slice(&bytes)?;
        if stored.principal != principal {
            return Ok(false);
        }
        self.meta.delete(&key).await?;
        Ok(true)
    }

    async fn list_delivery_targets(
        &self,
        principal: &str,
    ) -> anyhow::Result<Vec<(String, String)>> {
        let items = self.meta.list_prefix(WEBHOOK_PREFIX).await?;
        Ok(items
            .into_iter()
            .filter_map(|(_, bytes, _)| serde_json::from_slice::<StoredWebhook>(&bytes).ok())
            .filter(|w| w.principal == principal)
            .map(|w| (w.url, w.secret))
            .collect())
    }
}

fn sign_payload(secret: &str, body: &str) -> String {
    let mut mac =
        HmacSha256::new_from_slice(secret.as_bytes()).expect("HMAC accepts any key length");
    mac.update(body.as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

async fn post_webhook(http: &Client, url: &str, secret: Option<&str>, op: &Operation) {
    let body = match serde_json::to_string(op) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(error=%e, "webhook serialize failed");
            return;
        }
    };
    let mut req = http
        .post(url)
        .header("Content-Type", "application/json")
        .header("X-Nebula-Event", "operation.updated");
    if let Some(secret) = secret {
        req = req.header(
            "X-Nebula-Signature",
            format!("sha256={}", sign_payload(secret, &body)),
        );
    }
    match req.body(body).send().await {
        Ok(resp) if resp.status().is_success() => {
            tracing::debug!(url=%url, operation_id=%op.operation_id, "webhook delivered");
        }
        Ok(resp) => {
            tracing::warn!(
                url=%url,
                operation_id=%op.operation_id,
                status=%resp.status(),
                "webhook delivery non-success"
            );
        }
        Err(e) => {
            tracing::warn!(url=%url, operation_id=%op.operation_id, error=%e, "webhook delivery failed");
        }
    }
}

async fn deliver_operation_event(
    http: &Client,
    webhook_store: Option<&WebhookStore>,
    principal: &str,
    callback_url: Option<&str>,
    op: &Operation,
) {
    if let Some(url) = callback_url {
        post_webhook(http, url, None, op).await;
    }
    if let Some(store) = webhook_store {
        match store.list_delivery_targets(principal).await {
            Ok(targets) => {
                for (url, secret) in targets {
                    post_webhook(http, &url, Some(&secret), op).await;
                }
            }
            Err(e) => tracing::warn!(error=%e, "webhook subscription lookup failed"),
        }
    }
}

/// Poll operation status and deliver webhooks on transitions until terminal.
pub fn spawn_operation_webhooks(
    http: Client,
    store: Arc<MetaStoreHandle>,
    webhook_store: Option<Arc<WebhookStore>>,
    principal: String,
    operation_id: String,
    callback_url: Option<String>,
) {
    tokio::spawn(async move {
        let mut last_status: Option<OperationStatus> = None;
        loop {
            match get_operation(&*store, &operation_id).await {
                Ok(op) => {
                    if last_status != Some(op.status) {
                        deliver_operation_event(
                            &http,
                            webhook_store.as_deref(),
                            &principal,
                            callback_url.as_deref().or(op.callback_url.as_deref()),
                            &op,
                        )
                        .await;
                        last_status = Some(op.status);
                    }
                    if matches!(
                        op.status,
                        OperationStatus::Succeeded | OperationStatus::Failed
                    ) {
                        break;
                    }
                }
                Err(e) => {
                    tracing::debug!(operation_id=%operation_id, error=%e, "webhook watcher stopped");
                    break;
                }
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    });
}

use crate::auth::{require_role, AuthContext, Role};
use crate::control::control_error;
use crate::state::AppState;
use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Extension, Json,
};
use serde_json::json;

pub async fn platform_list_webhooks(
    State(st): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
) -> impl IntoResponse {
    if let Some(resp) = require_role(&st.metrics, &ctx, Role::Viewer) {
        return resp;
    }
    let Some(store) = &st.auth.webhooks else {
        return service_unavailable();
    };
    match store.list(&ctx.principal).await {
        Ok(items) => (StatusCode::OK, Json(json!({ "webhooks": items }))).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": { "message": e.to_string() } })),
        )
            .into_response(),
    }
}

pub async fn platform_create_webhook(
    State(st): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Json(req): Json<CreateWebhookRequest>,
) -> impl IntoResponse {
    if let Some(resp) = require_role(&st.metrics, &ctx, Role::Operator) {
        return resp;
    }
    let Some(store) = &st.auth.webhooks else {
        return service_unavailable();
    };
    match store.create(&ctx.principal, req).await {
        Ok(sub) => (StatusCode::CREATED, Json(sub)).into_response(),
        Err(e) => control_error(control::ServiceError::BadRequest(e)),
    }
}

pub async fn platform_delete_webhook(
    State(st): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(webhook_id): Path<String>,
) -> impl IntoResponse {
    if let Some(resp) = require_role(&st.metrics, &ctx, Role::Operator) {
        return resp;
    }
    let Some(store) = &st.auth.webhooks else {
        return service_unavailable();
    };
    match store.revoke(&ctx.principal, &webhook_id).await {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => control_error(control::ServiceError::NotFound(format!(
            "webhook '{webhook_id}' not found"
        ))),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": { "message": e.to_string() } })),
        )
            .into_response(),
    }
}

fn service_unavailable() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({
            "error": {
                "message": "webhook store unavailable",
                "code": "service_unavailable",
                "type": "configuration_error",
            }
        })),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sign_payload_is_deterministic() {
        let a = sign_payload("secret-key-12345678", r#"{"operation_id":"op_1"}"#);
        let b = sign_payload("secret-key-12345678", r#"{"operation_id":"op_1"}"#);
        assert_eq!(a, b);
        assert!(!a.is_empty());
    }
}
