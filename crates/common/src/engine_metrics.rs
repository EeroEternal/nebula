//! XEngine `/metrics` parsing shared by Node and CLI.

use crate::endpoint::{EndpointStats, LoadObservation, WorkloadSnapshot};

fn metric_name_matches(name: &str, namespace: &str, metric_suffix: &str) -> bool {
    name == metric_suffix
        || name == format!("{namespace}:{metric_suffix}")
        || name == format!("{namespace}_{metric_suffix}")
}

fn extract_ns_metric(line: &str, namespace: &str, metric_suffix: &str) -> Option<f64> {
    let name_end = line.find(|c: char| c == '{' || c.is_whitespace())?;
    let name = &line[..name_end];
    if !metric_name_matches(name, namespace, metric_suffix) {
        return None;
    }
    let value_str = line.rsplit_once(|c: char| c.is_whitespace())?.1;
    let val = value_str.parse::<f64>().ok()?;
    val.is_finite().then_some(val)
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

/// Maximum accepted length for a canonical `render_fingerprint` (`rf1:...`) value.
pub const MAX_RENDER_FINGERPRINT_LEN: usize = 256;

/// Validate a canonical XEngine render fingerprint (`rf1:...`) string.
///
/// Accepts 1..=256 ASCII printable characters from `[A-Za-z0-9:_\-./;=]`, matching
/// XEngine's format `rf1:<64-hex>:xengine-rs/1.7.7;renderer=qwen4;tokenizer=tokenizers/0.21`,
/// while rejecting empty strings, control characters, quotes, whitespace, or oversized values.
pub fn is_valid_render_fingerprint(fp: &str) -> bool {
    !fp.is_empty()
        && fp.len() <= MAX_RENDER_FINGERPRINT_LEN
        && fp.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b':' | b'_' | b'-' | b'.' | b'/' | b';' | b'=')
        })
}

fn extract_label_value(labels: &str, key: &str) -> Option<String> {
    let mut rest = labels.trim();
    while !rest.is_empty() {
        let (k, after_eq) = rest.split_once('=')?;
        let k = k.trim();
        let after_eq = after_eq.trim_start();
        let (val, next_rest) = if let Some(quoted) = after_eq.strip_prefix('"') {
            let bytes = quoted.as_bytes();
            let mut end = None;
            let mut escaped = false;
            for (i, &b) in bytes.iter().enumerate() {
                if escaped {
                    escaped = false;
                    continue;
                }
                if b == b'\\' {
                    escaped = true;
                    continue;
                }
                if b == b'"' {
                    end = Some(i);
                    break;
                }
            }
            let end_idx = end?;
            let raw = &quoted[..end_idx];
            let rem = quoted[end_idx + 1..].trim_start();
            let rem = rem.strip_prefix(',').unwrap_or(rem).trim_start();
            (raw, rem)
        } else {
            match after_eq.split_once(',') {
                Some((v, rem)) => (v.trim(), rem.trim_start()),
                None => (after_eq.trim(), ""),
            }
        };
        if k == key && !val.is_empty() {
            return Some(val.to_string());
        }
        rest = next_rest;
    }
    None
}

fn extract_render_fingerprint(line: &str, namespace: &str) -> Option<String> {
    let name_end = line.find(|c: char| c == '{' || c.is_whitespace())?;
    let name = &line[..name_end];
    let matches_fp_metric = metric_name_matches(name, namespace, "render_fingerprint")
        || metric_name_matches(name, namespace, "render_fingerprint_info")
        || metric_name_matches(name, namespace, "engine_info")
        || metric_name_matches(name, namespace, "model_info");
    if !matches_fp_metric {
        return None;
    }
    // Standard Prometheus info gauge carries sample value >= 1 (or > 0).
    if let Some((_, val_str)) = line.rsplit_once(|c: char| c.is_whitespace()) {
        if let Ok(v) = val_str.parse::<f64>() {
            if !v.is_finite() || v <= 0.0 {
                return None;
            }
        }
    }
    let brace_start = line.find('{')?;
    let brace_end = line[brace_start..].find('}')? + brace_start;
    let labels = &line[brace_start + 1..brace_end];
    for key in ["render_fingerprint", "fingerprint", "rf1", "rf", "value"] {
        if let Some(val) = extract_label_value(labels, key) {
            if is_valid_render_fingerprint(&val) {
                return Some(val);
            }
            return None;
        }
    }
    None
}

#[inline]
fn f64_to_u64_clamped(val: f64) -> u64 {
    val.max(0.0) as u64
}

/// Parse XEngine `/metrics` into `EndpointStats`.
///
/// Explicitly distinguishes:
/// - Both `num_requests_waiting` and `num_requests_running` present (including `0`/`0`)
///   => `LoadObservation::Fresh` with `pending_requests = Some(w + r)`.
/// - Only one of the two present
///   => `LoadObservation::Partial` with `pending_requests = Some(v)`.
/// - Neither present
///   => `LoadObservation::Unknown` with `pending_requests = None` (never fabricated as `0`).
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
    let mut workload = WorkloadSnapshot::default();

    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(val) = extract_ns_metric(line, "xengine", "num_requests_waiting") {
            waiting_requests = Some(f64_to_u64_clamped(val));
        } else if let Some(val) = extract_ns_metric(line, "xengine", "num_requests_running") {
            running_requests = Some(f64_to_u64_clamped(val));
        } else if let Some(val) = extract_ns_metric(line, "xengine", "kv_cache_usage_perc") {
            kv_cache_usage = Some(val);
        } else if let Some(val) = extract_ns_metric(line, "xengine", "prefix_cache_hit_rate") {
            prefix_cache_hit_rate = Some(val);
        } else if let Some(val) = extract_ns_metric(line, "xengine", "queued_prefill_tokens") {
            workload.queued_prefill_tokens = Some(f64_to_u64_clamped(val));
        } else if let Some(val) = extract_ns_metric(line, "xengine", "queued_decode_kv_tokens") {
            workload.queued_decode_kv_tokens = Some(f64_to_u64_clamped(val));
        } else if let Some(val) = extract_ns_metric(line, "xengine", "scheduled_decode_kv_tokens") {
            workload.scheduled_decode_kv_tokens = Some(f64_to_u64_clamped(val));
        } else if let Some(val) = extract_ns_metric(line, "xengine", "engine_idle") {
            workload.engine_idle = Some(val > 0.5);
        } else if let Some(val) = extract_ns_metric(line, "xengine", "engine_busy_seconds_total") {
            if val >= 0.0 {
                workload.engine_busy_seconds_total = Some(val);
            }
        } else if let Some(val) = extract_ns_metric(line, "xengine", "engine_idle_seconds_total") {
            if val >= 0.0 {
                workload.engine_idle_seconds_total = Some(val);
            }
        } else if let Some(val) =
            extract_ns_metric(line, "xengine", "engine_draining_seconds_total")
        {
            if val >= 0.0 {
                workload.engine_draining_seconds_total = Some(val);
            }
        } else if let Some(val) = extract_ns_metric(line, "xengine", "triton_recompilations")
            .or_else(|| extract_ns_metric(line, "xengine", "triton_recompilations_total"))
        {
            workload.triton_recompilations = Some(f64_to_u64_clamped(val));
        } else if let Some(val) = extract_ns_metric(line, "xengine", "kv_pages_capacity") {
            workload.kv_pages_capacity = Some(f64_to_u64_clamped(val));
        } else if let Some(val) = extract_ns_metric(line, "xengine", "kv_pages_free") {
            workload.kv_pages_free = Some(f64_to_u64_clamped(val));
        } else if let Some(val) = extract_ns_metric(line, "xengine", "kv_pages_evictable") {
            workload.kv_pages_evictable = Some(f64_to_u64_clamped(val));
        } else if let Some(val) = extract_ns_metric(line, "xengine", "kv_pages_reserved") {
            workload.kv_pages_reserved = Some(f64_to_u64_clamped(val));
        } else if let Some(val) = extract_ns_metric(line, "xengine", "kv_loading_area_pages") {
            workload.kv_loading_area_pages = Some(f64_to_u64_clamped(val));
        } else if let Some(val) = extract_ns_metric(line, "xengine", "kv_allocatable_tokens") {
            workload.kv_allocatable_tokens = Some(f64_to_u64_clamped(val));
        } else if let Some(val) = extract_ns_metric(line, "xengine", "swa_pages_capacity") {
            workload.swa_pages_capacity = Some(f64_to_u64_clamped(val));
        } else if let Some(val) = extract_ns_metric(line, "xengine", "sequence_slots_capacity") {
            workload.sequence_slots_capacity = Some(f64_to_u64_clamped(val));
        } else if let Some(val) = extract_ns_metric(line, "xengine", "sequence_slots_free") {
            workload.sequence_slots_free = Some(f64_to_u64_clamped(val));
        } else if let Some(val) = extract_ns_metric(line, "xengine", "dram_kv_blocks_capacity") {
            workload.dram_kv_blocks_capacity = Some(f64_to_u64_clamped(val));
        } else if let Some(val) = extract_ns_metric(line, "xengine", "dram_kv_blocks_free") {
            workload.dram_kv_blocks_free = Some(f64_to_u64_clamped(val));
        } else if let Some(val) = extract_ns_metric(line, "xengine", "dram_kv_blocks_occupied") {
            workload.dram_kv_blocks_occupied = Some(f64_to_u64_clamped(val));
        } else if let Some(val) = extract_ns_metric(line, "xengine", "kv_restore_errors_total") {
            let add = f64_to_u64_clamped(val);
            workload.kv_restore_errors_total = Some(
                workload
                    .kv_restore_errors_total
                    .unwrap_or(0)
                    .saturating_add(add),
            );
        } else if let Some(fp) = extract_render_fingerprint(line, "xengine") {
            workload.render_fingerprint = Some(fp);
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
    if workload.kv_ledger_quarantined_pages.is_none() {
        workload.kv_ledger_quarantined_pages = diag.kv_ledger_quarantined_pages;
    }

    let (pending_requests, load_observation) = match (waiting_requests, running_requests) {
        (Some(w), Some(r)) => (Some(w.saturating_add(r)), LoadObservation::Fresh),
        (Some(w), None) => (Some(w), LoadObservation::Partial),
        (None, Some(r)) => (Some(r), LoadObservation::Partial),
        (None, None) => (None, LoadObservation::Unknown),
    };

    EndpointStats {
        model_uid: model_uid.to_string(),
        replica_id,
        last_updated_ms,
        pending_requests,
        load_observation,
        waiting_requests,
        running_requests,
        prefix_cache_hit_rate,
        prompt_cache_hit_rate: None,
        kv_cache_usage,
        prefix_cache_queries_total: diag.prefix_cache_queries_total,
        num_preemptions_total: diag.num_preemptions_total.map(f64_to_u64_clamped),
        workload: (!workload.is_empty()).then_some(workload),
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
    pub triton_recompilations: Option<u64>,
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
    let mut triton_recompilations: Option<u64> = None;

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
            quarantined_pages = Some(f64_to_u64_clamped(v));
        } else if let Some(v) =
            extract_ns_labeled_metric(line, ns, "kv_ledger_pages", "state=\"draining\"")
        {
            draining_pages = Some(f64_to_u64_clamped(v));
        } else if let Some(v) = extract_ns_metric(line, ns, "triton_recompilations")
            .or_else(|| extract_ns_metric(line, ns, "triton_recompilations_total"))
        {
            triton_recompilations = Some(f64_to_u64_clamped(v));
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
        triton_recompilations,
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
        assert_eq!(s.pending_requests, Some(5));
        assert_eq!(s.load_observation, LoadObservation::Fresh);
        assert_eq!(s.waiting_requests, Some(2));
        assert_eq!(s.running_requests, Some(3));
        assert_eq!(s.kv_cache_usage, Some(0.42));
        assert_eq!(s.prefix_cache_hit_rate, Some(0.8));

        let d = parse_engine_scrape_diagnostics(Some("xengine"), text);
        assert_eq!(d.spec_decode_mean_acceptance_length, Some(3.5));
        assert_eq!(d.kv_ledger_quarantined_pages, Some(4));
    }

    #[test]
    fn distinguishes_missing_metrics_from_genuinely_idle_zero() {
        // Both missing => Unknown, pending_requests is None (never fabricated as 0).
        let empty = "# HELP xengine:kv_cache_usage_perc kv\nxengine:kv_cache_usage_perc 0.1\n";
        let unknown = parse_xengine_metrics_text(empty, "m1", 0, 100);
        assert_eq!(unknown.load_observation, LoadObservation::Unknown);
        assert_eq!(unknown.pending_requests, None);
        assert_eq!(unknown.waiting_requests, None);
        assert_eq!(unknown.running_requests, None);

        // Only waiting present => Partial.
        let partial_text = "xengine:num_requests_waiting 4\n";
        let partial = parse_xengine_metrics_text(partial_text, "m1", 0, 100);
        assert_eq!(partial.load_observation, LoadObservation::Partial);
        assert_eq!(partial.pending_requests, Some(4));
        assert_eq!(partial.waiting_requests, Some(4));
        assert_eq!(partial.running_requests, None);

        // Both present and zero => Fresh idle 0.
        let idle_text = "xengine:num_requests_waiting 0\nxengine:num_requests_running 0\n";
        let idle = parse_xengine_metrics_text(idle_text, "m1", 0, 100);
        assert_eq!(idle.load_observation, LoadObservation::Fresh);
        assert_eq!(idle.pending_requests, Some(0));
        assert_eq!(idle.waiting_requests, Some(0));
        assert_eq!(idle.running_requests, Some(0));
        assert!(idle.workload.is_none());
    }

    #[test]
    fn parses_extended_xengine_workload_snapshot() {
        let text = "\
xengine:num_requests_waiting 1\n\
xengine:num_requests_running 4\n\
xengine:queued_prefill_tokens 4096\n\
xengine:queued_decode_kv_tokens 1024\n\
xengine:scheduled_decode_kv_tokens 32768\n\
xengine:engine_idle 0\n\
xengine:triton_recompilations 2\n\
xengine:render_fingerprint{fingerprint=\"rf1:9f86d081884c\"} 1\n\
xengine:kv_ledger_pages{state=\"quarantined\"} 3\n";
        let s = parse_xengine_metrics_text(text, "qwen", 1, 500);
        assert_eq!(s.load_observation, LoadObservation::Fresh);
        assert_eq!(s.pending_requests, Some(5));
        let wl = s.workload.expect("workload snapshot should be populated");
        assert_eq!(wl.queued_prefill_tokens, Some(4096));
        assert_eq!(wl.queued_decode_kv_tokens, Some(1024));
        assert_eq!(wl.scheduled_decode_kv_tokens, Some(32768));
        assert_eq!(wl.decode_kv_tokens(), Some(33792));
        assert_eq!(wl.engine_idle, Some(false));
        assert_eq!(wl.triton_recompilations, Some(2));
        assert_eq!(wl.render_fingerprint.as_deref(), Some("rf1:9f86d081884c"));
        assert_eq!(wl.kv_ledger_quarantined_pages, Some(3));
        assert!(wl.has_degradation_signal());

        let diag = parse_engine_scrape_diagnostics(Some("xengine"), text);
        assert_eq!(diag.triton_recompilations, Some(2));
        assert_eq!(diag.kv_ledger_quarantined_pages, Some(3));
    }

    #[test]
    fn parses_real_xengine_rf1_and_cumulative_busy_idle_draining_counters() {
        let rf1 = "rf1:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef:xengine-rs/1.7.7;renderer=qwen4;tokenizer=tokenizers/0.21";
        let text = format!(
            "xengine:num_requests_waiting 0\n\
             xengine:num_requests_running 2\n\
             xengine:engine_busy_seconds_total 42.5\n\
             xengine:engine_idle_seconds_total 17.25\n\
             xengine:engine_draining_seconds_total 0.25\n\
             xengine:render_fingerprint_info{{model=\"qwen,v4\",render_fingerprint=\"{rf1}\"}} 1\n"
        );
        let s = parse_xengine_metrics_text(&text, "qwen", 0, 1000);
        let wl = s.workload.expect("workload snapshot should be populated");
        assert_eq!(wl.render_fingerprint.as_deref(), Some(rf1));
        assert_eq!(wl.engine_busy_seconds_total, Some(42.5));
        assert_eq!(wl.engine_idle_seconds_total, Some(17.25));
        assert_eq!(wl.engine_draining_seconds_total, Some(0.25));
        assert!(is_valid_render_fingerprint(rf1));
    }

    #[test]
    fn rejects_malformed_or_control_char_render_fingerprints() {
        assert!(!is_valid_render_fingerprint(""));
        assert!(!is_valid_render_fingerprint("rf1:abc def"));
        assert!(!is_valid_render_fingerprint("rf1:abc\tdef"));
        assert!(!is_valid_render_fingerprint("rf1:abc\ndef"));
        assert!(!is_valid_render_fingerprint("rf1:abc\"def"));
        assert!(!is_valid_render_fingerprint("rf1:abc'def"));
        assert!(!is_valid_render_fingerprint(&"a".repeat(257)));
        assert!(is_valid_render_fingerprint(&"a".repeat(256)));

        let bad_metrics = "\
xengine:render_fingerprint_info{render_fingerprint=\"rf1:bad value\"} 1\n\
xengine:render_fingerprint_info{render_fingerprint=\"rf1:bad\\nvalue\"} 1\n";
        let s = parse_xengine_metrics_text(bad_metrics, "qwen", 0, 1000);
        assert!(s.workload.is_none());
    }

    #[test]
    fn parses_xengine_m3_capacity_and_restore_metrics() {
        let text = "\
xengine:num_requests_waiting 1\n\
xengine:num_requests_running 4\n\
xengine:kv_cache_usage_perc 0.35\n\
xengine:kv_pages_capacity 1000\n\
xengine:kv_pages_free 400\n\
xengine:kv_pages_evictable 250\n\
xengine:kv_pages_reserved 50\n\
xengine:kv_loading_area_pages 100\n\
xengine:kv_allocatable_tokens 65536\n\
xengine:swa_pages_capacity 128\n\
xengine:sequence_slots_capacity 64\n\
xengine:sequence_slots_free 0\n\
xengine:dram_kv_blocks_capacity 2048\n\
xengine:dram_kv_blocks_free 1500\n\
xengine:dram_kv_blocks_occupied 548\n\
xengine:kv_restore_errors_total{tier=\"dram\"} 1\n\
xengine:kv_restore_errors_total{tier=\"shared_l2\"} 2\n";
        let stats = parse_xengine_metrics_text(text, "ds41", 0, 2000);
        let wl = stats.workload.expect("workload populated");
        assert_eq!(wl.kv_pages_capacity, Some(1000));
        assert_eq!(wl.kv_pages_free, Some(400));
        assert_eq!(wl.kv_pages_evictable, Some(250));
        assert_eq!(wl.kv_pages_reserved, Some(50));
        assert_eq!(wl.kv_loading_area_pages, Some(100));
        assert_eq!(wl.kv_allocatable_tokens, Some(65536));
        assert_eq!(wl.swa_pages_capacity, Some(128));
        assert_eq!(wl.sequence_slots_capacity, Some(64));
        assert_eq!(wl.sequence_slots_free, Some(0));
        assert_eq!(wl.dram_kv_blocks_capacity, Some(2048));
        assert_eq!(wl.dram_kv_blocks_free, Some(1500));
        assert_eq!(wl.dram_kv_blocks_occupied, Some(548));
        assert_eq!(wl.kv_restore_errors_total, Some(3));
        assert!(wl.is_slot_exhausted());
        assert_eq!(wl.has_immediate_admission_capacity(1024), Some(false));
    }
}
