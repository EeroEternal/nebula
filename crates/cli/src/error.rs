use serde::Serialize;

use crate::args::OutputFormat;

/// Semantic exit codes for scripts and AI Agents:
/// - `0`: Success (and converged when `--wait` is set)
/// - `1`: General / transport / HTTP API error
/// - `2`: Health doctor `FAIL` or SLO breach
/// - `3`: Resource not found
/// - `4`: Optimistic concurrency (CAS) conflict or precondition failure
/// - `5`: `--wait` convergence timeout
pub const EXIT_ERROR: i32 = 1;
pub const EXIT_UNHEALTHY: i32 = 2;
pub const EXIT_NOT_FOUND: i32 = 3;
pub const EXIT_CONFLICT: i32 = 4;
pub const EXIT_TIMEOUT: i32 = 5;

#[derive(Debug, Serialize)]
pub struct StructuredError {
    pub code: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub http_status: Option<u16>,
    pub message: String,
    pub retryable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

#[derive(Debug)]
pub struct CliError {
    pub exit_code: i32,
    pub inner: StructuredError,
}

impl CliError {
    pub fn general(message: impl Into<String>) -> Self {
        Self {
            exit_code: EXIT_ERROR,
            inner: StructuredError {
                code: "ERROR".into(),
                http_status: None,
                message: message.into(),
                retryable: false,
                hint: None,
            },
        }
    }

    pub fn not_found(message: impl Into<String>, hint: Option<String>) -> Self {
        Self {
            exit_code: EXIT_NOT_FOUND,
            inner: StructuredError {
                code: "NOT_FOUND".into(),
                http_status: Some(404),
                message: message.into(),
                retryable: false,
                hint,
            },
        }
    }

    pub fn conflict(message: impl Into<String>, hint: Option<String>) -> Self {
        Self {
            exit_code: EXIT_CONFLICT,
            inner: StructuredError {
                code: "CONFLICT".into(),
                http_status: Some(409),
                message: message.into(),
                retryable: true,
                hint,
            },
        }
    }

    pub fn timeout(message: impl Into<String>, hint: Option<String>) -> Self {
        Self {
            exit_code: EXIT_TIMEOUT,
            inner: StructuredError {
                code: "TIMEOUT".into(),
                http_status: None,
                message: message.into(),
                retryable: true,
                hint,
            },
        }
    }

    pub fn unhealthy(message: impl Into<String>, hint: Option<String>) -> Self {
        Self {
            exit_code: EXIT_UNHEALTHY,
            inner: StructuredError {
                code: "UNHEALTHY".into(),
                http_status: None,
                message: message.into(),
                retryable: false,
                hint,
            },
        }
    }

    pub fn http(status: u16, body: impl Into<String>) -> Self {
        let body = body.into();
        let (exit_code, code, retryable) = match status {
            404 => (EXIT_NOT_FOUND, "NOT_FOUND".to_string(), false),
            409 | 412 => (EXIT_CONFLICT, "CONFLICT".to_string(), true),
            408 | 429 | 500..=599 => (EXIT_ERROR, format!("HTTP_{status}"), true),
            _ => (EXIT_ERROR, format!("HTTP_{status}"), false),
        };
        Self {
            exit_code,
            inner: StructuredError {
                code,
                http_status: Some(status),
                message: if body.trim().is_empty() {
                    format!("HTTP {status}")
                } else {
                    body
                },
                retryable,
                hint: None,
            },
        }
    }

    pub fn emit_and_exit(&self, output: OutputFormat) -> ! {
        if output == OutputFormat::Json {
            let envelope = serde_json::json!({
                "ok": false,
                "error": self.inner,
            });
            eprintln!(
                "{}",
                serde_json::to_string_pretty(&envelope)
                    .unwrap_or_else(|_| self.inner.message.clone())
            );
        } else {
            eprintln!("✗ [{}] {}", self.inner.code, self.inner.message);
            if let Some(h) = &self.inner.hint {
                eprintln!("  hint: {h}");
            }
        }
        std::process::exit(self.exit_code);
    }
}

impl From<anyhow::Error> for CliError {
    fn from(e: anyhow::Error) -> Self {
        Self::general(e.to_string())
    }
}

impl From<reqwest::Error> for CliError {
    fn from(e: reqwest::Error) -> Self {
        Self {
            exit_code: EXIT_ERROR,
            inner: StructuredError {
                code: if e.is_timeout() {
                    "HTTP_TIMEOUT".into()
                } else {
                    "TRANSPORT_ERROR".into()
                },
                http_status: e.status().map(|s| s.as_u16()),
                message: e.to_string(),
                retryable: e.is_timeout() || e.is_connect(),
                hint: Some(
                    "Check target URL and service health with `nebula observe doctor`.".into(),
                ),
            },
        }
    }
}

impl From<serde_json::Error> for CliError {
    fn from(e: serde_json::Error) -> Self {
        Self::general(format!("JSON error: {e}"))
    }
}

impl From<std::io::Error> for CliError {
    fn from(e: std::io::Error) -> Self {
        Self::general(format!("I/O error: {e}"))
    }
}

pub type CliResult<T = ()> = Result<T, CliError>;

/// Check an HTTP response and convert non-2xx into a structured `CliError`.
pub async fn ensure_success(resp: reqwest::Response) -> CliResult<reqwest::Response> {
    if resp.status().is_success() {
        return Ok(resp);
    }
    let status = resp.status().as_u16();
    let body = resp.text().await.unwrap_or_default();
    Err(CliError::http(status, body))
}
