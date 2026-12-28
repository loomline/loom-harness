//! Deterministic frame coalescing for terminal redraw throttling.

use std::time::Duration;

/// Coalesces redraw requests and enforces a minimum interval between frames.
///
/// Timestamps are logical `Duration` values supplied by the caller, so the
/// state machine is independent of wall-clock time and easy to test.
#[derive(Debug, Clone)]
pub struct FrameCoalescer {
    min_interval: Duration,
    last_frame: Option<Duration>,
    pending: Option<Duration>,
}

impl FrameCoalescer {
    /// Create a coalescer that enforces `min_interval` between drawn frames.
    pub fn new(min_interval: Duration) -> Self {
        Self {
            min_interval,
            last_frame: None,
            pending: None,
        }
    }

    /// Request a frame no earlier than `max(now, last_frame + min_interval)`.
    ///
    /// Returns the earliest pending deadline; repeated requests keep the
    /// earliest deadline so bursts collapse into one scheduled frame.
    pub fn request(&mut self, now: Duration) -> Option<Duration> {
        let candidate = match self.last_frame {
            Some(last) => now.max(last.saturating_add(self.min_interval)),
            None => now,
        };
        let deadline = match self.pending {
            Some(pending) => pending.min(candidate),
            None => candidate,
        };
        self.pending = Some(deadline);
        Some(deadline)
    }

    /// Request an immediate frame, bypassing the throttle for user input.
    ///
    /// The deadline is due at `now`; `last_frame` is not updated until the
    /// frame is actually taken.
    pub fn request_immediate(&mut self, now: Duration) -> Duration {
        self.request_at(now)
    }

    /// Schedule a frame at `target`, preserving any earlier pending deadline.
    pub fn request_at(&mut self, target: Duration) -> Duration {
        let deadline = match self.pending {
            Some(pending) => pending.min(target),
            None => target,
        };
        self.pending = Some(deadline);
        deadline
    }

    /// Consume a pending frame if its deadline is at or before `now`.
    ///
    /// On success `last_frame` becomes `now` and the pending deadline clears.
    pub fn take_due(&mut self, now: Duration) -> bool {
        match self.pending {
            Some(deadline) if deadline <= now => {
                self.pending = None;
                self.last_frame = Some(now);
                true
            }
            _ => false,
        }
    }

    /// Deadline of the pending frame, if any.
    pub fn next_deadline(&self) -> Option<Duration> {
        self.pending
    }

    /// Whether a frame is currently scheduled.
    pub fn is_pending(&self) -> bool {
        self.pending.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::FrameCoalescer;
    use std::time::Duration;

    const MS: fn(u64) -> Duration = Duration::from_millis;

    #[test]
    fn burst_requests_coalesce_to_earliest_deadline() {
        let mut coalescer = FrameCoalescer::new(MS(100));
        assert_eq!(coalescer.request(MS(0)), Some(MS(0)));
        assert!(coalescer.is_pending());
        assert_eq!(coalescer.request(MS(5)), Some(MS(0)));
        assert_eq!(coalescer.request(MS(20)), Some(MS(0)));
        assert_eq!(coalescer.next_deadline(), Some(MS(0)));
    }

    #[test]
    fn min_interval_enforced_after_draw() {
        let mut coalescer = FrameCoalescer::new(MS(100));
        assert_eq!(coalescer.request(MS(900)), Some(MS(900)));
        assert!(coalescer.take_due(MS(1000)));
        assert!(!coalescer.is_pending());
        assert_eq!(coalescer.next_deadline(), None);

        assert_eq!(coalescer.request(MS(1010)), Some(MS(1100)));
        assert!(!coalescer.take_due(MS(1099)));
        assert!(coalescer.is_pending());
        assert!(coalescer.take_due(MS(1100)));
        assert!(!coalescer.is_pending());

        assert_eq!(coalescer.request(MS(1250)), Some(MS(1250)));
    }

    #[test]
    fn immediate_request_preempts_throttle_without_moving_last_frame() {
        let mut coalescer = FrameCoalescer::new(MS(100));
        assert_eq!(coalescer.request(MS(900)), Some(MS(900)));
        assert!(coalescer.take_due(MS(1000)));

        assert_eq!(coalescer.request_immediate(MS(1010)), MS(1010));
        assert!(coalescer.is_pending());
        assert_eq!(coalescer.next_deadline(), Some(MS(1010)));
        assert!(!coalescer.take_due(MS(1009)));

        assert!(coalescer.take_due(MS(1010)));
        assert!(!coalescer.is_pending());
        // last_frame is now 1010, so the next throttled deadline is 1110.
        assert_eq!(coalescer.request(MS(1011)), Some(MS(1110)));
    }

    #[test]
    fn immediate_request_keeps_earlier_pending_deadline() {
        let mut coalescer = FrameCoalescer::new(MS(100));
        assert_eq!(coalescer.request(MS(0)), Some(MS(0)));
        assert_eq!(coalescer.request_immediate(MS(10)), MS(0));
        assert_eq!(coalescer.next_deadline(), Some(MS(0)));
    }

    #[test]
    fn repeated_take_due_returns_false_without_new_requests() {
        let mut coalescer = FrameCoalescer::new(MS(50));
        assert!(!coalescer.take_due(MS(0)));
        assert_eq!(coalescer.request(MS(10)), Some(MS(10)));
        assert!(coalescer.take_due(MS(10)));
        assert!(!coalescer.take_due(MS(10)));
        assert!(!coalescer.take_due(MS(1000)));
        assert!(!coalescer.is_pending());
    }

    #[test]
    fn immediate_request_without_previous_frame_is_due_now() {
        let mut coalescer = FrameCoalescer::new(MS(100));
        assert_eq!(coalescer.request_immediate(MS(42)), MS(42));
        assert!(coalescer.take_due(MS(42)));
    }
}
