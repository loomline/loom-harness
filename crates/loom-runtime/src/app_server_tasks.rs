//! Task registry adapter implementing `loom_app_server::TaskControl` and live
//! task event observer forwarding for `RuntimeSessionBackend`.

#[cfg(feature = "tasks")]
mod inner {
    use std::sync::{Arc, Mutex as StdMutex};

    use async_trait::async_trait;
    use loom_app_server::{TaskControl, TaskEventSink};
    use loom_core::{ErrorKind, Hook, HookEvent, LoomError};
    use loom_protocol::tasks::{TaskDescriptor, TaskReadOutputResult};
    use loom_tasks::{TaskObserverGuard, TaskRecord, TaskRegistry, TaskState, TaskTimeoutKind};

    /// Converts a domain-agnostic [`TaskRecord`] into the protocol
    /// [`TaskDescriptor`] wire shape.
    pub fn task_descriptor_from_record(record: &TaskRecord) -> TaskDescriptor {
        let (exit_code, error, timeout_kind) = match &record.state {
            TaskState::Exited(exit) => (exit.code, None, None),
            TaskState::Failed(err) => (None, Some(err.message.clone()), None),
            TaskState::Cancelled { reason } => {
                (None, Some(format!("cancelled: {}", reason.as_str())), None)
            }
            TaskState::TimedOut { kind } => {
                let label = match kind {
                    TaskTimeoutKind::Idle => "idle",
                    TaskTimeoutKind::Lifetime => "lifetime",
                };
                (None, None, Some(label.to_string()))
            }
            TaskState::Interrupted { reason } => (None, Some(reason.clone()), None),
            TaskState::Queued | TaskState::Running => (None, None, None),
        };
        let duration_ms = record
            .finished_at_ms
            .map(|end| end.saturating_sub(record.created_at_ms));
        let artifact_ref = record
            .output
            .artifact_ref
            .as_ref()
            .map(|art| art.location.clone());
        TaskDescriptor {
            id: record.id.to_string(),
            kind: record.kind.to_string(),
            label: record.label.clone(),
            state: record.state.status_label().to_string(),
            exit_code,
            error,
            timeout_kind,
            started_at_ms: Some(record.created_at_ms),
            ended_at_ms: record.finished_at_ms,
            duration_ms,
            interactive: record.interactive,
            artifact_ref,
        }
    }

    /// Lock-free [`TaskControl`] implementation backed by [`TaskRegistry`].
    pub struct RuntimeTaskControl {
        registry: Arc<TaskRegistry>,
        session_id_shared: Arc<StdMutex<String>>,
    }

    impl RuntimeTaskControl {
        pub fn new(registry: Arc<TaskRegistry>, session_id_shared: Arc<StdMutex<String>>) -> Self {
            Self {
                registry,
                session_id_shared,
            }
        }

        fn session_id(&self) -> String {
            self.session_id_shared
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
        }
    }

    #[async_trait]
    impl TaskControl for RuntimeTaskControl {
        fn list_tasks(&self) -> Vec<TaskDescriptor> {
            let session_id = self.session_id();
            self.registry
                .list(&session_id)
                .into_iter()
                .filter_map(|summary| {
                    self.registry
                        .get(&session_id, summary.id.as_str())
                        .ok()
                        .map(|record| task_descriptor_from_record(&record))
                })
                .collect()
        }

        async fn read_task_output(
            &self,
            task_id: &str,
            offset: Option<u64>,
            max_bytes: Option<usize>,
        ) -> Result<TaskReadOutputResult, LoomError> {
            let session_id = self.session_id();
            let read = self
                .registry
                .read_output(&session_id, task_id, offset, Some(0), max_bytes)
                .await?;
            let eof = read.is_terminal && read.next_cursor >= read.total_bytes;
            Ok(TaskReadOutputResult {
                task_id: read.task_id,
                chunk: read.output,
                next_offset: read.next_cursor,
                eof,
                truncated: read.truncated,
            })
        }

        async fn stop_task(
            &self,
            task_id: &str,
            _reason: Option<String>,
        ) -> Result<Option<TaskDescriptor>, LoomError> {
            let session_id = self.session_id();
            match self.registry.stop(&session_id, task_id).await {
                Ok(snapshot) => Ok(Some(task_descriptor_from_record(&snapshot.record))),
                Err(err) if err.kind == ErrorKind::NotFound => Ok(None),
                Err(err) => Err(err),
            }
        }

        fn send_task_input(&self, task_id: &str, input: &str) -> Result<bool, LoomError> {
            let session_id = self.session_id();
            self.registry
                .send_input(&session_id, task_id, input.as_bytes())?;
            Ok(true)
        }
    }

    struct TaskEventForwarder {
        registry: Arc<TaskRegistry>,
        session_id_shared: Arc<StdMutex<String>>,
        sink: TaskEventSink,
    }

    #[async_trait]
    impl Hook for TaskEventForwarder {
        async fn on_event(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            event: &HookEvent,
        ) -> Result<(), LoomError> {
            let (event_session_id, task_id) = match event {
                HookEvent::TaskSpawned {
                    session_id,
                    task_id,
                }
                | HookEvent::TaskProgress {
                    session_id,
                    task_id,
                    ..
                }
                | HookEvent::TaskEnded {
                    session_id,
                    task_id,
                    ..
                } => (session_id.as_deref(), task_id.as_str()),
                _ => return Ok(()),
            };
            let current_session_id = self
                .session_id_shared
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if event_session_id != Some(current_session_id.as_str()) {
                return Ok(());
            }
            if let Ok(record) = self.registry.get(&current_session_id, task_id) {
                (self.sink)(task_descriptor_from_record(&record));
            }
            Ok(())
        }
    }

    /// Holds the registered [`TaskObserverGuard`] for the lifetime of the backend.
    #[derive(Default)]
    pub struct TaskObserverSlot {
        guard: StdMutex<Option<TaskObserverGuard>>,
    }

    impl TaskObserverSlot {
        pub fn install(
            &self,
            registry: Arc<TaskRegistry>,
            session_id_shared: Arc<StdMutex<String>>,
            sink: TaskEventSink,
        ) {
            let hook = Arc::new(TaskEventForwarder {
                registry: Arc::clone(&registry),
                session_id_shared,
                sink,
            });
            let guard = registry.register_observer(hook);
            *self.guard.lock().unwrap_or_else(|e| e.into_inner()) = Some(guard);
        }
    }
}

#[cfg(feature = "tasks")]
pub use inner::{RuntimeTaskControl, TaskObserverSlot};
