//! Object-safe task execution backends and async task spawners.

use std::sync::Arc;

use futures::future::BoxFuture;
use loom_core::{CancellationToken, LoomError};

use crate::types::{TaskCancelReason, TaskError, TaskExit, TaskSpec};

/// Terminal outcome reported by a [`RunningTask::wait`] future.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskOutcome {
    Exited(TaskExit),
    Failed(TaskError),
    Cancelled(TaskCancelReason),
}

type OutputChunkFn = Arc<dyn Fn(&[u8]) + Send + Sync>;

/// Cloneable sink receiving raw output bytes produced by a running task.
#[derive(Clone)]
pub struct TaskOutputSink {
    sink: OutputChunkFn,
}

impl TaskOutputSink {
    pub fn new(sink: impl Fn(&[u8]) + Send + Sync + 'static) -> Self {
        Self {
            sink: Arc::new(sink),
        }
    }

    pub fn push(&self, bytes: &[u8]) {
        if !bytes.is_empty() {
            (self.sink)(bytes);
        }
    }

    pub fn push_str(&self, text: &str) {
        self.push(text.as_bytes());
    }
}

/// Live handle to one running backend task.
///
/// Implementations must be object-safe and safe to drop after `stop` or exit.
pub trait RunningTask: Send + Sync {
    /// Wait until the backend task reaches a terminal outcome.
    fn wait(&self) -> BoxFuture<'static, Result<TaskOutcome, LoomError>>;

    /// Request graceful (and, if needed, forced) termination of the task.
    fn stop(&self) -> BoxFuture<'static, Result<(), LoomError>>;

    /// Write raw bytes to an interactive task's input stream. Backends that do
    /// not support input return a structured error.
    fn write_input(&self, _data: &[u8]) -> Result<(), LoomError> {
        Err(LoomError::new(
            loom_core::ErrorKind::InvalidRequest,
            "task backend does not support interactive input",
        )
        .with_retryable(false))
    }

    /// True if this task accepts interactive input via [`Self::write_input`].
    fn is_interactive(&self) -> bool {
        false
    }
}

/// Host-injected executor that launches domain-specific tasks.
pub trait TaskBackend: Send + Sync {
    fn spawn(
        &self,
        spec: TaskSpec,
        cancel: CancellationToken,
        output: TaskOutputSink,
    ) -> BoxFuture<'static, Result<Box<dyn RunningTask>, LoomError>>;
}

/// Executor for detached task supervision futures.
pub trait TaskSpawner: Send + Sync {
    fn spawn(&self, future: BoxFuture<'static, ()>);
}

/// Default [`TaskSpawner`] backed by `tokio::spawn`.
#[derive(Debug, Default, Clone, Copy)]
pub struct TokioTaskSpawner;

impl TokioTaskSpawner {
    pub fn new() -> Self {
        Self
    }
}

impl TaskSpawner for TokioTaskSpawner {
    fn spawn(&self, future: BoxFuture<'static, ()>) {
        tokio::spawn(future);
    }
}
