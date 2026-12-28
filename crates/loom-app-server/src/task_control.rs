//! Lock-free host capability seam for detached background task inspection and control.

use std::sync::Arc;

use async_trait::async_trait;
use loom_core::LoomError;
use loom_protocol::tasks::{TaskDescriptor, TaskReadOutputResult};

/// Callback invoked synchronously when a background task starts, updates, or finishes.
pub type TaskEventSink = Arc<dyn Fn(TaskDescriptor) + Send + Sync>;

/// Returns `true` when `state` represents a non-terminal background task.
pub fn is_active_task_state(state: &str) -> bool {
    matches!(state, "queued" | "running")
}

/// Lock-free handle allowing `task/*` RPCs and `Snapshot.tasks` to inspect and
/// control detached background tasks even while a turn holds the backend lock.
#[async_trait]
pub trait TaskControl: Send + Sync {
    /// Lists live and retained background tasks owned by the current session.
    fn list_tasks(&self) -> Vec<TaskDescriptor>;

    /// Reads incremental output starting at byte `offset`, capped at `max_bytes`.
    async fn read_task_output(
        &self,
        task_id: &str,
        offset: Option<u64>,
        max_bytes: Option<usize>,
    ) -> Result<TaskReadOutputResult, LoomError>;

    /// Requests cancellation/termination of `task_id`. Returns `Ok(None)` when
    /// the task is unknown or already pruned.
    async fn stop_task(
        &self,
        task_id: &str,
        reason: Option<String>,
    ) -> Result<Option<TaskDescriptor>, LoomError>;

    /// Sends input bytes to an interactive running task.
    fn send_task_input(&self, task_id: &str, input: &str) -> Result<bool, LoomError>;
}
