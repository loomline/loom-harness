//! Conservative `ToolFailure` derivation, synthetic placeholder builders,
//! and operation outcome status mapping shared by `tool_batch`, `tool_exec`,
//! and `agent`.

use crate::error::{ErrorKind, ErrorPhase, LoomError};
use crate::error_records::{FailureOrigin, SideEffectState, ToolFailure};
use crate::execution::OperationOutcomeStatus;
use crate::message::{ContentBlock, ToolResult};
use crate::tool::ToolAnnotations;

const UNKNOWN_OUTCOME_HINT: &str = "outcome unknown; verify current state before retrying";
const TRUNCATED_CALL_HINT: &str =
    "retry with smaller arguments or reduced output so the response is not truncated";
const NOT_STARTED_CANCEL_HINT: &str = "call never started; safe to retry if still needed";

pub(crate) fn is_strictly_read_only(is_read_only: bool, annotations: &ToolAnnotations) -> bool {
    is_read_only && annotations.read_only_hint && !annotations.destructive_hint
}

pub(crate) fn status_for_result(result: &ToolResult, preflight: bool) -> OperationOutcomeStatus {
    match result.error_kind_of() {
        Some(ErrorKind::Permission) if preflight => OperationOutcomeStatus::Denied,
        Some(ErrorKind::Permission)
            if result
                .failure
                .as_ref()
                .is_some_and(|failure| failure.side_effect == SideEffectState::NotStarted) =>
        {
            OperationOutcomeStatus::Denied
        }
        Some(
            ErrorKind::PolicyUnavailable
            | ErrorKind::ToolUnavailable
            | ErrorKind::ApprovalTimeout
            | ErrorKind::UserRejected
            | ErrorKind::SuspensionExpired,
        ) => OperationOutcomeStatus::Denied,
        Some(ErrorKind::Cancelled) => OperationOutcomeStatus::Cancelled,
        Some(ErrorKind::ToolTimeout) => OperationOutcomeStatus::TimedOut,
        _ => OperationOutcomeStatus::Completed,
    }
}

fn default_origin_for_error(error: &LoomError, preflight: bool) -> FailureOrigin {
    match error.kind {
        ErrorKind::UserRejected => FailureOrigin::User,
        ErrorKind::Permission | ErrorKind::PolicyUnavailable => FailureOrigin::Policy,
        ErrorKind::ToolUnavailable | ErrorKind::ToolTimeout => FailureOrigin::Environment,
        ErrorKind::ApprovalTimeout | ErrorKind::SuspensionExpired | ErrorKind::Cancelled => {
            FailureOrigin::Harness
        }
        _ if error.phase == Some(ErrorPhase::Hook)
            || error.phase == Some(ErrorPhase::Middleware) =>
        {
            FailureOrigin::Harness
        }
        _ if preflight => FailureOrigin::Tool,
        _ => FailureOrigin::Tool,
    }
}

fn ensure_error(result: &mut ToolResult) -> LoomError {
    if let Some(err) = result.error.clone() {
        return err;
    }
    let summary = result
        .content
        .iter()
        .find_map(|block| match block {
            ContentBlock::Text { text } if !text.trim().is_empty() => Some(text.clone()),
            _ => None,
        })
        .unwrap_or_else(|| "tool failed".to_string());
    let err = LoomError::tool(summary);
    result.error = Some(err.clone());
    err
}

/// Populate `ToolFailure` for a preflight rejection (never entered tool body,
/// so `side_effect` is unconditionally [`SideEffectState::NotStarted`]).
pub(crate) fn finalize_preflight_result(result: &mut ToolResult) {
    if !result.is_error {
        return;
    }
    let err = ensure_error(result);
    if let Some(existing) = result.failure.take() {
        result.failure = Some(existing.with_side_effect(SideEffectState::NotStarted));
    } else {
        let origin = default_origin_for_error(&err, true);
        result.failure = Some(ToolFailure::from_error(
            &err,
            origin,
            SideEffectState::NotStarted,
            None,
        ));
    }
}

/// Populate `ToolFailure` after execution attempted or returned.
///
/// When `entered_body` is `false` (for example a TOCTOU mismatch or pre-body
/// cancellation), `side_effect` is [`SideEffectState::NotStarted`]. When
/// `entered_body` is `true` and the tool did not explicitly set `failure`,
/// strictly read-only tools receive [`SideEffectState::None`] and all other
/// tools receive [`SideEffectState::Unknown`] with state-check guidance.
pub(crate) fn finalize_body_result(
    result: &mut ToolResult,
    entered_body: bool,
    is_read_only: bool,
    annotations: &ToolAnnotations,
) {
    if !result.is_error {
        return;
    }
    let err = ensure_error(result);
    if result.failure.is_some() {
        return;
    }
    let origin = default_origin_for_error(&err, false);
    let side_effect = if !entered_body {
        SideEffectState::NotStarted
    } else if is_strictly_read_only(is_read_only, annotations) {
        SideEffectState::None
    } else {
        SideEffectState::Unknown
    };
    let hint = matches!(side_effect, SideEffectState::Unknown).then_some(UNKNOWN_OUTCOME_HINT);
    result.failure = Some(ToolFailure::from_error(&err, origin, side_effect, hint));
}

pub(crate) fn truncated_tool_call_result(message: &str) -> ToolResult {
    ToolResult::synthetic_error_kind(ErrorKind::InvalidRequest, message)
        .with_origin(FailureOrigin::Provider)
        .with_side_effect(SideEffectState::NotStarted)
        .with_hint(TRUNCATED_CALL_HINT)
}

pub(crate) fn batch_terminal_result(
    failed_error: Option<&LoomError>,
    cancelled: bool,
    started: bool,
) -> ToolResult {
    let side_effect = if started {
        SideEffectState::Unknown
    } else {
        SideEffectState::NotStarted
    };
    if let Some(error) = failed_error {
        let hint = if started {
            UNKNOWN_OUTCOME_HINT
        } else {
            "resolve the preceding failure before retrying"
        };
        ToolResult::with_error(error.clone(), error.message.clone())
            .with_synthetic(true)
            .with_origin(FailureOrigin::Harness)
            .with_side_effect(side_effect)
            .with_hint(hint)
    } else if cancelled {
        let hint = if started {
            UNKNOWN_OUTCOME_HINT
        } else {
            NOT_STARTED_CANCEL_HINT
        };
        ToolResult::synthetic_error_kind(ErrorKind::Cancelled, "tool call cancelled")
            .with_origin(FailureOrigin::Harness)
            .with_side_effect(side_effect)
            .with_hint(hint)
    } else {
        let hint = if started {
            UNKNOWN_OUTCOME_HINT
        } else {
            "tool call did not run"
        };
        ToolResult::synthetic_error_kind(ErrorKind::Internal, "tool call produced no result")
            .with_origin(FailureOrigin::Harness)
            .with_side_effect(side_effect)
            .with_hint(hint)
    }
}
