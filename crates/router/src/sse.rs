//! SSE response helpers and TPOT / inter-chunk gap tracker for Nebula Router & Gateway.

const SSE_DECODE_LINE_CAP: usize = 64 * 1024;
const SSE_GAP_SAMPLE_CAP: usize = 4096;

/// Stateful SSE stream token counter, decode-phase TPOT timer, and inter-token
/// SSE chunk gap tracker.
#[derive(Debug, Default)]
pub struct SseDecodeTracker {
    buf: Vec<u8>,
    first_token_at: Option<std::time::Instant>,
    last_token_at: Option<std::time::Instant>,
    decode_token_events: u32,
    reported_completion_tokens: Option<u32>,
    max_chunk_gap_secs: Option<f64>,
    chunk_gaps_secs: Vec<f64>,
}

impl SseDecodeTracker {
    pub fn feed(&mut self, chunk: &[u8]) -> Option<f64> {
        self.feed_at(chunk, std::time::Instant::now())
    }

    /// Feed a streamed SSE chunk at timestamp `now`.
    ///
    /// Returns the observed inter-token chunk gap in seconds if this chunk emitted
    /// at least one decode token after the first token.
    pub fn feed_at(&mut self, chunk: &[u8], now: std::time::Instant) -> Option<f64> {
        if chunk.is_empty() {
            return None;
        }
        let had_first_before = self.first_token_at.is_some();
        let prev_token_at = self.last_token_at;
        let tokens_before = self.decode_token_events;

        let mut buf = std::mem::take(&mut self.buf);
        buf.extend_from_slice(chunk);
        let mut consumed = 0;
        while let Some(nl) = buf[consumed..].iter().position(|b| *b == b'\n') {
            let line = &buf[consumed..consumed + nl];
            self.inspect_line(line, now);
            consumed += nl + 1;
        }
        buf.drain(..consumed);
        if buf.len() > SSE_DECODE_LINE_CAP {
            buf.clear();
        }
        self.buf = buf;

        if had_first_before && self.decode_token_events > tokens_before {
            let gap = prev_token_at
                .map(|prev| now.saturating_duration_since(prev).as_secs_f64())
                .unwrap_or(0.0);
            self.last_token_at = Some(now);
            self.max_chunk_gap_secs =
                Some(self.max_chunk_gap_secs.map(|m| m.max(gap)).unwrap_or(gap));
            if self.chunk_gaps_secs.len() < SSE_GAP_SAMPLE_CAP {
                self.chunk_gaps_secs.push(gap);
            }
            return Some(gap);
        }
        if !had_first_before && self.first_token_at.is_some() {
            self.last_token_at = Some(now);
        }
        None
    }

    fn inspect_line(&mut self, raw_line: &[u8], now: std::time::Instant) {
        let Ok(text) = std::str::from_utf8(raw_line) else {
            return;
        };
        let trimmed = text.trim();
        let Some(rest) = trimmed.strip_prefix("data:") else {
            return;
        };
        let payload = rest.trim();
        if payload.is_empty() || payload == "[DONE]" {
            return;
        }
        let Ok(val) = serde_json::from_str::<serde_json::Value>(payload) else {
            return;
        };
        if let Some(usage) = val.get("usage") {
            if let Some(n) = usage
                .get("completion_tokens")
                .or_else(|| usage.get("output_tokens"))
                .and_then(|v| v.as_u64())
                .filter(|&n| n > 0)
            {
                self.reported_completion_tokens = Some(n.min(u32::MAX as u64) as u32);
            }
        }
        let emitted = sse_frame_token_events(&val);
        if emitted > 0 {
            if self.first_token_at.is_none() {
                self.first_token_at = Some(now);
                let after_first = emitted - 1;
                if after_first > 0 {
                    self.decode_token_events = self.decode_token_events.saturating_add(after_first);
                }
            } else {
                self.decode_token_events = self.decode_token_events.saturating_add(emitted);
            }
        }
    }

    pub fn decode_tokens(&self) -> u32 {
        if let Some(reported) = self.reported_completion_tokens {
            let from_usage = reported.saturating_sub(1);
            if from_usage > 0 {
                return from_usage;
            }
        }
        self.decode_token_events
    }

    /// Total output tokens observed on this stream (including the first token).
    pub fn total_output_tokens(&self) -> u32 {
        if let Some(reported) = self.reported_completion_tokens {
            return reported;
        }
        self.decode_token_events
            .saturating_add(u32::from(self.first_token_at.is_some()))
    }

    /// Maximum inter-token SSE chunk gap observed on this stream in seconds.
    pub fn max_sse_chunk_gap_secs(&self) -> Option<f64> {
        self.max_chunk_gap_secs
    }

    /// Alias for `max_sse_chunk_gap_secs`.
    pub fn max_chunk_gap_secs(&self) -> Option<f64> {
        self.max_sse_chunk_gap_secs()
    }

    /// Recorded inter-token SSE chunk gaps in seconds (capped at 4096 samples).
    pub fn chunk_gaps_secs(&self) -> &[f64] {
        &self.chunk_gaps_secs
    }

    /// Per-request linear-interpolated P99 inter-token SSE chunk gap in seconds
    /// (matches Evalith's `percentile(sse_gap_ms, 99.0)` definition).
    pub fn p99_sse_chunk_gap_secs(&self) -> Option<f64> {
        linear_percentile(&self.chunk_gaps_secs, 99.0)
    }

    /// Alias for `p99_sse_chunk_gap_secs`.
    pub fn p99_chunk_gap_secs(&self) -> Option<f64> {
        self.p99_sse_chunk_gap_secs()
    }

    pub fn finish_tpot(&self) -> Option<f64> {
        self.finish_tpot_at(std::time::Instant::now())
    }

    pub fn finish_tpot_at(&self, end: std::time::Instant) -> Option<f64> {
        let first_at = self.first_token_at?;
        let tokens = self.decode_tokens();
        if tokens == 0 {
            return None;
        }
        let decode_secs = end.saturating_duration_since(first_at).as_secs_f64();
        Some(decode_secs / (tokens as f64))
    }
}

fn sse_frame_token_events(val: &serde_json::Value) -> u32 {
    let Some(choices) = val.get("choices").and_then(|c| c.as_array()) else {
        return 0;
    };
    let mut emitted = 0u32;
    for choice in choices {
        let delta_has_token = choice.get("delta").is_some_and(|delta| {
            delta
                .get("content")
                .and_then(|v| v.as_str())
                .is_some_and(|s| !s.is_empty())
                || delta
                    .get("reasoning_content")
                    .or_else(|| delta.get("reasoning"))
                    .and_then(|v| v.as_str())
                    .is_some_and(|s| !s.is_empty())
                || delta
                    .get("tool_calls")
                    .and_then(|v| v.as_array())
                    .is_some_and(|arr| {
                        arr.iter().any(|tc| {
                            tc.get("function").is_some_and(|f| {
                                f.get("name")
                                    .and_then(|v| v.as_str())
                                    .is_some_and(|s| !s.is_empty())
                                    || f.get("arguments")
                                        .and_then(|v| v.as_str())
                                        .is_some_and(|s| !s.is_empty())
                            })
                        })
                    })
        });
        let text_has_token = choice
            .get("text")
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.is_empty());
        if delta_has_token || text_has_token {
            emitted = emitted.saturating_add(1);
        }
    }
    emitted
}

/// Linear-interpolated percentile matching Evalith's `percentile(values, pct)`.
pub fn linear_percentile(values: &[f64], pct: f64) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let mut ordered = values.to_vec();
    ordered.sort_by(|a, b| a.total_cmp(b));
    if ordered.len() == 1 {
        return Some(ordered[0]);
    }
    let rank = (pct / 100.0) * (ordered.len() - 1) as f64;
    let lo = rank.floor() as usize;
    let hi = rank.ceil() as usize;
    if lo == hi {
        return Some(ordered[lo]);
    }
    Some(ordered[lo] + (ordered[hi] - ordered[lo]) * (rank - lo as f64))
}

/// OpenAI-shaped SSE error frame emitted when a stream ends before `[DONE]`.
pub fn sse_error_frame(code: &str, message: &str) -> bytes::Bytes {
    let payload = serde_json::json!({
        "error": { "message": message, "type": "upstream_error", "code": code }
    });
    bytes::Bytes::from(format!("data: {payload}\n\n"))
}
