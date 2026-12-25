use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use axum::{
    extract::{Request, State},
    http::StatusCode,
    middleware::Next,
    response::{IntoResponse, Response},
};
use dashmap::DashMap;

use crate::state::AppState;

const LATENCY_BUCKETS: &[f64] = &[0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0];

pub struct LatencyHistogram {
    buckets: Vec<AtomicU64>,
    count: AtomicU64,
    sum_us: AtomicU64,
}

impl Default for LatencyHistogram {
    fn default() -> Self {
        Self {
            buckets: (0..=LATENCY_BUCKETS.len())
                .map(|_| AtomicU64::new(0))
                .collect(),
            count: AtomicU64::new(0),
            sum_us: AtomicU64::new(0),
        }
    }
}

impl LatencyHistogram {
    pub fn observe(&self, secs: f64) {
        let secs = secs.max(0.0);
        for (i, &le) in LATENCY_BUCKETS.iter().enumerate() {
            if secs <= le {
                self.buckets[i].fetch_add(1, Ordering::Relaxed);
            }
        }
        self.buckets[LATENCY_BUCKETS.len()].fetch_add(1, Ordering::Relaxed);
        self.count.fetch_add(1, Ordering::Relaxed);
        self.sum_us
            .fetch_add((secs * 1_000_000.0) as u64, Ordering::Relaxed);
    }

    pub fn render(&self, name: &str, labels: &str) -> String {
        use std::fmt::Write as _;
        let mut out = String::new();
        let prefix = if labels.is_empty() {
            String::new()
        } else {
            format!("{labels},")
        };
        for (i, &le) in LATENCY_BUCKETS.iter().enumerate() {
            let v = self.buckets[i].load(Ordering::Relaxed);
            let _ = writeln!(out, "{name}_bucket{{{prefix}le=\"{le}\"}} {v}");
        }
        let inf = self.buckets[LATENCY_BUCKETS.len()].load(Ordering::Relaxed);
        let _ = writeln!(out, "{name}_bucket{{{prefix}le=\"+Inf\"}} {inf}");
        let sum = self.sum_us.load(Ordering::Relaxed) as f64 / 1_000_000.0;
        let cnt = self.count.load(Ordering::Relaxed);
        if labels.is_empty() {
            let _ = writeln!(out, "{name}_sum {sum:.6}");
            let _ = writeln!(out, "{name}_count {cnt}");
        } else {
            let _ = writeln!(out, "{name}_sum{{{labels}}} {sum:.6}");
            let _ = writeln!(out, "{name}_count{{{labels}}} {cnt}");
        }
        out
    }
}

#[derive(Default)]
pub struct Metrics {
    pub requests_total: AtomicU64,
    pub requests_in_flight: AtomicU64,
    pub status_2xx: AtomicU64,
    pub status_4xx: AtomicU64,
    pub status_5xx: AtomicU64,
    pub upstream_errors_total: AtomicU64,
    pub retry_total: AtomicU64,
    pub retry_success_total: AtomicU64,
    pub first_byte_retry_total: AtomicU64,
    pub ttft_by_model: DashMap<String, LatencyHistogram>,
    pub tpot_by_model: DashMap<String, LatencyHistogram>,
}

impl Metrics {
    pub fn record_ttft(&self, model: &str, secs: f64) {
        self.ttft_by_model
            .entry(model.to_string())
            .or_default()
            .observe(secs);
    }

    pub fn record_tpot(&self, model: &str, secs: f64) {
        self.tpot_by_model
            .entry(model.to_string())
            .or_default()
            .observe(secs);
    }
}

pub async fn track_requests(State(st): State<AppState>, req: Request, next: Next) -> Response {
    st.metrics.requests_total.fetch_add(1, Ordering::Relaxed);
    st.metrics
        .requests_in_flight
        .fetch_add(1, Ordering::Relaxed);
    let _start = Instant::now();
    let resp = next.run(req).await;
    st.metrics
        .requests_in_flight
        .fetch_sub(1, Ordering::Relaxed);
    let code = resp.status().as_u16();
    if (200..300).contains(&code) {
        st.metrics.status_2xx.fetch_add(1, Ordering::Relaxed);
    } else if (400..500).contains(&code) {
        st.metrics.status_4xx.fetch_add(1, Ordering::Relaxed);
    } else if code >= 500 {
        st.metrics.status_5xx.fetch_add(1, Ordering::Relaxed);
    }
    resp
}

pub async fn metrics_handler(State(st): State<AppState>) -> impl IntoResponse {
    use std::fmt::Write as _;
    let m = &st.metrics;
    let r = &st.router;
    let mut body = format!(
        "nebula_router_requests_total {}\n\
         nebula_router_requests_in_flight {}\n\
         nebula_router_status_total{{class=\"2xx\"}} {}\n\
         nebula_router_status_total{{class=\"4xx\"}} {}\n\
         nebula_router_status_total{{class=\"5xx\"}} {}\n\
         nebula_router_upstream_errors_total {}\n\
         nebula_router_retry_total {}\n\
         nebula_router_retry_success_total {}\n\
         nebula_router_first_byte_retry_total {}\n\
         nebula_router_route_stale_stats_dropped_total {}\n\
         nebula_router_route_circuit_skipped_total {}\n\
         nebula_router_circuit_open_total {}\n\
         nebula_router_affinity_hit_total{{kind=\"session\"}} {}\n\
         nebula_router_affinity_hit_total{{kind=\"prefix_hint\"}} {}\n\
         nebula_router_session_affinity_spillover_total {}\n\
         # HELP nebula_router_prefix_cold_spillover_total Prefix-affinity turns that escaped an owner whose APC report showed a cold prefix cache or a full KV pool.\n\
         # TYPE nebula_router_prefix_cold_spillover_total counter\n\
         nebula_router_prefix_cold_spillover_total {}\n",
        m.requests_total.load(Ordering::Relaxed),
        m.requests_in_flight.load(Ordering::Relaxed),
        m.status_2xx.load(Ordering::Relaxed),
        m.status_4xx.load(Ordering::Relaxed),
        m.status_5xx.load(Ordering::Relaxed),
        m.upstream_errors_total.load(Ordering::Relaxed),
        m.retry_total.load(Ordering::Relaxed),
        m.retry_success_total.load(Ordering::Relaxed),
        m.first_byte_retry_total.load(Ordering::Relaxed),
        r.route_stale_stats_dropped_total(),
        r.route_circuit_skipped_total(),
        r.circuit_open_total(),
        r.session_affinity_hit_total(),
        r.prefix_hint_hit_total(),
        r.session_affinity_spillover_total(),
        r.prefix_cold_spillover_total(),
    );
    body.push_str(
        "# HELP nebula_router_prefix_window_hit_rate Token-weighted APC hit rate between the last two stats scrapes.\n\
         # TYPE nebula_router_prefix_window_hit_rate gauge\n\
         # HELP nebula_router_prefix_baseline_hit_rate The replica's own demonstrated healthy APC hit rate.\n\
         # TYPE nebula_router_prefix_baseline_hit_rate gauge\n\
         # HELP nebula_router_prefix_cold 1 when the latest APC window collapsed against the replica baseline.\n\
         # TYPE nebula_router_prefix_cold gauge\n",
    );
    for (model_uid, replica_id, health) in r.apc_snapshot() {
        // Replicas without a usable window are omitted, never reported as 0.
        if health.window_hit_rate.is_none() {
            continue;
        }
        let labels = format!("model_uid=\"{model_uid}\",replica_id=\"{replica_id}\"");
        if let Some(window) = health.window_hit_rate {
            let _ = writeln!(
                body,
                "nebula_router_prefix_window_hit_rate{{{labels}}} {window:.4}"
            );
        }
        if let Some(baseline) = health.baseline_hit_rate {
            let _ = writeln!(
                body,
                "nebula_router_prefix_baseline_hit_rate{{{labels}}} {baseline:.4}"
            );
        }
        let _ = writeln!(
            body,
            "nebula_router_prefix_cold{{{labels}}} {}",
            u8::from(health.cold)
        );
    }
    for entry in m.ttft_by_model.iter() {
        let label = format!("model_uid=\"{}\"", entry.key());
        let _ = write!(
            body,
            "{}",
            entry.value().render("nebula_router_ttft_seconds", &label)
        );
    }
    for entry in m.tpot_by_model.iter() {
        let label = format!("model_uid=\"{}\"", entry.key());
        let _ = write!(
            body,
            "{}",
            entry.value().render("nebula_router_tpot_seconds", &label)
        );
    }
    (StatusCode::OK, body)
}
