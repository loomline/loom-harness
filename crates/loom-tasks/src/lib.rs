//! Generic, domain-agnostic detached background task runtime.
//!
//! Provides task identity, five-clock lifecycle management, bounded head/tail
//! output buffers with `BlobStore` spill, object-safe execution backends,
//! durable `TaskNotification` persistence and wake delivery, restart orphan
//! reconciliation, and generic model-facing control tools (`task_output`,
//! `task_input`, `task_stop`, `task_list`).

pub mod backend;
pub mod buffer;
pub mod notifications;
pub mod observers;
pub mod reconciliation;
pub mod registry;
mod supervisor;
pub mod tools;
pub mod types;

pub use backend::{
    RunningTask, TaskBackend, TaskOutcome, TaskOutputSink, TaskSpawner, TokioTaskSpawner,
};
pub use buffer::{
    DEFAULT_NOTIFICATION_MAX_CHARS, DEFAULT_OUTPUT_BUFFER_BYTES, OutputCursor, TaskOutputBuffer,
    TaskOutputRead, spill_notification_output, truncate_notification_text,
};
pub use notifications::{TaskNotifications, TaskWakeInput, TaskWakerGuard};
pub use observers::TaskObserverGuard;
pub use reconciliation::{
    TASK_RECORD_METADATA_NAMESPACE, persist_task_record, reconcile_orphan_running_task_entries,
    reconcile_orphan_running_tasks,
};
pub use registry::{MAX_TASK_READ_WAIT_MS, TaskRegistry};
pub use tools::{
    TASK_INPUT_TOOL_NAME, TASK_LIST_TOOL_NAME, TASK_OUTPUT_TOOL_NAME, TASK_STOP_TOOL_NAME,
    TaskInputTool, TaskListTool, TaskOutputTool, TaskStopTool,
};
pub use types::{
    LaunchAuthorityDescriptor, TaskCancelReason, TaskClocks, TaskControlAction,
    TaskControlAuthorizer, TaskError, TaskExit, TaskId, TaskKind, TaskLimits, TaskOutputState,
    TaskRecord, TaskSnapshot, TaskSpec, TaskState, TaskSummary, TaskTimeoutKind,
};
