//! Optional local export. The scrape path never waits for the trace endpoint or disk.
use common::EndpointStats;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{collections::HashMap, path::Path, sync::OnceLock, time::Duration};
use tokio::sync::mpsc;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Shape {
    sequence: u64,
    ts_ms: u64,
    cached_len: u64,
    uncached_len: u64,
    output_len: u64,
    concurrency: u64,
    ttft_us: u64,
    decode_us: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Workload {
    schema: String,
    commit: Option<String>,
    instance: String,
    every: u64,
    samples: Vec<Shape>,
}

struct Job {
    base: String,
    stats: EndpointStats,
}

fn digest(s: &str) -> String {
    format!("{:x}", Sha256::digest(s.as_bytes()))
}

pub(super) fn enqueue(base: &str, stats: &EndpointStats) {
    static QUEUE: OnceLock<Option<mpsc::Sender<Job>>> = OnceLock::new();
    let queue = QUEUE.get_or_init(|| {
        let root = std::path::PathBuf::from(std::env::var_os("NEBULA_TELEMETRY_DIR")?);
        if !root.is_absolute() {
            tracing::warn!("NEBULA_TELEMETRY_DIR must be absolute");
            return None;
        }
        let (tx, mut rx) = mpsc::channel::<Job>(32);
        tokio::spawn(async move {
            let Ok(client) = reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(2))
                .build()
            else {
                tracing::warn!("telemetry client unavailable");
                return;
            };
            let mut tracker = WindowDeltaTracker::default();
            while let Some(job) = rx.recv().await {
                if crate::util::now_ms().saturating_sub(job.stats.last_updated_ms) > 2000 {
                    tracing::warn!("dropping stale telemetry scrape");
                    continue;
                }
                if let Err(err) = export_with_tracker(&client, &root, job, &mut tracker).await {
                    tracing::warn!(kind = ?err.kind(), "telemetry snapshot failed");
                }
            }
        });
        Some(tx)
    });
    let Some(tx) = queue else {
        return;
    };
    if tx
        .try_send(Job {
            base: base.to_owned(),
            stats: stats.clone(),
        })
        .is_err()
    {
        tracing::warn!("telemetry queue unavailable, dropping snapshot");
    }
}

async fn fetch(client: &reqwest::Client, base: &str) -> Option<Workload> {
    let mut url = reqwest::Url::parse(base).ok()?;
    if url.host_str() != Some("127.0.0.1") || url.scheme() != "http" {
        return None;
    }
    url.set_path("/admin/workload");
    let mut res = client.get(url).send().await.ok()?.error_for_status().ok()?;
    let mut bytes = Vec::new();
    while let Some(chunk) = res.chunk().await.ok()? {
        if bytes.len() + chunk.len() > 131072 {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    let data: Workload = serde_json::from_slice(&bytes).ok()?;
    if data.schema != "xengine.workload.v1"
        || data.every == 0
        || data.instance.is_empty()
        || data.samples.len() > 256
        || !data.commit.as_ref().is_some_and(|s| {
            (7..=40).contains(&s.len()) && s.bytes().all(|c| c.is_ascii_hexdigit())
        })
    {
        return None;
    }
    Some(data)
}

fn is_safe_fingerprint(fp: &str) -> bool {
    common::is_valid_render_fingerprint(fp)
}

#[derive(Debug, Clone, PartialEq)]
struct CounterBaseline {
    ts_ms: u64,
    epoch: Option<String>,
    busy_s: Option<f64>,
    idle_s: Option<f64>,
    draining_s: Option<f64>,
}

#[derive(Debug, Clone, Default, PartialEq)]
struct WindowDeltas {
    window_duration_ms: Option<f64>,
    busy_ms: Option<f64>,
    idle_ms: Option<f64>,
    draining_ms: Option<f64>,
}

#[derive(Debug, Default)]
struct WindowDeltaTracker {
    baselines: HashMap<String, CounterBaseline>,
}

impl WindowDeltaTracker {
    fn record(
        &mut self,
        source: &str,
        ts_ms: u64,
        epoch: Option<&str>,
        wl: Option<&common::WorkloadSnapshot>,
    ) -> WindowDeltas {
        let valid_counter = |v: Option<f64>| v.filter(|x| x.is_finite() && *x >= 0.0);
        let busy_s = wl.and_then(|w| valid_counter(w.engine_busy_seconds_total));
        let idle_s = wl.and_then(|w| valid_counter(w.engine_idle_seconds_total));
        let draining_s = wl.and_then(|w| valid_counter(w.engine_draining_seconds_total));
        let current_epoch = epoch.filter(|e| !e.is_empty()).map(str::to_string);

        if busy_s.is_none() && idle_s.is_none() && draining_s.is_none() {
            if let (Some(cur_ep), Some(prev)) = (&current_epoch, self.baselines.get(source)) {
                if prev.epoch.as_deref().is_some_and(|p| p != cur_ep) {
                    self.baselines.remove(source);
                }
            }
            return WindowDeltas::default();
        }

        let Some(prev) = self.baselines.get(source).cloned() else {
            self.baselines.insert(
                source.to_string(),
                CounterBaseline {
                    ts_ms,
                    epoch: current_epoch,
                    busy_s,
                    idle_s,
                    draining_s,
                },
            );
            return WindowDeltas::default();
        };

        let epoch_changed = matches!(
            (&prev.epoch, &current_epoch),
            (Some(prev_ep), Some(cur_ep)) if prev_ep != cur_ep
        );
        if epoch_changed {
            self.baselines.insert(
                source.to_string(),
                CounterBaseline {
                    ts_ms,
                    epoch: current_epoch,
                    busy_s,
                    idle_s,
                    draining_s,
                },
            );
            return WindowDeltas::default();
        }

        if ts_ms <= prev.ts_ms {
            if ts_ms < prev.ts_ms {
                self.baselines.insert(
                    source.to_string(),
                    CounterBaseline {
                        ts_ms,
                        epoch: current_epoch.or(prev.epoch),
                        busy_s,
                        idle_s,
                        draining_s,
                    },
                );
            }
            return WindowDeltas::default();
        }

        let next_baseline = CounterBaseline {
            ts_ms,
            epoch: current_epoch.or(prev.epoch),
            busy_s,
            idle_s,
            draining_s,
        };

        let decreased =
            |cur: Option<f64>, old: Option<f64>| matches!((cur, old), (Some(c), Some(o)) if c < o);
        if decreased(busy_s, prev.busy_s)
            || decreased(idle_s, prev.idle_s)
            || decreased(draining_s, prev.draining_s)
        {
            self.baselines.insert(source.to_string(), next_baseline);
            return WindowDeltas::default();
        }

        let dt_ms = (ts_ms - prev.ts_ms) as f64;
        let delta_ms = |cur: Option<f64>, old: Option<f64>| match (cur, old) {
            (Some(c), Some(o)) => Some(((c - o) * 1000.0).max(0.0)),
            _ => None,
        };

        let mut busy_ms = delta_ms(busy_s, prev.busy_s);
        let mut idle_ms = delta_ms(idle_s, prev.idle_s);
        let mut draining_ms = delta_ms(draining_s, prev.draining_s);

        self.baselines.insert(source.to_string(), next_baseline);

        if busy_ms.is_none() && idle_ms.is_none() && draining_ms.is_none() {
            return WindowDeltas::default();
        }

        let max_allowed = dt_ms * 1.10 + 50.0;
        let total = busy_ms.unwrap_or(0.0) + idle_ms.unwrap_or(0.0) + draining_ms.unwrap_or(0.0);
        if total > max_allowed
            || busy_ms.is_some_and(|v| v > max_allowed)
            || idle_ms.is_some_and(|v| v > max_allowed)
            || draining_ms.is_some_and(|v| v > max_allowed)
        {
            return WindowDeltas::default();
        }

        if total > dt_ms && total > 0.0 {
            let scale = dt_ms / total;
            busy_ms = busy_ms.map(|v| (v * scale).min(dt_ms));
            idle_ms = idle_ms.map(|v| (v * scale).min(dt_ms));
            draining_ms = draining_ms.map(|v| (v * scale).min(dt_ms));
        }
        if let (Some(b), Some(i)) = (busy_ms, idle_ms) {
            if b + i > dt_ms {
                idle_ms = Some((dt_ms - b).max(0.0));
            }
        }
        if let Some(d) = draining_ms {
            let bi = busy_ms.unwrap_or(0.0) + idle_ms.unwrap_or(0.0);
            if bi + d > dt_ms {
                draining_ms = Some((dt_ms - bi).max(0.0));
            }
        }

        WindowDeltas {
            window_duration_ms: Some(dt_ms),
            busy_ms,
            idle_ms,
            draining_ms,
        }
    }
}

fn build_workload_json(stats: &EndpointStats, deltas: &WindowDeltas) -> Option<serde_json::Value> {
    let wl = stats.workload.as_ref().filter(|w| !w.is_empty())?;
    let render_fingerprint = wl
        .render_fingerprint
        .as_deref()
        .filter(|fp| is_safe_fingerprint(fp));
    Some(serde_json::json!({
        "queued_prefill_tokens": wl.queued_prefill_tokens,
        "decode_kv_tokens": wl.decode_kv_tokens(),
        "engine_idle": wl.engine_idle,
        "triton_recompilations": wl.triton_recompilations,
        "render_fingerprint": render_fingerprint,
        "window_duration_ms": deltas.window_duration_ms,
        "busy_ms": deltas.busy_ms,
        "idle_ms": deltas.idle_ms,
        "draining_ms": deltas.draining_ms,
    }))
}

async fn export_with_tracker(
    client: &reqwest::Client,
    root: &Path,
    job: Job,
    tracker: &mut WindowDeltaTracker,
) -> std::io::Result<()> {
    use tokio::{fs, io::AsyncWriteExt};
    let s = job.stats;
    let source = digest(&format!("{}:{}", s.model_uid, s.replica_id));
    let dir = root.join(&source);
    fs::create_dir_all(&dir).await?;
    let minute = s.last_updated_ms / 60000;
    let path = dir.join(format!("{:04}.json", minute % 1440));
    let existing = fs::read(&path)
        .await
        .ok()
        .and_then(|old| serde_json::from_slice::<serde_json::Value>(&old).ok())
        .and_then(|record| record["ts_ms"].as_u64());
    if existing.is_some_and(|t| t / 60000 >= minute) {
        return Ok(());
    }
    let trace_raw = fetch(client, &job.base).await;
    let trace_epoch = trace_raw.as_ref().map(|t| digest(&t.instance));
    let deltas = tracker.record(
        &source,
        s.last_updated_ms,
        trace_epoch.as_deref(),
        s.workload.as_ref(),
    );
    let trace = trace_raw.map(|t| {
        serde_json::json!({
            "epoch": digest(&t.instance), "commit": t.commit, "every": t.every, "samples": t.samples
        })
    });
    let workload = build_workload_json(&s, &deltas);
    let data = serde_json::json!({
        "schema": "nebula.telemetry.v1", "ts_ms": s.last_updated_ms,
        "source": source, "model": digest(&s.model_uid),
        "running": s.running_requests, "waiting": s.waiting_requests,
        "kv_usage": s.kv_cache_usage, "prefix_hit": s.prefix_cache_hit_rate,
        "preemptions": s.num_preemptions_total, "workload": workload, "trace": trace,
    });
    let tmp = dir.join(format!(".{}-{}.tmp", std::process::id(), s.last_updated_ms));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .await?;
    let result = async {
        file.write_all(data.to_string().as_bytes()).await?;
        file.flush().await?;
        fs::rename(&tmp, path).await
    }
    .await;
    if result.is_err() {
        let _ = fs::remove_file(tmp).await;
    }
    tracing::debug!(
        has_trace = !data["trace"].is_null(),
        has_workload = !data["workload"].is_null(),
        "telemetry export attempted"
    );
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn bounded_private_export() -> anyhow::Result<()> {
        let root = std::env::temp_dir().join(format!("nebula-export-{}", std::process::id()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let golden: serde_json::Value =
            serde_json::from_str(include_str!("nebula-telemetry-v1.json"))?;
        let app = axum::Router::new().route(
            "/admin/workload",
            axum::routing::get(|| async {
                let samples = (1..=8)
                    .map(|i| {
                        serde_json::json!({
                            "sequence":i,"ts_ms":59000+i,"cached_len":10,"uncached_len":32768+i,
                            "output_len":2,"concurrency":2,"ttft_us":1000*i,"decode_us":100
                        })
                    })
                    .collect::<Vec<_>>();
                axum::Json(serde_json::json!({
                    "schema":"xengine.workload.v1","commit":"abcdef12","instance":"private-id",
                    "every":1,"samples":samples
                }))
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let client = reqwest::Client::builder().no_proxy().build()?;
        let mut tracker = WindowDeltaTracker::default();
        for t in [60000, 60001, 86460000] {
            export_with_tracker(
                &client,
                &root,
                Job {
                    base: base.clone(),
                    stats: EndpointStats {
                        model_uid: "secret-model".into(),
                        last_updated_ms: t,
                        waiting_requests: Some(3),
                        running_requests: Some(2),
                        kv_cache_usage: Some(0.5),
                        ..Default::default()
                    },
                },
                &mut tracker,
            )
            .await?;
            let raw =
                tokio::fs::read_to_string(root.join(digest("secret-model:0")).join("0001.json"))
                    .await?;
            assert!(
                !raw.contains("secret-model")
                    && !raw.contains("private-id")
                    && !raw.contains("127.0.0.1")
            );
            let data: serde_json::Value = serde_json::from_str(&raw)?;
            if t == 60000 {
                assert_eq!(data, golden);
            }
            assert_eq!(data["ts_ms"], t / 60000 * 60000);
        }

        // Additive workload snapshot export with full XEngine rf1 and cumulative counters.
        let rf1 = "rf1:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef:xengine-rs/1.7.7;renderer=qwen4;tokenizer=tokenizers/0.21";
        let prom_sample_1 = format!(
            "xengine:num_requests_waiting 1\n\
             xengine:num_requests_running 2\n\
             xengine:kv_cache_usage_perc 0.35\n\
             xengine:queued_prefill_tokens 2048\n\
             xengine:queued_decode_kv_tokens 512\n\
             xengine:scheduled_decode_kv_tokens 16384\n\
             xengine:engine_idle 0\n\
             xengine:engine_busy_seconds_total 10.0\n\
             xengine:engine_idle_seconds_total 50.0\n\
             xengine:triton_recompilations 1\n\
             xengine:render_fingerprint_info{{render_fingerprint=\"{rf1}\"}} 1\n"
        );
        let stats_1 = common::engine_metrics::parse_xengine_metrics_text(
            &prom_sample_1,
            "secret-model",
            0,
            120000,
        );
        export_with_tracker(
            &client,
            &root,
            Job {
                base: base.clone(),
                stats: stats_1,
            },
            &mut tracker,
        )
        .await?;
        let raw_wl =
            tokio::fs::read_to_string(root.join(digest("secret-model:0")).join("0002.json"))
                .await?;
        assert!(!raw_wl.contains("secret-model") && !raw_wl.contains("127.0.0.1"));
        let data_wl: serde_json::Value = serde_json::from_str(&raw_wl)?;
        assert_eq!(data_wl["schema"], "nebula.telemetry.v1");
        assert_eq!(data_wl["workload"]["queued_prefill_tokens"], 2048);
        assert_eq!(data_wl["workload"]["decode_kv_tokens"], 16896);
        assert_eq!(data_wl["workload"]["engine_idle"], false);
        assert_eq!(data_wl["workload"]["triton_recompilations"], 1);
        assert_eq!(data_wl["workload"]["render_fingerprint"], rf1);
        // First sample with counters emits null deltas (never fabricated).
        assert!(data_wl["workload"]["window_duration_ms"].is_null());
        assert!(data_wl["workload"]["busy_ms"].is_null());
        assert!(data_wl["workload"]["idle_ms"].is_null());
        assert!(data_wl["workload"]["draining_ms"].is_null());

        // Second consecutive minute sample emits continuous window deltas.
        let prom_sample_2 = format!(
            "xengine:num_requests_waiting 0\n\
             xengine:num_requests_running 3\n\
             xengine:kv_cache_usage_perc 0.45\n\
             xengine:engine_idle 0\n\
             xengine:engine_busy_seconds_total 55.0\n\
             xengine:engine_idle_seconds_total 65.0\n\
             xengine:render_fingerprint_info{{render_fingerprint=\"{rf1}\"}} 1\n"
        );
        let stats_2 = common::engine_metrics::parse_xengine_metrics_text(
            &prom_sample_2,
            "secret-model",
            0,
            180000,
        );
        export_with_tracker(
            &client,
            &root,
            Job {
                base: base.clone(),
                stats: stats_2,
            },
            &mut tracker,
        )
        .await?;
        let raw_wl2 =
            tokio::fs::read_to_string(root.join(digest("secret-model:0")).join("0003.json"))
                .await?;
        let data_wl2: serde_json::Value = serde_json::from_str(&raw_wl2)?;
        assert_eq!(data_wl2["workload"]["render_fingerprint"], rf1);
        assert_eq!(data_wl2["workload"]["window_duration_ms"], 60000.0);
        assert_eq!(data_wl2["workload"]["busy_ms"], 45000.0);
        assert_eq!(data_wl2["workload"]["idle_ms"], 15000.0);
        assert!(data_wl2["workload"]["draining_ms"].is_null());

        assert!(fetch(&client, "http://192.0.2.1").await.is_none());
        server.abort();
        tokio::fs::remove_dir_all(root).await?;
        Ok(())
    }

    #[test]
    fn fingerprint_whitelist_accepts_xengine_rf1_and_rejects_malformed() {
        let valid = "rf1:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef:xengine-rs/1.7.7;renderer=qwen4;tokenizer=tokenizers/0.21";
        assert!(is_safe_fingerprint(valid));
        assert!(!is_safe_fingerprint(""));
        assert!(!is_safe_fingerprint("rf1:has space"));
        assert!(!is_safe_fingerprint("rf1:has\nnewline"));
        assert!(!is_safe_fingerprint("rf1:has\"quote"));
        assert!(!is_safe_fingerprint("rf1:has'quote"));
        assert!(!is_safe_fingerprint(&"x".repeat(257)));
    }

    #[test]
    fn window_delta_tracker_handles_busy_idle_draining_reset_restart_zero_and_missing() {
        let mut tracker = WindowDeltaTracker::default();
        let src = "src-1";
        let make_wl = |busy: Option<f64>, idle: Option<f64>, draining: Option<f64>| {
            common::WorkloadSnapshot {
                engine_busy_seconds_total: busy,
                engine_idle_seconds_total: idle,
                engine_draining_seconds_total: draining,
                ..Default::default()
            }
        };

        // Missing counters => all None (never fabricated).
        let missing = tracker.record(src, 10_000, Some("ep-a"), Some(&make_wl(None, None, None)));
        assert_eq!(missing, WindowDeltas::default());

        // First sample with counters => establishes baseline, emits None.
        let first = tracker.record(
            src,
            60_000,
            Some("ep-a"),
            Some(&make_wl(Some(10.0), Some(50.0), Some(0.0))),
        );
        assert_eq!(first, WindowDeltas::default());

        // Zero interval (dt_ms == 0) => emits None without corrupting baseline.
        let zero_dt = tracker.record(
            src,
            60_000,
            Some("ep-a"),
            Some(&make_wl(Some(10.0), Some(50.0), Some(0.0))),
        );
        assert_eq!(zero_dt, WindowDeltas::default());

        // Continuous busy window (45s busy, 15s idle, 0s draining over 60s).
        let busy_win = tracker.record(
            src,
            120_000,
            Some("ep-a"),
            Some(&make_wl(Some(55.0), Some(65.0), Some(0.0))),
        );
        assert_eq!(busy_win.window_duration_ms, Some(60_000.0));
        assert_eq!(busy_win.busy_ms, Some(45_000.0));
        assert_eq!(busy_win.idle_ms, Some(15_000.0));
        assert_eq!(busy_win.draining_ms, Some(0.0));

        // Pure idle window (0s busy, 60s idle over 60s).
        let idle_win = tracker.record(
            src,
            180_000,
            Some("ep-a"),
            Some(&make_wl(Some(55.0), Some(125.0), Some(0.0))),
        );
        assert_eq!(idle_win.window_duration_ms, Some(60_000.0));
        assert_eq!(idle_win.busy_ms, Some(0.0));
        assert_eq!(idle_win.idle_ms, Some(60_000.0));
        assert_eq!(idle_win.draining_ms, Some(0.0));

        // Draining window (10s busy, 20s idle, 30s draining over 60s).
        let drain_win = tracker.record(
            src,
            240_000,
            Some("ep-a"),
            Some(&make_wl(Some(65.0), Some(145.0), Some(30.0))),
        );
        assert_eq!(drain_win.window_duration_ms, Some(60_000.0));
        assert_eq!(drain_win.busy_ms, Some(10_000.0));
        assert_eq!(drain_win.idle_ms, Some(20_000.0));
        assert_eq!(drain_win.draining_ms, Some(30_000.0));

        // Mild float rounding overshoot (60.005s total in 60s window) => safely clamped.
        let clamped = tracker.record(
            src,
            300_000,
            Some("ep-a"),
            Some(&make_wl(Some(105.003), Some(165.002), Some(30.0))),
        );
        assert_eq!(clamped.window_duration_ms, Some(60_000.0));
        let b = clamped.busy_ms.unwrap();
        let i = clamped.idle_ms.unwrap();
        assert!(b + i <= 60_000.0);
        assert!((b - 40_000.0).abs() < 5.0);
        assert!((i - 20_000.0).abs() < 5.0);

        // Counter reset (monotonic decrease) => baseline reset, emits None.
        let reset = tracker.record(
            src,
            360_000,
            Some("ep-a"),
            Some(&make_wl(Some(5.0), Some(5.0), Some(0.0))),
        );
        assert_eq!(reset, WindowDeltas::default());

        // Next sample after counter reset computes cleanly from new baseline.
        let after_reset = tracker.record(
            src,
            420_000,
            Some("ep-a"),
            Some(&make_wl(Some(35.0), Some(35.0), Some(0.0))),
        );
        assert_eq!(after_reset.window_duration_ms, Some(60_000.0));
        assert_eq!(after_reset.busy_ms, Some(30_000.0));
        assert_eq!(after_reset.idle_ms, Some(30_000.0));

        // Engine restart via trace epoch change (even if counters didn't decrease) => None.
        let restart = tracker.record(
            src,
            480_000,
            Some("ep-b"),
            Some(&make_wl(Some(40.0), Some(40.0), Some(0.0))),
        );
        assert_eq!(restart, WindowDeltas::default());

        // Next sample under new epoch computes cleanly.
        let after_restart = tracker.record(
            src,
            540_000,
            Some("ep-b"),
            Some(&make_wl(Some(80.0), Some(60.0), Some(0.0))),
        );
        assert_eq!(after_restart.window_duration_ms, Some(60_000.0));
        assert_eq!(after_restart.busy_ms, Some(40_000.0));
        assert_eq!(after_restart.idle_ms, Some(20_000.0));

        // Wildly inconsistent delta (120s elapsed inside 60s wall window) => rejected as None.
        let wildly_bad = tracker.record(
            src,
            600_000,
            Some("ep-b"),
            Some(&make_wl(Some(180.0), Some(80.0), Some(0.0))),
        );
        assert_eq!(wildly_bad, WindowDeltas::default());
    }
}
