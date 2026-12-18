//! Zero-PII shadow request shape telemetry for Evolith calibration (`shadow_calibration.py`).
//!
//! When `NEBULA_SHADOW_SHAPE_LOG_PATH` is configured, Nebula Gateway appends one
//! sanitized JSON object per completed inference request containing **only numeric
//! shape telemetry** `(cached_len, uncached_len, output_len, concurrency)` — never
//! prompt text, user IDs, API keys, or PII. Evolith consumes this JSONL directly via
//! `evolith.xengine.shadow_calibration.synthesize_agent_verify_tiers`.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

/// Sanitized numeric request shape matching Evolith `ShadowRequestSample`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShadowShapeSample {
    pub cached_len: u64,
    pub uncached_len: u64,
    pub output_len: u64,
    pub concurrency: u64,
}

impl ShadowShapeSample {
    pub fn total_input_len(&self) -> u64 {
        self.cached_len.saturating_add(self.uncached_len)
    }

    /// Normalize raw prompt/cached/output/concurrency numbers into a valid
    /// Evolith sample (`uncached_len >= 1`, `output_len >= 1`, `concurrency >= 1`).
    pub fn from_usage(
        prompt_tokens: u64,
        cached_tokens: u64,
        completion_tokens: u64,
        concurrency: u64,
    ) -> Option<Self> {
        if prompt_tokens == 0 || completion_tokens == 0 {
            return None;
        }
        let cached = cached_tokens.min(prompt_tokens.saturating_sub(1));
        let uncached = prompt_tokens.saturating_sub(cached).max(1);
        Some(Self {
            cached_len: cached,
            uncached_len: uncached,
            output_len: completion_tokens.max(1),
            concurrency: concurrency.max(1),
        })
    }
}

/// Optional JSONL writer for sanitized shadow traffic shapes.
/// Disabled (no-op) unless `NEBULA_SHADOW_SHAPE_LOG_PATH` is set.
#[derive(Clone, Default)]
pub struct ShadowShapeRecorder {
    inner: Option<Arc<Mutex<File>>>,
    path: Option<PathBuf>,
}

impl ShadowShapeRecorder {
    pub fn disabled() -> Self {
        Self::default()
    }

    pub fn from_env() -> Self {
        let Ok(raw) = std::env::var("NEBULA_SHADOW_SHAPE_LOG_PATH") else {
            return Self::disabled();
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Self::disabled();
        }
        match Self::open(Path::new(trimmed)) {
            Ok(rec) => {
                tracing::info!(
                    path = trimmed,
                    "shadow shape telemetry enabled (zero-PII JSONL)"
                );
                rec
            }
            Err(e) => {
                tracing::warn!(path = trimmed, error = %e, "failed to open NEBULA_SHADOW_SHAPE_LOG_PATH; shadow shape telemetry disabled");
                Self::disabled()
            }
        }
    }

    pub fn open(path: &Path) -> std::io::Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        Ok(Self {
            inner: Some(Arc::new(Mutex::new(file))),
            path: Some(path.to_path_buf()),
        })
    }

    pub fn is_enabled(&self) -> bool {
        self.inner.is_some()
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Append one sanitized sample line. Best-effort: never fails or blocks the
    /// inference response on I/O errors.
    pub fn record(&self, sample: ShadowShapeSample) {
        let Some(ref lock) = self.inner else {
            return;
        };
        if let Ok(line) = serde_json::to_string(&sample) {
            if let Ok(mut file) = lock.lock() {
                let _ = writeln!(file, "{line}");
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShadowShapeSummary {
    pub sample_count: usize,
    pub input_len_p50: u64,
    pub input_len_p90: u64,
    pub input_len_p95: u64,
    pub output_len_p50: u64,
    pub output_len_p95: u64,
    pub concurrency_p50: u64,
    pub concurrency_p95: u64,
    pub cache_hit_ratio_p50: f64,
}

fn nearest_quantile_u64(sorted: &[u64], q: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = ((sorted.len() - 1) as f64 * q.clamp(0.0, 1.0)).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn nearest_quantile_f64(sorted: &[f64], q: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() - 1) as f64 * q.clamp(0.0, 1.0)).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

/// Summarize a JSONL shadow shape file (same quantiles as Evolith `ShadowDistributionSummary`).
pub fn summarize_shadow_shapes(samples: &[ShadowShapeSample]) -> ShadowShapeSummary {
    if samples.is_empty() {
        return ShadowShapeSummary {
            sample_count: 0,
            input_len_p50: 0,
            input_len_p90: 0,
            input_len_p95: 0,
            output_len_p50: 0,
            output_len_p95: 0,
            concurrency_p50: 0,
            concurrency_p95: 0,
            cache_hit_ratio_p50: 0.0,
        };
    }
    let mut inputs: Vec<u64> = samples
        .iter()
        .map(ShadowShapeSample::total_input_len)
        .collect();
    let mut outputs: Vec<u64> = samples.iter().map(|s| s.output_len).collect();
    let mut concs: Vec<u64> = samples.iter().map(|s| s.concurrency).collect();
    let mut hit_ratios: Vec<f64> = samples
        .iter()
        .map(|s| s.cached_len as f64 / s.total_input_len().max(1) as f64)
        .collect();

    inputs.sort_unstable();
    outputs.sort_unstable();
    concs.sort_unstable();
    hit_ratios.sort_by(|a, b| a.total_cmp(b));

    ShadowShapeSummary {
        sample_count: samples.len(),
        input_len_p50: nearest_quantile_u64(&inputs, 0.50),
        input_len_p90: nearest_quantile_u64(&inputs, 0.90),
        input_len_p95: nearest_quantile_u64(&inputs, 0.95),
        output_len_p50: nearest_quantile_u64(&outputs, 0.50),
        output_len_p95: nearest_quantile_u64(&outputs, 0.95),
        concurrency_p50: nearest_quantile_u64(&concs, 0.50),
        concurrency_p95: nearest_quantile_u64(&concs, 0.95),
        cache_hit_ratio_p50: nearest_quantile_f64(&hit_ratios, 0.50),
    }
}

/// Extract `(prompt_tokens, cached_tokens, completion_tokens)` from an OpenAI/Anthropic
/// JSON response body (or final SSE usage chunk) without inspecting prompt text.
pub fn extract_usage_tokens_from_json(body: &serde_json::Value) -> Option<(u64, u64, u64)> {
    let usage = body.get("usage")?;
    let prompt = usage
        .get("prompt_tokens")
        .or_else(|| usage.get("input_tokens"))
        .and_then(|v| v.as_u64())?;
    let completion = usage
        .get("completion_tokens")
        .or_else(|| usage.get("output_tokens"))
        .and_then(|v| v.as_u64())?;
    let cached = usage
        .get("prompt_tokens_details")
        .and_then(|d| d.get("cached_tokens"))
        .and_then(|v| v.as_u64())
        .or_else(|| {
            usage
                .get("cache_read_input_tokens")
                .and_then(|v| v.as_u64())
        })
        .unwrap_or(0);
    Some((prompt, cached, completion))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_and_summarizes_zero_pii_shadow_shapes() {
        let tmp = std::env::temp_dir().join(format!(
            "nebula-shadow-shape-test-{}.jsonl",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let rec = ShadowShapeRecorder::open(&tmp).unwrap();
        assert!(rec.is_enabled());

        let body = serde_json::json!({
            "usage": {
                "prompt_tokens": 40960,
                "completion_tokens": 256,
                "prompt_tokens_details": { "cached_tokens": 36864 }
            }
        });
        let (p, c, o) = extract_usage_tokens_from_json(&body).unwrap();
        let sample = ShadowShapeSample::from_usage(p, c, o, 4).unwrap();
        assert_eq!(sample.cached_len, 36864);
        assert_eq!(sample.uncached_len, 4096);
        assert_eq!(sample.output_len, 256);
        assert_eq!(sample.concurrency, 4);
        rec.record(sample);

        let raw = std::fs::read_to_string(&tmp).unwrap();
        let parsed: Vec<ShadowShapeSample> = raw
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(parsed, vec![sample]);
        let summary = summarize_shadow_shapes(&parsed);
        assert_eq!(summary.sample_count, 1);
        assert_eq!(summary.input_len_p50, 40960);
        assert!((summary.cache_hit_ratio_p50 - 0.9).abs() < 1e-6);

        let _ = std::fs::remove_file(&tmp);
    }
}
