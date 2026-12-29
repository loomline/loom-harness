#[path = "../common/mod.rs"]
mod common;
mod lifecycle_and_replay;
mod streaming_and_errors;

use loom_core::Usage;
use loom_protocol::results::{CancelStatus, CompactStatus, SessionStatus};

pub(crate) fn sample_usage() -> Usage {
    Usage {
        input_tokens: 10,
        output_tokens: 5,
        cache_read_input_tokens: None,
        cache_creation_input_tokens: None,
        cache_creation_5m_input_tokens: None,
        cache_creation_1h_input_tokens: None,
        budget_units: None,
        reasoning_tokens: None,
    }
}

#[allow(dead_code)]
fn _statuses(status: SessionStatus, cancel: CancelStatus, compact: CompactStatus) {
    let _ = (status, cancel, compact);
}
