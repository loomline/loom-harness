//! Deterministic frame coalescing for terminal redraw throttling.

use std::time::Duration;

/// Minimum interval between throttled frames (120 FPS).
pub const MIN_FRAME_INTERVAL: Duration = Duration::from_micros(8_333);
/// Queue depth that shifts adaptive chunking from `Smooth` to `CatchUp`.
pub const CATCH_UP_ENTER_DEPTH: usize = 8;
/// Oldest queued item age that shifts adaptive chunking into `CatchUp`.
pub const CATCH_UP_ENTER_AGE: Duration = Duration::from_millis(120);
/// Queue depth required (together with [`CATCH_UP_EXIT_AGE`]) to leave
/// `CatchUp`.
pub const CATCH_UP_EXIT_DEPTH: usize = 2;
/// Oldest queued item age required (together with [`CATCH_UP_EXIT_DEPTH`]) to
/// leave `CatchUp`.
pub const CATCH_UP_EXIT_AGE: Duration = Duration::from_millis(40);
/// Continuous calm duration required before returning from `CatchUp` to
/// `Smooth`, preventing gear flapping under bursty streams.
pub const CATCH_UP_EXIT_HOLD: Duration = Duration::from_millis(250);
/// Queue depth that bypasses gradual batching and flushes the full backlog.
pub const SEVERE_BACKLOG_DEPTH: usize = 64;
/// Oldest queued item age that bypasses gradual batching and flushes the full
/// backlog.
pub const SEVERE_BACKLOG_AGE: Duration = Duration::from_millis(300);

/// Operating gear for adaptive streaming chunk draining.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ChunkingGear {
    /// Normal cadence: release one line/unit per tick.
    #[default]
    Smooth,
    /// High-backlog cadence: drain batches to shed lag promptly.
    CatchUp,
}

/// Drain decision emitted by [`AdaptiveChunkingPolicy::evaluate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChunkDrainPlan {
    /// Active gear after evaluating the queue snapshot.
    pub gear: ChunkingGear,
    /// Number of queued units to drain on this tick.
    pub drain_count: usize,
    /// True when severe backlog bypassed gradual draining.
    pub flush_all: bool,
}

/// Two-gear adaptive chunking policy with exit hysteresis and severe-backlog
/// flush bypass.
///
/// Timestamps are caller-supplied logical `Duration` values so transitions are
/// deterministic and testable without sleeping.
#[derive(Debug, Clone, Default)]
pub struct AdaptiveChunkingPolicy {
    gear: ChunkingGear,
    calm_since: Option<Duration>,
}

impl AdaptiveChunkingPolicy {
    /// Create a policy starting in [`ChunkingGear::Smooth`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Current operating gear.
    pub fn gear(&self) -> ChunkingGear {
        self.gear
    }

    /// Reset to [`ChunkingGear::Smooth`] and clear any exit-hysteresis timer.
    pub fn reset(&mut self) {
        self.gear = ChunkingGear::Smooth;
        self.calm_since = None;
    }

    /// Evaluate the current queue depth and oldest queued item age at logical
    /// timestamp `now`, returning how many units to drain this tick.
    pub fn evaluate(
        &mut self,
        queue_depth: usize,
        oldest_age: Duration,
        now: Duration,
    ) -> ChunkDrainPlan {
        if queue_depth >= SEVERE_BACKLOG_DEPTH || oldest_age >= SEVERE_BACKLOG_AGE {
            self.gear = ChunkingGear::CatchUp;
            self.calm_since = None;
            return ChunkDrainPlan {
                gear: ChunkingGear::CatchUp,
                drain_count: queue_depth,
                flush_all: true,
            };
        }

        match self.gear {
            ChunkingGear::Smooth => {
                if queue_depth >= CATCH_UP_ENTER_DEPTH || oldest_age >= CATCH_UP_ENTER_AGE {
                    self.gear = ChunkingGear::CatchUp;
                    self.calm_since = None;
                }
            }
            ChunkingGear::CatchUp => {
                if queue_depth <= CATCH_UP_EXIT_DEPTH && oldest_age <= CATCH_UP_EXIT_AGE {
                    let since = *self.calm_since.get_or_insert(now);
                    if now.saturating_sub(since) >= CATCH_UP_EXIT_HOLD {
                        self.gear = ChunkingGear::Smooth;
                        self.calm_since = None;
                    }
                } else {
                    self.calm_since = None;
                }
            }
        }

        let drain_count = if queue_depth == 0 {
            0
        } else {
            match self.gear {
                ChunkingGear::Smooth => 1,
                ChunkingGear::CatchUp => (queue_depth / 2).max(4).min(queue_depth),
            }
        };

        ChunkDrainPlan {
            gear: self.gear,
            drain_count,
            flush_all: false,
        }
    }
}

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

    #[test]
    fn min_frame_interval_matches_120_fps_coalescing() {
        use super::MIN_FRAME_INTERVAL;
        assert_eq!(MIN_FRAME_INTERVAL, Duration::from_micros(8_333));
        let mut coalescer = FrameCoalescer::new(MIN_FRAME_INTERVAL);
        assert_eq!(coalescer.request(MS(0)), Some(MS(0)));
        assert!(coalescer.take_due(MS(0)));
        let next = coalescer.request(MS(2)).expect("throttled deadline");
        assert_eq!(next, MIN_FRAME_INTERVAL);
        assert!(!coalescer.take_due(MS(8)));
        assert!(coalescer.take_due(MIN_FRAME_INTERVAL));
    }

    #[test]
    fn adaptive_chunking_enters_catch_up_on_depth_or_age() {
        use super::{
            AdaptiveChunkingPolicy, CATCH_UP_ENTER_AGE, CATCH_UP_ENTER_DEPTH, ChunkingGear,
        };

        let mut by_depth = AdaptiveChunkingPolicy::new();
        assert_eq!(by_depth.gear(), ChunkingGear::Smooth);
        let calm = by_depth.evaluate(CATCH_UP_ENTER_DEPTH - 1, MS(10), MS(0));
        assert_eq!(calm.gear, ChunkingGear::Smooth);
        assert_eq!(calm.drain_count, 1);
        assert!(!calm.flush_all);

        let burst = by_depth.evaluate(CATCH_UP_ENTER_DEPTH, MS(10), MS(10));
        assert_eq!(burst.gear, ChunkingGear::CatchUp);
        assert_eq!(burst.drain_count, 4);
        assert!(!burst.flush_all);

        let mut by_age = AdaptiveChunkingPolicy::new();
        let aged = by_age.evaluate(3, CATCH_UP_ENTER_AGE, MS(20));
        assert_eq!(aged.gear, ChunkingGear::CatchUp);
        assert_eq!(aged.drain_count, 3);
        assert!(!aged.flush_all);
    }

    #[test]
    fn adaptive_chunking_exit_hysteresis_requires_sustained_calm() {
        use super::{
            AdaptiveChunkingPolicy, CATCH_UP_EXIT_AGE, CATCH_UP_EXIT_DEPTH, CATCH_UP_EXIT_HOLD,
            ChunkingGear,
        };

        let mut policy = AdaptiveChunkingPolicy::new();
        let _ = policy.evaluate(10, MS(50), MS(0));
        assert_eq!(policy.gear(), ChunkingGear::CatchUp);

        // Start calm hold at t=100ms.
        let p1 = policy.evaluate(CATCH_UP_EXIT_DEPTH, CATCH_UP_EXIT_AGE, MS(100));
        assert_eq!(p1.gear, ChunkingGear::CatchUp);

        // Still inside hold window at t=349ms.
        let p2 = policy.evaluate(1, MS(10), MS(349));
        assert_eq!(p2.gear, ChunkingGear::CatchUp);

        // Spike above exit depth resets hold window.
        let spike = policy.evaluate(CATCH_UP_EXIT_DEPTH + 1, MS(10), MS(350));
        assert_eq!(spike.gear, ChunkingGear::CatchUp);

        // Restart calm hold at t=400ms.
        let p3 = policy.evaluate(CATCH_UP_EXIT_DEPTH, CATCH_UP_EXIT_AGE, MS(400));
        assert_eq!(p3.gear, ChunkingGear::CatchUp);

        // Age spike resets hold window too.
        let age_spike = policy.evaluate(1, CATCH_UP_EXIT_AGE + MS(1), MS(600));
        assert_eq!(age_spike.gear, ChunkingGear::CatchUp);

        // Restart at t=700ms and stay calm for the full 250ms hold.
        let _ = policy.evaluate(0, MS(0), MS(700));
        assert_eq!(policy.gear(), ChunkingGear::CatchUp);
        let exited = policy.evaluate(1, MS(5), MS(700) + CATCH_UP_EXIT_HOLD);
        assert_eq!(exited.gear, ChunkingGear::Smooth);
        assert_eq!(exited.drain_count, 1);
    }

    #[test]
    fn adaptive_chunking_severe_backlog_bypasses_gradual_drain() {
        use super::{
            AdaptiveChunkingPolicy, ChunkingGear, SEVERE_BACKLOG_AGE, SEVERE_BACKLOG_DEPTH,
        };

        let mut by_depth = AdaptiveChunkingPolicy::new();
        let plan = by_depth.evaluate(SEVERE_BACKLOG_DEPTH, MS(5), MS(0));
        assert_eq!(plan.gear, ChunkingGear::CatchUp);
        assert_eq!(plan.drain_count, SEVERE_BACKLOG_DEPTH);
        assert!(plan.flush_all);

        let mut by_age = AdaptiveChunkingPolicy::new();
        let plan = by_age.evaluate(5, SEVERE_BACKLOG_AGE, MS(0));
        assert_eq!(plan.gear, ChunkingGear::CatchUp);
        assert_eq!(plan.drain_count, 5);
        assert!(plan.flush_all);
    }
}
