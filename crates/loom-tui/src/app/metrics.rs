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

    /// Finalize `output_tokens_per_sec` from the exact `turn_end` output
    /// token count over the model call duration. Missing usage only resets.
    pub(crate) fn finish_turn_generation_with_tokens(
        &mut self,
        output_tokens: Option<u64>,
        now: Instant,
    ) {
        if let Some(started_at) = self.turn_gen_started_at.take() {
            let elapsed = now.saturating_duration_since(started_at);
            if let Some(tokens) = output_tokens
                && tokens > 0
                && elapsed >= MIN_THROUGHPUT_WINDOW
            {
                self.output_tokens_per_sec = Some(tokens as f64 / elapsed.as_secs_f64());
            }
        }
        self.turn_streaming_chars = 0;
    }

    /// Reset turn-generation tracking without replacing the last rate.
    pub(crate) fn finish_turn_generation(&mut self) {
        self.finish_turn_generation_with_tokens(None, Instant::now());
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

    fn snapshot() -> Snapshot {
        Snapshot {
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
        }
    }

    fn test_state() -> AppState {
        let snap = snapshot();
        AppState::from_snapshot(&snap)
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
    fn throughput_tracks_streaming_estimate_and_turn_end_authoritative_tokens() {
        let mut state = test_state();
        let t0 = Instant::now();
        state.record_turn_generation_start(t0);
        // Too early to report.
        state.record_streaming_output_chars(40, t0 + Duration::from_millis(50));
        assert_eq!(state.output_tokens_per_sec, None);
        // 40 + 760 = 800 total chars (~200 estimated tokens) over 2s => 100 tok/s estimate.
        state.record_streaming_output_chars(760, t0 + Duration::from_secs(2));
        let est = state.output_tokens_per_sec.expect("streaming estimate");
        assert!((est - 100.0).abs() < 0.01, "est={est}");
        // TurnEnd authoritative 300 output tokens over the same 2s window => 150 tok/s.
        state.finish_turn_generation_with_tokens(Some(300), t0 + Duration::from_secs(2));
        let exact = state.output_tokens_per_sec.expect("final rate");
        assert!((exact - 150.0).abs() < 0.01, "exact={exact}");
        assert!(state.turn_gen_started_at.is_none());

        // After finishing, snapshot refresh must not overwrite the finalized rate.
        state.turn_gen_started_at = None;
        state.finish_turn_generation_with_tokens(Some(500), t0 + Duration::from_secs(4));
        assert!((state.output_tokens_per_sec.unwrap() - 150.0).abs() < 0.01);
    }

    #[test]
    fn turn_end_session_event_finalizes_throughput_and_reconnect_resets_it() {
        use loom_app_client::{SessionEvent, SessionEventParams, Usage};
        let mut state = test_state();
        let _ = state.handle_session_event(&SessionEventParams {
            session_id: state.session_id.clone(),
            log_epoch: 1,
            seq: 1,
            event_id: "ev-ts".to_string(),
            timestamp: 0,
            execution: None,
            frame: None,
            event: SessionEvent::TurnStart {
                turn_id: "t1".to_string(),
                index: 1,
            },
        });
        assert!(state.turn_gen_started_at.is_some());
        state.turn_gen_started_at = Some(Instant::now() - Duration::from_secs(2));
        let _ = state.handle_session_event(&SessionEventParams {
            session_id: state.session_id.clone(),
            log_epoch: 1,
            seq: 2,
            event_id: "ev-te".to_string(),
            timestamp: 0,
            execution: None,
            frame: None,
            event: SessionEvent::TurnEnd {
                turn_id: "t1".to_string(),
                index: 1,
                usage: Some(Usage {
                    output_tokens: 200,
                    ..Default::default()
                }),
                stop_reason: None,
                reason: None,
                context: None,
            },
        });
        let rate = state.output_tokens_per_sec.expect("TurnEnd finalized rate");
        assert!(
            rate > 50.0 && rate < 120.0,
            "expected ~100 tok/s, got {rate}"
        );
        assert!(state.turn_gen_started_at.is_none());

        state.output_tokens_per_sec = Some(77.0);
        let mut snapshot = snapshot();
        snapshot.seq = 10;
        state.apply_resync(&snapshot);
        assert_eq!(
            state.output_tokens_per_sec, None,
            "same-session resync resets stale tok/s"
        );

        state.output_tokens_per_sec = Some(88.0);
        state.apply_reloaded(&snapshot);
        assert_eq!(
            state.output_tokens_per_sec, None,
            "reload resets stale tok/s"
        );
    }
}
