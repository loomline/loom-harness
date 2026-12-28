//! Activity elapsed timer and live/recent output throughput (`tok/s`) tracking.

use std::time::{Duration, Instant};

use super::effects::Activity;
use super::state::AppState;

/// Minimum elapsed time before displaying a live streaming `tok/s` estimate.
const MIN_THROUGHPUT_WINDOW: Duration = Duration::from_millis(100);
/// Approximate characters per token used for live streaming throughput before
/// authoritative usage counts arrive.
const ESTIMATED_CHARS_PER_TOKEN: f64 = 4.0;

impl AppState {
    /// Update `activity` and maintain `activity_started_at` across busy/idle
    /// transitions.
    pub(crate) fn set_activity(&mut self, activity: Activity) {
        self.set_activity_at(activity, Instant::now());
    }

    pub(crate) fn set_activity_at(&mut self, activity: Activity, now: Instant) {
        let was_busy = self.activity.is_busy();
        let is_busy = activity.is_busy();
        self.activity = activity;
        if !is_busy {
            self.activity_started_at = None;
        } else if !was_busy || self.activity_started_at.is_none() {
            self.activity_started_at = Some(now);
        }
    }

    /// Record the start of a new model generation turn for `tok/s` tracking.
    pub(crate) fn record_turn_generation_start(&mut self, now: Instant) {
        self.turn_gen_started_at = Some(now);
        self.turn_streaming_chars = 0;
        self.turn_output_tokens_baseline = self.usage.as_ref().map_or(0, |u| u.output_tokens);
    }

    /// Record streamed output characters from a `MessageDelta` event.
    pub(crate) fn record_message_delta(
        &mut self,
        delta: &loom_protocol::MessageDelta,
        now: Instant,
    ) {
        let chars = match delta {
            loom_protocol::MessageDelta::TextDelta { delta, .. }
            | loom_protocol::MessageDelta::ThinkingDelta { delta, .. } => delta.chars().count(),
            _ => 0,
        };
        self.record_streaming_output_chars(chars, now);
    }

    /// Accumulate streamed output characters and update the live `tok/s`
    /// estimate when a meaningful window has elapsed.
    pub(crate) fn record_streaming_output_chars(&mut self, chars: usize, now: Instant) {
        if chars == 0 {
            return;
        }
        let started_at = *self.turn_gen_started_at.get_or_insert(now);
        self.turn_streaming_chars = self.turn_streaming_chars.saturating_add(chars);
        let elapsed = now.saturating_duration_since(started_at);
        if elapsed >= MIN_THROUGHPUT_WINDOW {
            let estimated_tokens = self.turn_streaming_chars as f64 / ESTIMATED_CHARS_PER_TOKEN;
            self.output_tokens_per_sec = Some(estimated_tokens / elapsed.as_secs_f64());
        }
    }

    /// Finalize `output_tokens_per_sec` from authoritative snapshot output
    /// token counters when they advanced since the turn started.
    pub(crate) fn record_authoritative_output_tokens(&mut self, output_tokens: u64, now: Instant) {
        let Some(started_at) = self.turn_gen_started_at else {
            return;
        };
        let delta = output_tokens.saturating_sub(self.turn_output_tokens_baseline);
        if delta == 0 {
            return;
        }
        let elapsed = now.saturating_duration_since(started_at);
        if elapsed >= MIN_THROUGHPUT_WINDOW {
            self.output_tokens_per_sec = Some(delta as f64 / elapsed.as_secs_f64());
            self.turn_output_tokens_baseline = output_tokens;
        }
    }

    /// Reset turn-generation tracking when the turn completes.
    pub(crate) fn finish_turn_generation(&mut self) {
        self.turn_gen_started_at = None;
        self.turn_streaming_chars = 0;
    }

    /// Elapsed whole seconds since the current busy activity began.
    pub(crate) fn activity_elapsed_secs(&self, now: Instant) -> Option<u64> {
        if !self.activity.is_busy() {
            return None;
        }
        let started = self.activity_started_at?;
        Some(now.saturating_duration_since(started).as_secs())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use loom_app_client::{SessionInfo, SessionStatus, Snapshot};

    fn test_state() -> AppState {
        AppState::from_snapshot(&Snapshot {
            session_id: "s1".to_string(),
            log_epoch: 1,
            seq: 0,
            commit_seq: Default::default(),
            writer_epoch: 0,
            branch_id: None,
            head: None,
            status: SessionStatus::Idle,
            pause_reason: None,
            resumable: false,
            subsession: None,
            subsessions: Vec::new(),
            active_turn: None,
            active_work: None,
            tasks: Vec::new(),
            info: SessionInfo::default(),
            messages: Vec::new(),
            history_cursor: None,
            pending_interactions: Vec::new(),
            pending_ui_prompt_count: 0,
            pending_extension_ui: Vec::new(),
            usage: None,
            extension_states: Vec::new(),
            ui_descriptors: Vec::new(),
            ui_render_descriptors: Vec::new(),
            ui_resources: Vec::new(),
            themes: Vec::new(),
            queued_inputs: Vec::new(),
            diagnostics: Vec::new(),
        })
    }

    #[test]
    fn activity_timer_tracks_busy_duration_and_resets_when_idle() {
        let mut state = test_state();
        let t0 = Instant::now();
        assert_eq!(state.activity_elapsed_secs(t0), None);
        state.set_activity_at(Activity::Working, t0);
        assert_eq!(
            state.activity_elapsed_secs(t0 + Duration::from_secs(5)),
            Some(5)
        );
        state.set_activity_at(Activity::Compacting, t0 + Duration::from_secs(6));
        // Transitioning between busy states preserves the original start instant.
        assert_eq!(
            state.activity_elapsed_secs(t0 + Duration::from_secs(8)),
            Some(8)
        );
        state.set_activity_at(Activity::Idle, t0 + Duration::from_secs(9));
        assert_eq!(
            state.activity_elapsed_secs(t0 + Duration::from_secs(10)),
            None
        );
    }

    #[test]
    fn throughput_tracks_streaming_estimate_and_authoritative_tokens() {
        let mut state = test_state();
        let t0 = Instant::now();
        state.record_turn_generation_start(t0);
        // Too early to report.
        state.record_streaming_output_chars(40, t0 + Duration::from_millis(50));
        assert_eq!(state.output_tokens_per_sec, None);
        // 400 chars (~100 tokens) over 2s => 50 tok/s.
        state.record_streaming_output_chars(360, t0 + Duration::from_secs(2));
        let est = state.output_tokens_per_sec.expect("streaming estimate");
        assert!((est - 50.0).abs() < 0.01, "est={est}");
        // Authoritative 120 tokens over 2s => 60 tok/s.
        state.record_authoritative_output_tokens(120, t0 + Duration::from_secs(2));
        let exact = state.output_tokens_per_sec.expect("authoritative rate");
        assert!((exact - 60.0).abs() < 0.01, "exact={exact}");
    }
}
