//! XEngine `/metrics` parsing shared by Node and CLI.

use crate::endpoint::EndpointStats;

fn extract_ns_metric(line: &str, namespace: &str, metric_suffix: &str) -> Option<f64> {
    let name_end = line.find(|c: char| c == '{' || c.is_whitespace())?;
    let name = &line[..name_end];
    let matched = name == metric_suffix
        || name == format!("{namespace}:{metric_suffix}")
        || name == format!("{namespace}_{metric_suffix}");
    if !matched {
        return None;
    }
    let value_str = line.rsplit_once(|c: char| c.is_whitespace())?.1;
    value_str.parse::<f64>().ok()
}

fn extract_ns_labeled_metric(
    line: &str,
    namespace: &str,
    metric_suffix: &str,
    label_kv: &str,
) -> Option<f64> {
    let brace_start = line.find('{')?;
    let brace_end = line[brace_start..].find('}')? + brace_start;
    let labels = &line[brace_start + 1..brace_end];
    if !labels.split(',').any(|part| part.trim() == label_kv) {
        return None;
    }
    extract_ns_metric(line, namespace, metric_suffix)
}

/// Parse XEngine `/metrics` into `EndpointStats`.
pub fn parse_xengine_metrics_text(
    text: &str,
    model_uid: &str,
    replica_id: u32,
    last_updated_ms: u64,
) -> EndpointStats {
    let mut waiting_requests: Option<u64> = None;
    let mut running_requests: Option<u64> = None;
    let mut kv_cache_usage: Option<f64> = None;
    let mut prefix_cache_hit_rate: Option<f64> = None;

    for line in text.lines() {
        if line.starts_with('#') {
            continue;
        }
        if let Some(val) = extract_ns_metric(line, "xengine", "num_requests_waiting") {
            waiting_requests = Some(val as u64);
        } else if let Some(val) = extract_ns_metric(line, "xengine", "num_requests_running") {
            running_requests = Some(val as u64);
        } else if let Some(val) = extract_ns_metric(line, "xengine", "kv_cache_usage_perc") {
            kv_cache_usage = Some(val);
        } else if let Some(val) = extract_ns_metric(line, "xengine", "prefix_cache_hit_rate") {
            prefix_cache_hit_rate = Some(val);
        }
    }

    let diag = parse_engine_scrape_diagnostics(Some("xengine"), text);
    if prefix_cache_hit_rate.is_none() {
        if let (Some(hits), Some(queries)) = (
            diag.prefix_cache_hits_total,
            diag.prefix_cache_queries_total,
        ) {
            if queries > 0.0 {
                prefix_cache_hit_rate = Some(hits / queries);
            }
        }
    }

    EndpointStats {
        model_uid: model_uid.to_string(),
        replica_id,
        last_updated_ms,
        pending_requests: waiting_requests.unwrap_or(0) + running_requests.unwrap_or(0),
        waiting_requests,
        running_requests,
        prefix_cache_hit_rate,
        prompt_cache_hit_rate: None,
        kv_cache_usage,
        prefix_cache_queries_total: diag.prefix_cache_queries_total,
        prefix_cache_hits_total: diag.prefix_cache_hits_total,
        num_preemptions_total: diag.num_preemptions_total.map(|v| v as u64),
    }
}

pub fn parse_engine_metrics(
    _engine_type: Option<&str>,
    text: &str,
    model_uid: &str,
    replica_id: u32,
    last_updated_ms: u64,
) -> EndpointStats {
    parse_xengine_metrics_text(text, model_uid, replica_id, last_updated_ms)
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct EngineScrapeDiagnostics {
    pub prefix_cache_queries_total: Option<f64>,
    pub prefix_cache_hits_total: Option<f64>,
    pub spec_decode_mean_acceptance_length: Option<f64>,
    pub num_preemptions_total: Option<f64>,
    pub kv_ledger_quarantined_pages: Option<u64>,
    pub kv_ledger_draining_pages: Option<u64>,
}

pub fn parse_engine_scrape_diagnostics(
    _engine_type: Option<&str>,
    text: &str,
) -> EngineScrapeDiagnostics {
    let ns = "xengine";
    let mut queries: Option<f64> = None;
    let mut hits: Option<f64> = None;
    let mut mean_tau: Option<f64> = None;
    let mut accepted_tokens: Option<f64> = None;
    let mut draft_rounds: Option<f64> = None;
    let mut preemptions: Option<f64> = None;
    let mut quarantined_pages: Option<u64> = None;
    let mut draining_pages: Option<u64> = None;

    for line in text.lines() {
        if line.starts_with('#') {
            continue;
        }
        if let Some(v) = extract_ns_metric(line, ns, "prefix_cache_queries_total") {
            queries = Some(v);
        } else if let Some(v) = extract_ns_metric(line, ns, "prefix_cache_hits_total") {
            hits = Some(v);
        } else if let Some(v) = extract_ns_metric(line, ns, "spec_decode_mean_acceptance_length")
            .or_else(|| extract_ns_metric(line, ns, "spec_accept_length"))
        {
            mean_tau = Some(v);
        } else if let Some(v) = extract_ns_metric(line, ns, "spec_decode_num_accepted_tokens_total")
        {
            accepted_tokens = Some(v);
        } else if let Some(v) = extract_ns_metric(line, ns, "spec_decode_num_drafts_total")
            .or_else(|| extract_ns_metric(line, ns, "spec_decode_draft_rounds_total"))
        {
            draft_rounds = Some(v);
        } else if let Some(v) = extract_ns_metric(line, ns, "num_preemptions_total")
            .or_else(|| extract_ns_metric(line, ns, "num_retractions_total"))
        {
            preemptions = Some(v);
        } else if let Some(v) =
            extract_ns_labeled_metric(line, ns, "kv_ledger_pages", "state=\"quarantined\"")
        {
            quarantined_pages = Some(v.max(0.0) as u64);
        } else if let Some(v) =
            extract_ns_labeled_metric(line, ns, "kv_ledger_pages", "state=\"draining\"")
        {
            draining_pages = Some(v.max(0.0) as u64);
        }
    }

    if mean_tau.is_none() {
        if let (Some(acc), Some(rounds)) = (accepted_tokens, draft_rounds) {
            if rounds > 0.0 {
                mean_tau = Some(1.0 + (acc / rounds));
            }
        }
    }

    EngineScrapeDiagnostics {
        prefix_cache_queries_total: queries,
        prefix_cache_hits_total: hits,
        spec_decode_mean_acceptance_length: mean_tau,
        num_preemptions_total: preemptions,
        kv_ledger_quarantined_pages: quarantined_pages,
        kv_ledger_draining_pages: draining_pages,
    }
}

pub fn diagnose_hybrid_prefix_cache(
    model_uid: &str,
    replica_id: u32,
    prefix_caching_expected: bool,
    active_traffic: bool,
    prefix_cache_hit_rate: Option<f64>,
    prefix_cache_queries_total: Option<f64>,
    ts_ms: u64,
) -> Option<crate::slo::DiagnosticEvent> {
    if !prefix_caching_expected || !active_traffic {
        return None;
    }
    let silently_disabled = match prefix_cache_queries_total {
        Some(q) => q <= 0.0 && prefix_cache_hit_rate.is_none(),
        None => false,
    };
    if !silently_disabled {
        return None;
    }
    Some(crate::slo::DiagnosticEvent {
        ts_ms,
        kind: "scrape".into(),
        summary: format!(
            "replica {replica_id} has prefix_cache_queries=0 under active load: set enable_prefix_caching=true"
        ),
        model_uid: Some(model_uid.to_string()),
        node_id: None,
        data_source: Some("engine".into()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_xengine_metrics() {
        let text = "\
xengine:num_requests_waiting 2\n\
xengine:num_requests_running 3\n\
xengine:kv_cache_usage_perc 0.42\n\
xengine:prefix_cache_hits_total 80\n\
xengine:prefix_cache_queries_total 100\n\
xengine:spec_decode_mean_acceptance_length 3.5\n\
xengine:kv_ledger_pages{state=\"quarantined\"} 4\n";
        let s = parse_xengine_metrics_text(text, "dsv41", 0, 123);
        assert_eq!(s.pending_requests, 5);
        assert_eq!(s.kv_cache_usage, Some(0.42));
        assert_eq!(s.prefix_cache_hit_rate, Some(0.8));

        let d = parse_engine_scrape_diagnostics(Some("xengine"), text);
        assert_eq!(d.spec_decode_mean_acceptance_length, Some(3.5));
        assert_eq!(d.kv_ledger_quarantined_pages, Some(4));
    }
}
