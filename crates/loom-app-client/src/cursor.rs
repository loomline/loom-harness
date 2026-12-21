use loom_protocol::{
    SessionEventParams, SessionResumeParams, SessionSubscribeParams, SessionSubscribeResult,
    Snapshot,
};

/// Result of offering a session event to a [`SessionCursor`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorAdvance {
    /// The event was for another session and was ignored.
    Ignored,
    /// The event sequence number was already covered by the cursor.
    Duplicate,
    /// The event continued the durable log and the cursor moved forward.
    Advanced,
    /// The event is live-only (for example `tool_update`); it may be applied
    /// to live state but does not advance the durable cursor.
    Transient,
    /// The event left a hole; the cursor was not moved. Callers must request
    /// an authoritative snapshot rather than applying out-of-order events.
    Gap { expected: u64, got: u64 },
    /// The event belongs to a different log epoch than the cursor. Callers
    /// must request an authoritative snapshot.
    EpochChanged { expected: u64, got: u64 },
}

impl CursorAdvance {
    /// True when the caller must resynchronize from an authoritative snapshot.
    pub fn needs_snapshot(self) -> bool {
        matches!(
            self,
            CursorAdvance::Gap { .. } | CursorAdvance::EpochChanged { .. }
        )
    }
}

/// Tracks the last contiguous durable event sequence observed for one session
/// log epoch. Durable cursors cover persisted journal events only: transient
/// events do not advance the cursor, gaps and epoch changes leave it unchanged
/// and require an authoritative snapshot instead of out-of-order replay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionCursor {
    pub session_id: String,
    pub log_epoch: u64,
    pub seq: u64,
}

impl SessionCursor {
    /// Seeds a cursor from a loaded snapshot.
    pub fn from_snapshot(snapshot: &Snapshot) -> Self {
        Self {
            session_id: snapshot.session_id.clone(),
            log_epoch: snapshot.log_epoch,
            seq: snapshot.seq,
        }
    }

    /// Replaces the cursor with an authoritative snapshot. Reconnect and
    /// resubscribe paths must adopt the snapshot even when the response also
    /// reported `replayed: true`.
    pub fn adopt_snapshot(&mut self, snapshot: &Snapshot) {
        self.session_id = snapshot.session_id.clone();
        self.log_epoch = snapshot.log_epoch;
        self.seq = snapshot.seq;
    }

    /// Replaces the cursor from an authoritative subscribe/resume result.
    pub fn adopt_subscribe_result(&mut self, result: &SessionSubscribeResult) {
        self.adopt_snapshot(&result.snapshot);
    }

    /// Offers an event to the cursor.
    pub fn advance(&mut self, params: &SessionEventParams) -> CursorAdvance {
        if params.session_id != self.session_id {
            return CursorAdvance::Ignored;
        }
        if params.log_epoch != self.log_epoch {
            return CursorAdvance::EpochChanged {
                expected: self.log_epoch,
                got: params.log_epoch,
            };
        }
        if params.event.is_transient() {
            if params.seq > self.seq {
                return CursorAdvance::Gap {
                    expected: self.seq.saturating_add(1),
                    got: params.seq,
                };
            }
            return CursorAdvance::Transient;
        }
        if params.seq <= self.seq {
            return CursorAdvance::Duplicate;
        }
        let expected = self.seq.saturating_add(1);
        if params.seq != expected {
            return CursorAdvance::Gap {
                expected,
                got: params.seq,
            };
        }
        self.seq = params.seq;
        CursorAdvance::Advanced
    }

    /// Builds the params for `session/resume` from this cursor.
    pub fn resume(&self) -> SessionResumeParams {
        SessionResumeParams {
            session_id: self.session_id.clone(),
            after_seq: self.seq,
            log_epoch: self.log_epoch,
        }
    }

    /// Builds the params for `session/subscribe` that replay events after the
    /// cursor within its epoch.
    pub fn subscribe(&self) -> SessionSubscribeParams {
        SessionSubscribeParams {
            session_id: self.session_id.clone(),
            after_seq: Some(self.seq),
            log_epoch: Some(self.log_epoch),
        }
    }
}
