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
    content_chunk_count: u64,
    usage_only_chunk_count: u64,
    reported_completion_tokens: Option<u32>,
    seen_done: bool,
    seen_valid_finish_reason: bool,
    seen_abort_finish_reason: bool,
    seen_error_event: bool,
    seen_protocol_terminal: bool,
    last_finish_reason: Option<String>,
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
    /// at least one content-bearing SSE frame after the first content frame.
    pub fn feed_at(&mut self, chunk: &[u8], now: std::time::Instant) -> Option<f64> {
        if chunk.is_empty() {
            return None;
        }
        let mut buf = std::mem::take(&mut self.buf);
        buf.extend_from_slice(chunk);
        let mut consumed = 0;
        let mut observed_gap: Option<f64> = None;
        while let Some(nl) = buf[consumed..].iter().position(|b| *b == b'\n') {
            let line = &buf[consumed..consumed + nl];
            if let Some(gap) = self.inspect_line(line, now) {
                observed_gap = Some(observed_gap.map(|m| m.max(gap)).unwrap_or(gap));
            }
            consumed += nl + 1;
        }
        buf.drain(..consumed);
        if buf.len() > SSE_DECODE_LINE_CAP {
            buf.clear();
        }
        self.buf = buf;
        observed_gap
    }

    fn inspect_line(&mut self, raw_line: &[u8], now: std::time::Instant) -> Option<f64> {
        let text = std::str::from_utf8(raw_line).ok()?;
        let trimmed = text.trim();
        if let Some(ev) = trimmed.strip_prefix("event:") {
            let ev_name = ev.trim();
            if ev_name.eq_ignore_ascii_case("message_stop")
                || ev_name.eq_ignore_ascii_case("response.completed")
            {
                self.seen_protocol_terminal = true;
            } else if ev_name.eq_ignore_ascii_case("error")
                || ev_name.eq_ignore_ascii_case("response.failed")
                || ev_name.eq_ignore_ascii_case("response.incomplete")
            {
                self.seen_error_event = true;
            }
            return None;
        }
        let rest = trimmed.strip_prefix("data:")?;
        let payload = rest.trim();
        if payload.is_empty() {
            return None;
        }
        if payload == "[DONE]" {
            self.seen_done = true;
            return None;
        }
        let val = serde_json::from_str::<serde_json::Value>(payload).ok()?;
        if has_error_payload(&val) {
            self.seen_error_event = true;
        }
        if let Some(ev_type) = val.get("type").and_then(|v| v.as_str()).map(str::trim) {
            if ev_type.eq_ignore_ascii_case("message_stop")
                || ev_type.eq_ignore_ascii_case("response.completed")
            {
                self.seen_protocol_terminal = true;
            } else if ev_type.eq_ignore_ascii_case("error")
                || ev_type.eq_ignore_ascii_case("response.failed")
                || ev_type.eq_ignore_ascii_case("response.incomplete")
            {
                self.seen_error_event = true;
            }
        }
        let has_usage = val.get("usage").is_some_and(|u| !u.is_null());
        if let Some(usage) = val.get("usage") {
            if let Some(n) = usage
                .get("completion_tokens")
                .or_else(|| usage.get("output_tokens"))
                .and_then(|v| v.as_u64())
            {
                self.reported_completion_tokens = Some(n.min(u32::MAX as u64) as u32);
            }
        }
        if let Some(choices) = val.get("choices").and_then(|c| c.as_array()) {
            for choice in choices {
                if let Some(reason) = choice
                    .get("finish_reason")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    self.record_finish_reason(reason);
                }
            }
        }
        if let Some(stop_reason) = val
            .get("delta")
            .and_then(|d| d.get("stop_reason"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            self.record_finish_reason(stop_reason);
        }
        let emitted = sse_frame_token_events(&val);
        if emitted > 0 {
            self.content_chunk_count = self.content_chunk_count.saturating_add(1);
            if self.first_token_at.is_none() {
                self.first_token_at = Some(now);
                self.last_token_at = Some(now);
                let after_first = emitted - 1;
                if after_first > 0 {
                    self.decode_token_events = self.decode_token_events.saturating_add(after_first);
                }
                return None;
            }
            self.decode_token_events = self.decode_token_events.saturating_add(emitted);
            let gap = self
                .last_token_at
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
        if has_usage {
            self.usage_only_chunk_count = self.usage_only_chunk_count.saturating_add(1);
        }
        None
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

    /// Number of SSE frames carrying content, reasoning, tool-call, or text deltas
    /// (strictly excludes usage-only and empty-delta frames).
    pub fn content_chunk_count(&self) -> u64 {
        self.content_chunk_count
    }

    /// True if at least one content-bearing SSE chunk was observed.
    pub fn has_content_chunks(&self) -> bool {
        self.content_chunk_count > 0
    }

    /// Number of SSE frames carrying a non-null `usage` payload without any content delta.
    pub fn usage_only_chunk_count(&self) -> u64 {
        self.usage_only_chunk_count
    }

    /// Completion/output tokens explicitly reported by SSE `usage` metadata (`None` if missing).
    pub fn reported_output_tokens(&self) -> Option<u64> {
        self.reported_completion_tokens.map(u64::from)
    }

    /// True when no SSE frame reported `usage.completion_tokens` / `usage.output_tokens`.
    pub fn missing_usage(&self) -> bool {
        self.reported_completion_tokens.is_none()
    }

    fn record_finish_reason(&mut self, reason: &str) {
        self.last_finish_reason = Some(reason.to_string());
        if is_abort_finish_reason(reason) {
            self.seen_abort_finish_reason = true;
        } else if is_valid_finish_reason(reason) {
            self.seen_valid_finish_reason = true;
        }
    }

    /// Explicitly mark a non-`[DONE]` protocol stream (e.g., Anthropic `message_stop`
    /// or Responses `response.completed`) as having reached its clean terminal event.
    pub fn mark_protocol_terminal(&mut self) {
        self.seen_protocol_terminal = true;
    }

    /// True when `data: [DONE]` was observed on the stream.
    pub fn seen_done(&self) -> bool {
        self.seen_done
    }

    /// True when any choice reported a non-empty `finish_reason`.
    pub fn seen_finish_reason(&self) -> bool {
        self.last_finish_reason.is_some()
    }

    /// True when a normal/non-abort `finish_reason` (e.g., `stop`, `length`, `tool_calls`) was seen.
    pub fn seen_valid_finish_reason(&self) -> bool {
        self.seen_valid_finish_reason
    }

    /// True when an explicit abort/error `finish_reason` was observed on any choice.
    pub fn seen_abort_finish_reason(&self) -> bool {
        self.seen_abort_finish_reason
    }

    /// True when an explicit SSE error frame or failed/incomplete protocol event was observed.
    pub fn seen_error_event(&self) -> bool {
        self.seen_error_event
    }

    /// Most recent non-empty `finish_reason` (or Anthropic `stop_reason`) observed on the stream.
    pub fn last_finish_reason(&self) -> Option<&str> {
        self.last_finish_reason.as_deref()
    }

    /// True when the SSE stream observed an abort/error `finish_reason` or an error event.
    ///
    /// Takes strict precedence over `data: [DONE]` or protocol terminal markers.
    pub fn stream_aborted(&self) -> bool {
        self.seen_abort_finish_reason || self.seen_error_event
    }

    /// True when the SSE stream terminated cleanly without abort/error markers.
    ///
    /// For OpenAI SSE (`/v1/chat/completions`, `/v1/completions`), requires `!stream_aborted() && seen_done`
    /// so `finish_reason="stop"` without `data: [DONE]` is rejected as incomplete.
    /// Non-`[DONE]` protocols (Anthropic `message_stop`, Responses `response.completed`) satisfy
    /// completion via `seen_protocol_terminal` / `mark_protocol_terminal()`.
    pub fn stream_completed(&self) -> bool {
        !self.stream_aborted() && (self.seen_done || self.seen_protocol_terminal)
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
        if self.content_chunk_count < 2 {
            return None;
        }
        let tokens = self.decode_tokens();
        if tokens == 0 {
            return None;
        }
        let decode_secs = end.saturating_duration_since(first_at).as_secs_f64();
        Some(decode_secs / (tokens as f64))
    }
}

fn is_abort_finish_reason(reason: &str) -> bool {
    matches!(
        reason.trim().to_ascii_lowercase().as_str(),
        "abort" | "aborted" | "error" | "cancelled" | "canceled" | "failed" | "timeout"
    )
}

fn is_valid_finish_reason(reason: &str) -> bool {
    matches!(
        reason.trim().to_ascii_lowercase().as_str(),
        "stop"
            | "length"
            | "tool_calls"
            | "content_filter"
            | "function_call"
            | "end_turn"
            | "max_tokens"
            | "tool_use"
    )
}

fn has_error_payload(val: &serde_json::Value) -> bool {
    match val.get("error") {
        None | Some(serde_json::Value::Null) | Some(serde_json::Value::Bool(false)) => false,
        Some(serde_json::Value::String(s)) => !s.trim().is_empty(),
        Some(_) => true,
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn tracker_golden_101_frame_stream_excludes_trailing_usage_only_frame() {
        let mut tracker = SseDecodeTracker::default();
        let t0 = Instant::now();
        let mut ts = t0 + Duration::from_millis(120);

        assert!(tracker
            .feed_at(
                b"data: {\"choices\":[{\"delta\":{\"content\":\"tok0\"}}]}\n\n",
                ts,
            )
            .is_none());

        let mut gaps_ms = vec![20u64; 98];
        gaps_ms.push(50);
        gaps_ms.push(200);
        for (idx, gap_ms) in gaps_ms.iter().enumerate() {
            ts += Duration::from_millis(*gap_ms);
            let frame =
                format!("data: {{\"choices\":[{{\"delta\":{{\"content\":\"t{idx}\"}}}}]}}\n\n");
            let observed = tracker.feed_at(frame.as_bytes(), ts).unwrap();
            assert!((observed * 1000.0 - *gap_ms as f64).abs() < 1e-6);
        }

        // Trailing usage-only frame + [DONE] arriving 500ms later MUST NOT count as content
        // or pollute inter-frame gap stats.
        let end_ts = ts + Duration::from_millis(500);
        assert!(tracker
            .feed_at(
                b"data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":32,\"completion_tokens\":101}}\n\ndata: [DONE]\n\n",
                end_ts,
            )
            .is_none());

        assert_eq!(tracker.content_chunk_count(), 101);
        assert!(tracker.has_content_chunks());
        assert_eq!(tracker.usage_only_chunk_count(), 1);
        assert!(!tracker.missing_usage());
        assert_eq!(tracker.reported_output_tokens(), Some(101));
        assert!(tracker.seen_done());
        assert!(tracker.seen_finish_reason());
        assert!(tracker.stream_completed());
        assert_eq!(tracker.chunk_gaps_secs().len(), 100);
        assert!((tracker.p99_sse_chunk_gap_secs().unwrap() * 1000.0 - 51.5).abs() < 1e-6);
        assert!((tracker.max_sse_chunk_gap_secs().unwrap() * 1000.0 - 200.0).abs() < 1e-6);
        assert!((tracker.finish_tpot_at(ts).unwrap() * 1000.0 - 22.1).abs() < 1e-6);
    }

    #[test]
    fn tracker_single_token_single_frame_has_zero_gaps_and_no_tpot() {
        let mut tracker = SseDecodeTracker::default();
        let t0 = Instant::now();
        let ts = t0 + Duration::from_millis(80);
        assert!(tracker
            .feed_at(
                b"data: {\"choices\":[{\"delta\":{\"content\":\"yes\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":1}}\n\ndata: [DONE]\n\n",
                ts,
            )
            .is_none());

        assert_eq!(tracker.content_chunk_count(), 1);
        assert!(tracker.has_content_chunks());
        assert_eq!(tracker.usage_only_chunk_count(), 0);
        assert!(!tracker.missing_usage());
        assert_eq!(tracker.reported_output_tokens(), Some(1));
        assert!(tracker.stream_completed());
        assert!(tracker.chunk_gaps_secs().is_empty());
        assert!(tracker.p99_sse_chunk_gap_secs().is_none());
        assert!(tracker.max_sse_chunk_gap_secs().is_none());
        assert!(tracker.finish_tpot_at(ts).is_none());
    }

    #[test]
    fn tracker_multi_token_single_sse_chunk_keeps_gaps_and_tpot_unobservable() {
        let mut tracker = SseDecodeTracker::default();
        let t0 = Instant::now();
        let ts = t0 + Duration::from_millis(120);
        assert!(tracker
            .feed_at(
                b"data: {\"choices\":[{\"delta\":{\"content\":\"one two three four five six seven eight nine ten\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":10}}\n\ndata: [DONE]\n\n",
                ts,
            )
            .is_none());

        assert_eq!(tracker.content_chunk_count(), 1);
        assert!(tracker.has_content_chunks());
        assert_eq!(tracker.usage_only_chunk_count(), 0);
        assert!(!tracker.missing_usage());
        assert_eq!(tracker.reported_output_tokens(), Some(10));
        assert!(tracker.stream_completed());
        assert!(tracker.chunk_gaps_secs().is_empty());
        assert!(tracker.p99_sse_chunk_gap_secs().is_none());
        assert!(tracker.max_sse_chunk_gap_secs().is_none());
        assert!(tracker.finish_tpot_at(ts).is_none());
    }

    #[test]
    fn tracker_usage_only_frame_is_not_counted_as_content_chunk() {
        let mut tracker = SseDecodeTracker::default();
        let t0 = Instant::now();
        assert!(tracker
            .feed_at(
                b"data: {\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5}}\n\ndata: [DONE]\n\n",
                t0 + Duration::from_millis(50),
            )
            .is_none());

        assert_eq!(tracker.content_chunk_count(), 0);
        assert!(!tracker.has_content_chunks());
        assert_eq!(tracker.usage_only_chunk_count(), 1);
        assert!(!tracker.missing_usage());
        assert_eq!(tracker.reported_output_tokens(), Some(5));
        assert!(tracker.stream_completed());
        assert!(tracker.p99_sse_chunk_gap_secs().is_none());
        assert!(tracker.max_sse_chunk_gap_secs().is_none());
        assert!(tracker
            .finish_tpot_at(t0 + Duration::from_millis(50))
            .is_none());
    }

    #[test]
    fn tracker_missing_usage_sets_flag_and_none_reported_tokens() {
        let mut tracker = SseDecodeTracker::default();
        let t0 = Instant::now();
        assert!(tracker
            .feed_at(
                b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}],\"usage\":null}\n\ndata: [DONE]\n\n",
                t0 + Duration::from_millis(40),
            )
            .is_none());

        assert_eq!(tracker.content_chunk_count(), 1);
        assert!(tracker.has_content_chunks());
        assert_eq!(tracker.usage_only_chunk_count(), 0);
        assert!(tracker.missing_usage());
        assert_eq!(tracker.reported_output_tokens(), None);
        assert!(tracker.stream_completed());
    }

    #[test]
    fn tracker_incomplete_stream_without_done_or_finish_reason_is_not_completed() {
        let mut tracker = SseDecodeTracker::default();
        let t0 = Instant::now();
        assert!(tracker
            .feed_at(
                b"data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n",
                t0 + Duration::from_millis(30),
            )
            .is_none());
        let gap = tracker
            .feed_at(
                b"data: {\"choices\":[{\"delta\":{\"content\":\" cut\"}}]}\n\n",
                t0 + Duration::from_millis(60),
            )
            .unwrap();
        assert!((gap - 0.03).abs() < 1e-6);

        assert_eq!(tracker.content_chunk_count(), 2);
        assert!(!tracker.seen_done());
        assert!(!tracker.seen_finish_reason());
        assert!(!tracker.stream_aborted());
        assert!(!tracker.stream_completed());
    }

    #[test]
    fn r29_aborted_finish_reason_error_event_missing_done_and_protocol_terminals() {
        let t0 = Instant::now();
        let ts = t0 + Duration::from_millis(50);

        // 1. finish_reason="stop" + [DONE] -> completed, not aborted.
        let mut ok_tracker = SseDecodeTracker::default();
        ok_tracker.feed_at(
            b"data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":1}}\n\ndata: [DONE]\n\n",
            ts,
        );
        assert!(ok_tracker.seen_done());
        assert!(ok_tracker.seen_valid_finish_reason());
        assert!(!ok_tracker.seen_abort_finish_reason());
        assert_eq!(ok_tracker.last_finish_reason(), Some("stop"));
        assert!(!ok_tracker.stream_aborted());
        assert!(ok_tracker.stream_completed());

        // 2. Abort/error finish_reasons + [DONE] -> stream_aborted takes strict precedence!
        for reason in [
            "abort",
            "aborted",
            "error",
            "cancelled",
            "canceled",
            "failed",
            "timeout",
            "ABORT",
            "Cancelled",
        ] {
            let mut tr = SseDecodeTracker::default();
            let payload = format!(
                "data: {{\"choices\":[{{\"delta\":{{\"content\":\"ok\"}},\"finish_reason\":\"{reason}\"}}],\"usage\":{{\"prompt_tokens\":10,\"completion_tokens\":1}}}}\n\ndata: [DONE]\n\n"
            );
            tr.feed_at(payload.as_bytes(), ts);
            assert!(tr.seen_done(), "reason={reason}");
            assert!(tr.seen_abort_finish_reason(), "reason={reason}");
            assert!(!tr.seen_valid_finish_reason(), "reason={reason}");
            assert_eq!(tr.last_finish_reason(), Some(reason));
            assert!(tr.stream_aborted(), "reason={reason}");
            assert!(!tr.stream_completed(), "reason={reason}");
        }

        // 3. finish_reason="stop" WITHOUT data: [DONE] -> incomplete (NOT completed!).
        let mut missing_done = SseDecodeTracker::default();
        missing_done.feed_at(
            b"data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":1}}\n\n",
            ts,
        );
        assert!(!missing_done.seen_done());
        assert!(missing_done.seen_valid_finish_reason());
        assert!(!missing_done.stream_aborted());
        assert!(!missing_done.stream_completed());

        // 4. Top-level JSON "error" object even followed by [DONE] -> stream_aborted!
        let mut err_tracker = SseDecodeTracker::default();
        err_tracker.feed_at(
            b"data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\ndata: {\"error\":{\"message\":\"engine abort\",\"type\":\"upstream_error\"}}\n\ndata: [DONE]\n\n",
            ts,
        );
        assert!(err_tracker.seen_done());
        assert!(err_tracker.seen_error_event());
        assert!(err_tracker.stream_aborted());
        assert!(!err_tracker.stream_completed());

        // 5. All valid finish reasons + [DONE] complete cleanly.
        for reason in [
            "stop",
            "length",
            "tool_calls",
            "content_filter",
            "function_call",
            "end_turn",
            "max_tokens",
            "tool_use",
        ] {
            let mut tr = SseDecodeTracker::default();
            let payload = format!(
                "data: {{\"choices\":[{{\"delta\":{{\"content\":\"ok\"}},\"finish_reason\":\"{reason}\"}}],\"usage\":{{\"prompt_tokens\":10,\"completion_tokens\":1}}}}\n\ndata: [DONE]\n\n"
            );
            tr.feed_at(payload.as_bytes(), ts);
            assert!(tr.seen_valid_finish_reason(), "reason={reason}");
            assert!(!tr.stream_aborted(), "reason={reason}");
            assert!(tr.stream_completed(), "reason={reason}");
        }

        // 6. Protocol-aware non-[DONE] terminal events: Anthropic message_stop & Responses completed.
        let mut anth_ok = SseDecodeTracker::default();
        anth_ok.feed_at(
            b"event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
            ts,
        );
        assert!(!anth_ok.seen_done());
        assert!(anth_ok.seen_valid_finish_reason());
        assert!(!anth_ok.stream_aborted());
        assert!(anth_ok.stream_completed());

        let mut resp_ok = SseDecodeTracker::default();
        resp_ok.feed_at(
            b"data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\"}}\n\n",
            ts,
        );
        assert!(!resp_ok.seen_done());
        assert!(!resp_ok.stream_aborted());
        assert!(resp_ok.stream_completed());

        // 7. Protocol error/failed/incomplete events mark stream_aborted even with terminal marker.
        for bad_ev in [
            b"event: error\ndata: {\"type\":\"error\",\"error\":{\"message\":\"boom\"}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n".as_slice(),
            b"data: {\"type\":\"response.failed\",\"response\":{\"id\":\"resp_2\"}}\n\ndata: [DONE]\n\n".as_slice(),
            b"data: {\"type\":\"response.incomplete\",\"response\":{\"id\":\"resp_3\"}}\n\ndata: [DONE]\n\n".as_slice(),
        ] {
            let mut tr = SseDecodeTracker::default();
            tr.feed_at(bad_ev, ts);
            assert!(tr.stream_aborted());
            assert!(!tr.stream_completed());
        }

        // 8. Explicit mark_protocol_terminal() respects stream_aborted precedence.
        let mut manual = SseDecodeTracker::default();
        manual.mark_protocol_terminal();
        assert!(manual.stream_completed());
        manual.feed_at(b"data: {\"error\":{\"message\":\"late error\"}}\n\n", ts);
        assert!(manual.stream_aborted());
        assert!(!manual.stream_completed());
    }
}
