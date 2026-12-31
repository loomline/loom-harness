//! Regression tests for transient event handling in `SessionCursor`.

use loom_app_client::{CursorAdvance, SessionCursor, SessionEvent, SessionEventParams};
use loom_protocol::board::BoardPostDto;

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
fn cursor_drops_stale_transient_and_passes_through_current_or_ahead_without_advancing() {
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
        CursorAdvance::Transient
    );
    assert!(!CursorAdvance::Transient.needs_snapshot());
    assert_eq!(cursor.seq, 10);
}

#[test]
fn board_posted_transient_passes_through_ahead_seq_and_detects_epoch_change() {
    let mut cursor = SessionCursor::new("s-1", 2, 5);
    let make_board = |log_epoch, seq| SessionEventParams {
        session_id: "s-1".to_string(),
        log_epoch,
        seq,
        event_id: "board-1".to_string(),
        timestamp: 1,
        execution: None,
        frame: None,
        event: SessionEvent::BoardPosted {
            board_id: "team-a".to_string(),
            post: BoardPostDto {
                seq: 1,
                post_id: "p1".to_string(),
                board_id: "team-a".to_string(),
                sender: "alice".to_string(),
                recipients: Vec::new(),
                mentions: Vec::new(),
                body: "hi".to_string(),
                reply_to: None,
                created_at_ms: 1,
            },
        },
    };

    assert_eq!(cursor.advance(&make_board(2, 9)), CursorAdvance::Transient);
    assert_eq!(cursor.seq, 5);
    assert_eq!(
        cursor.advance(&make_board(3, 9)),
        CursorAdvance::EpochChanged {
            expected: 2,
            got: 3
        }
    );
    assert_eq!(cursor.seq, 5);
}
