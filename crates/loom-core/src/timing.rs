//! Pure, zero-I/O critical-path timing breakdown for agent turns.
//!
//! Measurements use monotonic [`std::time::Instant`] and emit structured
//! `tracing::debug!` events under [`TIMING_TARGET`] (`"loom::timing"`).
//! Libraries never install a tracing subscriber; hosts choose whether to
//! subscribe and export these fields.

use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// Tracing target used for structured critical-path timing events.
pub const TIMING_TARGET: &str = "loom::timing";

/// Convert a [`Duration`] to milliseconds with saturating conversion.
#[inline]
pub fn duration_ms(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// Return monotonic milliseconds elapsed since `started` (saturating).
#[inline]
pub fn elapsed_ms(started: Instant) -> u64 {
    duration_ms(started.elapsed())
}

/// Monotonic critical-path duration breakdown for one agent turn.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnTiming {
    /// Time from provider request start to the first streamed content or tool
    /// delta, or to the terminal assistant message when no delta preceded it.
    /// `None` when the attempt failed, ended, or was cancelled before output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttft_ms: Option<u64>,
    /// Total provider stream duration accumulated across attempts in the turn.
    pub stream_ms: u64,
    /// Sequential tool-batch preflight duration (coercion, schema validation,
    /// `before_tool_call` hooks, and permission gate).
    pub preflight_ms: u64,
    /// Tool-batch execution duration after preflight completes.
    pub tool_exec_ms: u64,
    /// Session persistence I/O duration recorded by the runtime host.
    pub session_io_ms: u64,
}

impl TurnTiming {
    /// Accumulate a provider stream attempt into this breakdown.
    ///
    /// Keeps the first recorded `ttft_ms` and clamps it to `stream_ms` so the
    /// invariant `ttft_ms <= stream_ms` always holds.
    #[inline]
    pub fn record_stream(&mut self, ttft_ms: Option<u64>, stream_ms: u64) {
        if let Some(ttft) = ttft_ms
            && self.ttft_ms.is_none()
        {
            self.ttft_ms = Some(ttft.min(stream_ms));
        }
        self.stream_ms = self.stream_ms.saturating_add(stream_ms);
    }

    /// Accumulate sequential tool-batch preflight duration.
    #[inline]
    pub fn record_preflight(&mut self, preflight_ms: u64) {
        self.preflight_ms = self.preflight_ms.saturating_add(preflight_ms);
    }

    /// Accumulate tool-batch execution duration.
    #[inline]
    pub fn record_tool_exec(&mut self, tool_exec_ms: u64) {
        self.tool_exec_ms = self.tool_exec_ms.saturating_add(tool_exec_ms);
    }

    /// Accumulate session persistence I/O duration.
    #[inline]
    pub fn record_session_io(&mut self, session_io_ms: u64) {
        self.session_io_ms = self.session_io_ms.saturating_add(session_io_ms);
    }

    /// Merge another [`TurnTiming`] into `self` with saturating addition.
    #[inline]
    pub fn merge(&mut self, other: &TurnTiming) {
        if let Some(ttft) = other.ttft_ms
            && self.ttft_ms.is_none()
        {
            self.ttft_ms = Some(ttft.min(other.stream_ms));
        }
        self.stream_ms = self.stream_ms.saturating_add(other.stream_ms);
        self.preflight_ms = self.preflight_ms.saturating_add(other.preflight_ms);
        self.tool_exec_ms = self.tool_exec_ms.saturating_add(other.tool_exec_ms);
        self.session_io_ms = self.session_io_ms.saturating_add(other.session_io_ms);
    }

    /// Emit a structured `debug` event on [`TIMING_TARGET`].
    ///
    /// Zero allocation occurs when `debug` tracing is disabled for the target.
    #[inline]
    pub fn emit_turn(&self, turn: usize, session_id: &str, invocation_id: &str) {
        tracing::debug!(
            target: TIMING_TARGET,
            turn,
            session_id,
            invocation_id,
            ttft_ms = self.ttft_ms,
            stream_ms = self.stream_ms,
            preflight_ms = self.preflight_ms,
            tool_exec_ms = self.tool_exec_ms,
            session_io_ms = self.session_io_ms,
            "turn critical-path timing"
        );
    }
}

/// Monotonic timer measuring TTFT and total stream duration for one model
/// stream attempt.
#[derive(Debug, Clone, Copy)]
pub struct StreamTimer {
    started: Instant,
    ttft_ms: Option<u64>,
}

impl StreamTimer {
    /// Start timing at provider request start.
    #[inline]
    pub fn start() -> Self {
        Self {
            started: Instant::now(),
            ttft_ms: None,
        }
    }

    /// Record the time to first content/tool token if not already recorded.
    #[inline]
    pub fn mark_first_token(&mut self) {
        if self.ttft_ms.is_none() {
            self.ttft_ms = Some(elapsed_ms(self.started));
        }
    }

    /// Consume the timer and return `(ttft_ms, stream_ms)`.
    ///
    /// Any recorded `ttft_ms` is guaranteed to satisfy `ttft_ms <= stream_ms`.
    #[inline]
    pub fn finish(self) -> (Option<u64>, u64) {
        let stream_ms = elapsed_ms(self.started);
        let ttft_ms = self.ttft_ms.map(|ttft| ttft.min(stream_ms));
        (ttft_ms, stream_ms)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_stream_preserves_first_ttft_and_clamps_to_stream_ms() {
        let mut timing = TurnTiming::default();
        assert_eq!(timing.ttft_ms, None);
        assert_eq!(timing.stream_ms, 0);

        timing.record_stream(None, 25);
        assert_eq!(timing.ttft_ms, None);
        assert_eq!(timing.stream_ms, 25);

        // Defensive clamp when an attempt reports ttft > stream.
        timing.record_stream(Some(90), 40);
        assert_eq!(timing.ttft_ms, Some(40));
        assert_eq!(timing.stream_ms, 65);

        // Subsequent attempts accumulate stream_ms without overwriting ttft_ms.
        timing.record_stream(Some(10), 35);
        assert_eq!(timing.ttft_ms, Some(40));
        assert_eq!(timing.stream_ms, 100);
        assert!(timing.ttft_ms.unwrap() <= timing.stream_ms);
    }

    #[test]
    fn merge_and_saturating_accumulation_preserve_bounds() {
        let mut a = TurnTiming::default();
        a.record_preflight(u64::MAX - 2);
        a.record_preflight(10);
        assert_eq!(a.preflight_ms, u64::MAX);

        let mut b = TurnTiming::default();
        b.record_stream(Some(15), 50);
        b.record_tool_exec(30);
        b.record_session_io(12);

        a.merge(&b);
        assert_eq!(a.ttft_ms, Some(15));
        assert_eq!(a.stream_ms, 50);
        assert_eq!(a.tool_exec_ms, 30);
        assert_eq!(a.session_io_ms, 12);

        let json = serde_json::to_string(&a).unwrap();
        let roundtrip: TurnTiming = serde_json::from_str(&json).unwrap();
        assert_eq!(roundtrip, a);
    }

    #[test]
    fn none_ttft_is_omitted_from_json() {
        let timing = TurnTiming::default();
        let json = serde_json::to_value(timing).unwrap();
        assert!(json.get("ttft_ms").is_none());
        assert_eq!(json["stream_ms"], 0);
        assert_eq!(json["preflight_ms"], 0);
        assert_eq!(json["tool_exec_ms"], 0);
        assert_eq!(json["session_io_ms"], 0);
    }

    #[test]
    fn duration_ms_saturates_large_durations() {
        assert_eq!(duration_ms(Duration::from_millis(42)), 42);
        assert_eq!(duration_ms(Duration::MAX), u64::MAX);
    }

    #[test]
    fn stream_timer_records_monotonic_ttft_bounded_by_stream_ms() {
        let mut timer = StreamTimer::start();
        std::thread::sleep(Duration::from_millis(2));
        timer.mark_first_token();
        std::thread::sleep(Duration::from_millis(2));
        let (ttft_ms, stream_ms) = timer.finish();
        let ttft = ttft_ms.expect("ttft should be recorded");
        assert!(ttft <= stream_ms, "ttft {ttft} > stream {stream_ms}");
    }

    #[test]
    fn stream_timer_without_first_token_returns_none_ttft() {
        let timer = StreamTimer::start();
        std::thread::sleep(Duration::from_millis(1));
        let (ttft_ms, _stream_ms) = timer.finish();
        assert_eq!(ttft_ms, None);
    }
}
