//! Regression tests for stale transient event filtering in `SessionCursor`.

use loom_app_client::{CursorAdvance, SessionCursor, SessionEvent, SessionEventParams};

fn transient_event(session_id: &str, log_epoch: u64, seq: u64) -> SessionEventParams {
    SessionEventParams {
        session_id: session_id.to_string(),
        log_epoch,
        seq,
        event_id: "ev-t".to_string(),
        timestamp: 1,
        execution: None,
        frame: None,
        event: SessionEvent::QueuedInputsUpdated { items: Vec::new() },
    }
}

#[test]
fn cursor_drops_stale_transient_events_and_keeps_current_and_gap() {
    let mut cursor = SessionCursor::new("s-1", 2, 10);

    assert_eq!(
        cursor.advance(&transient_event("s-1", 2, 9)),
        CursorAdvance::Duplicate
    );
    assert_eq!(
        cursor.advance(&transient_event("s-1", 2, 10)),
        CursorAdvance::Transient
    );
    assert_eq!(
        cursor.advance(&transient_event("s-1", 2, 11)),
        CursorAdvance::Gap {
            expected: 11,
            got: 11
        }
    );
    assert_eq!(cursor.seq, 10);
}
