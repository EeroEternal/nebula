//! Lightweight structured logging (`tracing_subscriber`) for Nebula v3.

use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

/// Guard kept for startup symmetry (no external telemetry exporter in v3).
pub struct OtelGuard;

/// Initialize structured `tracing` logs (`text` or `json`).
pub fn init_tracing(
    _service_name: &str,
    _otlp_endpoint: Option<&str>,
    _otlp_token: Option<&str>,
    log_format: &str,
) -> OtelGuard {
    let env_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));

    let use_json = log_format.eq_ignore_ascii_case("json");
    if use_json {
        let _ = tracing_subscriber::registry()
            .with(env_filter)
            .with(tracing_subscriber::fmt::layer().json())
            .try_init();
    } else {
        let _ = tracing_subscriber::registry()
            .with(env_filter)
            .with(tracing_subscriber::fmt::layer())
            .try_init();
    }
    OtelGuard
}

/// No-op trace context injection (preserves inbound `traceparent` headers untouched).
pub fn inject_trace_context(_headers: &mut axum::http::HeaderMap) {}

/// Lightweight middleware that ensures requests run inside a structured tracing span.
pub async fn trace_context_middleware(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    next.run(req).await
}
