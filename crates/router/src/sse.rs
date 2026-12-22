//! SSE response helpers and TPOT decode tracker for Nebula Router & Gateway.

const SSE_DECODE_LINE_CAP: usize = 64 * 1024;

/// Stateful SSE stream token counter and decode-phase timer for TPOT (Time Per
/// Output Token).
#[derive(Debug, Default)]
pub struct SseDecodeTracker {
    buf: Vec<u8>,
    first_token_at: Option<std::time::Instant>,
    decode_token_events: u32,
    reported_completion_tokens: Option<u32>,
}

impl SseDecodeTracker {
    pub fn feed(&mut self, chunk: &[u8]) {
        self.feed_at(chunk, std::time::Instant::now());
    }

    pub fn feed_at(&mut self, chunk: &[u8], now: std::time::Instant) {
        if chunk.is_empty() {
            return;
        }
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

/// OpenAI-shaped SSE error frame emitted when a stream ends before `[DONE]`.
pub fn sse_error_frame(code: &str, message: &str) -> bytes::Bytes {
    let payload = serde_json::json!({
        "error": { "message": message, "type": "upstream_error", "code": code }
    });
    bytes::Bytes::from(format!("data: {payload}\n\n"))
}
