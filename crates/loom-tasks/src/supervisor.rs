//! Background task supervision loop and finalization summary helpers.

use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use futures::FutureExt;
use loom_core::CancellationToken;

use crate::backend::{RunningTask, TaskOutcome};
use crate::registry::LiveTaskEntry;
use crate::types::{TaskCancelReason, TaskClocks, TaskError, TaskState, TaskTimeoutKind};

pub(crate) fn terminal_summary(state: &TaskState) -> Option<String> {
    match state {
        TaskState::Exited(exit) => exit.summary.clone(),
        TaskState::Failed(err) => Some(err.message.clone()),
        TaskState::Cancelled { reason } => Some(format!("cancelled: {}", reason.as_str())),
        TaskState::TimedOut { kind } => Some(format!(
            "timed out ({})",
            match kind {
                TaskTimeoutKind::Idle => "idle",
                TaskTimeoutKind::Lifetime => "lifetime",
            }
        )),
        TaskState::Interrupted { reason } => Some(format!("interrupted: {reason}")),
        TaskState::Queued | TaskState::Running => None,
    }
}

pub(crate) async fn supervise_task(
    running: Arc<dyn RunningTask>,
    entry: Arc<LiveTaskEntry>,
    cancel: CancellationToken,
    clocks: TaskClocks,
) -> TaskState {
    let wait_fut = running.wait();
    tokio::pin!(wait_fut);

    let lifetime_fut = async {
        match clocks.max_lifetime_ms {
            Some(ms) => tokio::time::sleep(Duration::from_millis(ms)).await,
            None => std::future::pending::<()>().await,
        }
    };
    tokio::pin!(lifetime_fut);

    let idle_fut = async {
        let Some(idle_ms) = clocks.idle_timeout_ms else {
            return std::future::pending::<()>().await;
        };
        loop {
            let last_ms = entry.last_output_ms.load(Ordering::Acquire);
            let elapsed_ms = entry.elapsed_ms();
            let idle_for = elapsed_ms.saturating_sub(last_ms);
            if idle_for >= idle_ms {
                return;
            }
            let sleep_for = idle_ms - idle_for;
            tokio::time::sleep(Duration::from_millis(sleep_for.max(1))).await;
        }
    };
    tokio::pin!(idle_fut);

    tokio::select! {
        result = &mut wait_fut => match result {
            Ok(TaskOutcome::Exited(exit)) => TaskState::Exited(exit),
            Ok(TaskOutcome::Failed(err)) => TaskState::Failed(err),
            Ok(TaskOutcome::Cancelled(reason)) => {
                TaskState::Cancelled {
                    reason: entry.cancel_reason().unwrap_or(reason),
                }
            }
            Err(err) => TaskState::Failed(TaskError::new(err.to_string()).with_code("wait_failed")),
        },
        _ = cancel.cancelled() => {
            let _ = AssertUnwindSafe(running.stop()).catch_unwind().await;
            TaskState::Cancelled {
                reason: entry.cancel_reason().unwrap_or(TaskCancelReason::Requested),
            }
        }
        _ = &mut idle_fut => {
            cancel.cancel();
            let _ = AssertUnwindSafe(running.stop()).catch_unwind().await;
            TaskState::TimedOut { kind: TaskTimeoutKind::Idle }
        }
        _ = &mut lifetime_fut => {
            cancel.cancel();
            let _ = AssertUnwindSafe(running.stop()).catch_unwind().await;
            TaskState::TimedOut { kind: TaskTimeoutKind::Lifetime }
        }
    }
}
