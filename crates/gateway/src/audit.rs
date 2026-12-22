use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use axum::{body::Body, extract::State, http::Request, middleware::Next, response::Response};
use chrono::Utc;
use serde::Deserialize;
use uuid::Uuid;

use crate::auth::AuthContext;
use crate::state::AppState;

const MAX_AUDIT_ENTRIES: usize = 2048;

/// A single audit log entry capturing who/when/what/result.
#[derive(Debug, Clone, serde::Serialize)]
pub struct AuditEntry {
    pub id: String,
    pub timestamp: chrono::DateTime<Utc>,
    pub principal: String,
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tenant_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deny_code: Option<String>,
    pub method: String,
    pub path: String,
    pub status: u16,
    pub latency_ms: u64,
}

/// Self-contained in-memory ring-buffer audit store (zero external dependency).
#[derive(Default)]
pub struct AuditWriter {
    entries: Mutex<VecDeque<AuditEntry>>,
}

impl AuditWriter {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            entries: Mutex::new(VecDeque::with_capacity(256)),
        })
    }

    pub fn send(&self, entry: AuditEntry) {
        let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() >= MAX_AUDIT_ENTRIES {
            guard.pop_front();
        }
        guard.push_back(entry);
    }

    pub fn query(&self, query: &AuditLogQuery) -> Vec<AuditEntry> {
        let limit = query.limit.unwrap_or(50).clamp(1, 200) as usize;
        let page = query.page.unwrap_or(1).max(1) as usize;
        let skip = (page - 1).saturating_mul(limit);
        let guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .iter()
            .rev()
            .filter(|e| {
                if let Some(ref uid) = query.user_id {
                    if &e.principal != uid {
                        return false;
                    }
                }
                true
            })
            .skip(skip)
            .take(limit)
            .cloned()
            .collect()
    }
}

/// Axum middleware that records audit log entries after each request.
pub async fn audit_middleware(
    State(st): State<AppState>,
    req: Request<Body>,
    next: Next,
) -> Response {
    let method = req.method().to_string();
    let path = req.uri().path().to_string();
    let ctx = req.extensions().get::<AuthContext>().cloned();

    let start = Instant::now();
    let resp = next.run(req).await;
    let elapsed = start.elapsed();

    if let Some(writer) = &st.audit {
        let (principal, role, tenant_id) = match ctx {
            Some(c) => {
                let role_str = match c.role {
                    crate::auth::Role::Admin => "admin",
                    crate::auth::Role::Operator => "operator",
                    crate::auth::Role::Viewer => "viewer",
                };
                (c.principal, role_str.to_string(), c.tenant_id)
            }
            None => ("anonymous".to_string(), "none".to_string(), None),
        };

        let deny_code = resp
            .headers()
            .get("x-nebula-deny-code")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());

        writer.send(AuditEntry {
            id: Uuid::new_v4().to_string(),
            timestamp: Utc::now(),
            principal,
            role,
            tenant_id,
            deny_code,
            method,
            path,
            status: resp.status().as_u16(),
            latency_ms: elapsed.as_millis() as u64,
        });
    }

    resp
}

/// Query parameters for `GET /platform/v1/audit-logs`.
#[derive(Debug, Deserialize)]
pub struct AuditLogQuery {
    pub page: Option<i64>,
    pub limit: Option<i64>,
    pub user_id: Option<String>,
    #[allow(dead_code)]
    pub from: Option<String>,
    #[allow(dead_code)]
    pub to: Option<String>,
}

pub async fn fetch_audit_logs(
    st: &AppState,
    query: &AuditLogQuery,
) -> Result<serde_json::Value, Response> {
    let data = st
        .audit
        .as_ref()
        .map(|w| w.query(query))
        .unwrap_or_default();
    Ok(serde_json::json!({
        "data": data,
        "meta": {
            "total": data.len(),
            "page": query.page.unwrap_or(1).max(1),
            "limit": query.limit.unwrap_or(50).clamp(1, 200),
        }
    }))
}
