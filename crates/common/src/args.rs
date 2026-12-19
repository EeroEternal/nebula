use clap::Args;

#[derive(Debug, Args, Clone)]
pub struct CommonArgs {
    /// MetaStore endpoint(s) for cluster coordination.
    /// Supports URI schemes: `nebula://host:2380`, `local:///path/to/data`, `memory://`.
    /// Comma-separated lists are supported for HA.
    #[arg(
        long = "meta-endpoint",
        env = "NEBULA_META_ENDPOINT",
        default_value = "nebula://127.0.0.1:2380"
    )]
    pub meta_endpoint: String,

    /// OTLP/xtrace endpoint for exporting traces/metrics (e.g. "http://127.0.0.1:8742").
    #[arg(long = "xtrace-url", env = "OBSERVE_URL")]
    pub xtrace_url: Option<String>,

    /// Bearer token for xtrace authentication.
    #[arg(long = "xtrace-token", env = "OBSERVE_TOKEN")]
    pub xtrace_token: Option<String>,

    /// Log output format: "text" (human-readable) or "json" (structured).
    #[arg(long = "log-format", env = "NEBULA_LOG_FORMAT", default_value = "text")]
    pub log_format: String,
}

impl CommonArgs {
    /// Parse `NEBULA_META_ENDPOINT` into one or more client URLs.
    pub fn meta_endpoints(&self) -> Vec<String> {
        parse_meta_endpoints(&self.meta_endpoint)
    }
}

/// Split a comma-separated MetaStore endpoint list.
pub fn parse_meta_endpoints(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_single_and_multi_endpoints() {
        assert_eq!(
            parse_meta_endpoints("nebula://127.0.0.1:2380"),
            vec!["nebula://127.0.0.1:2380".to_string()]
        );
        assert_eq!(
            parse_meta_endpoints("nebula://e1:2380, nebula://e2:2380 ,nebula://e3:2380"),
            vec![
                "nebula://e1:2380".to_string(),
                "nebula://e2:2380".to_string(),
                "nebula://e3:2380".to_string()
            ]
        );
        assert!(parse_meta_endpoints(" , , ").is_empty());
    }
}
