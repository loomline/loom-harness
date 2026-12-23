//! Unix process-group shell backend implementing [`loom_tasks::TaskBackend`].

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::future::BoxFuture;
use loom_core::{CancellationToken, ErrorKind, LoomError};
use loom_tasks::{
    RunningTask, TaskBackend, TaskCancelReason, TaskError, TaskExit, TaskOutcome, TaskOutputSink,
    TaskSpec,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::{Notify, mpsc};

const EXIT_IDLE_GRACE: Duration = Duration::from_millis(150);

/// Structured payload expected by [`ShellTaskBackend`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShellTaskPayload {
    pub command: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workdir: Option<PathBuf>,
    #[serde(default)]
    pub interactive: bool,
}

/// Build the JSON payload consumed by [`ShellTaskBackend`].
pub fn shell_task_payload(
    command: impl Into<String>,
    workdir: Option<PathBuf>,
    interactive: bool,
) -> Value {
    json!(ShellTaskPayload {
        command: command.into(),
        workdir,
        interactive,
    })
}

fn resolve_shell() -> String {
    #[cfg(unix)]
    {
        if Path::new("/bin/bash").is_file() {
            return "/bin/bash".to_string();
        }
        if let Some(path) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&path) {
                let candidate = dir.join("bash");
                if candidate.is_file() {
                    return candidate.to_string_lossy().into_owned();
                }
            }
        }
    }
    "sh".to_string()
}

fn kill_process_group(pid: Option<u32>) {
    #[cfg(unix)]
    if let Some(pid) = pid {
        // Negative pid signals the entire process group created via
        // `process_group(0)` so child and grandchild processes terminate too.
        unsafe {
            libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
        }
    }
    #[cfg(not(unix))]
    let _ = pid;
}

fn exit_signal(status: &std::process::ExitStatus) -> Option<i32> {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        status.signal()
    }
    #[cfg(not(unix))]
    {
        let _ = status;
        None
    }
}

fn spawn_output_reader<R: AsyncRead + Unpin + Send + 'static>(
    mut reader: R,
    tx: mpsc::UnboundedSender<Vec<u8>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut buf = vec![0u8; 8192];
        loop {
            match reader.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if tx.send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    })
}

/// [`TaskBackend`] executing shell commands in isolated Unix process groups.
#[derive(Debug, Clone)]
pub struct ShellTaskBackend {
    default_workdir: PathBuf,
}

impl ShellTaskBackend {
    pub fn new(default_workdir: impl Into<PathBuf>) -> Self {
        Self {
            default_workdir: default_workdir.into(),
        }
    }

    pub fn default_workdir(&self) -> &Path {
        &self.default_workdir
    }
}

struct ShellRunningTaskInner {
    pid: Option<u32>,
    interactive: bool,
    stdin_tx: Mutex<Option<mpsc::UnboundedSender<Vec<u8>>>>,
    outcome: Mutex<Option<TaskOutcome>>,
    done_notify: Notify,
    stopped: AtomicBool,
    readers: Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

impl ShellRunningTaskInner {
    fn set_outcome(&self, outcome: TaskOutcome) {
        let mut slot = self.outcome.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_none() {
            *slot = Some(outcome);
            self.done_notify.notify_waiters();
        }
    }

    fn abort_tasks(&self) {
        let mut handles = self.readers.lock().unwrap_or_else(|e| e.into_inner());
        for handle in handles.drain(..) {
            handle.abort();
        }
    }

    fn terminate_now(&self) {
        self.stopped.store(true, Ordering::Release);
        self.stdin_tx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        let has_outcome = self
            .outcome
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some();
        if !has_outcome {
            kill_process_group(self.pid);
        }
        self.abort_tasks();
    }
}

impl Drop for ShellRunningTaskInner {
    fn drop(&mut self) {
        self.terminate_now();
    }
}

/// Live handle to one shell subprocess running in its own process group.
struct ShellRunningTask {
    inner: Arc<ShellRunningTaskInner>,
}

impl RunningTask for ShellRunningTask {
    fn wait(&self) -> BoxFuture<'static, Result<TaskOutcome, LoomError>> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move {
            loop {
                let notified = inner.done_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if let Some(outcome) = inner
                    .outcome
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone()
                {
                    return Ok(outcome);
                }
                notified.await;
            }
        })
    }

    fn stop(&self) -> BoxFuture<'static, Result<(), LoomError>> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move {
            inner.terminate_now();
            inner.set_outcome(TaskOutcome::Cancelled(TaskCancelReason::Requested));
            Ok(())
        })
    }

    fn write_input(&self, data: &[u8]) -> Result<(), LoomError> {
        if !self.inner.interactive {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "shell task was not started with interactive stdin",
            )
            .with_retryable(false));
        }
        let sender = self
            .inner
            .stdin_tx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let Some(tx) = sender else {
            return Err(
                LoomError::new(ErrorKind::InvalidRequest, "shell task stdin is closed")
                    .with_retryable(false),
            );
        };
        tx.send(data.to_vec()).map_err(|_| {
            LoomError::new(ErrorKind::InvalidRequest, "shell task stdin is closed")
                .with_retryable(false)
        })
    }

    fn is_interactive(&self) -> bool {
        self.inner.interactive
    }
}

impl TaskBackend for ShellTaskBackend {
    fn spawn(
        &self,
        spec: TaskSpec,
        cancel: CancellationToken,
        output: TaskOutputSink,
    ) -> BoxFuture<'static, Result<Box<dyn RunningTask>, LoomError>> {
        let default_workdir = self.default_workdir.clone();
        Box::pin(async move {
            let payload: ShellTaskPayload =
                serde_json::from_value(spec.payload).map_err(|err| {
                    LoomError::new(
                        ErrorKind::InvalidRequest,
                        format!("invalid shell task payload: {err}"),
                    )
                })?;
            let workdir = payload.workdir.unwrap_or(default_workdir);
            let interactive = payload.interactive || spec.interactive;
            let shell = resolve_shell();
            let mut command = Command::new(&shell);
            command
                .arg("-c")
                .arg(&payload.command)
                .current_dir(&workdir)
                .stdin(if interactive {
                    Stdio::piped()
                } else {
                    Stdio::null()
                })
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            #[cfg(unix)]
            command.process_group(0);

            let mut child = command.spawn().map_err(|err| {
                LoomError::new(
                    ErrorKind::Internal,
                    format!("failed to spawn shell task: {err}"),
                )
            })?;
            let pid = child.id();

            let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Vec<u8>>();
            let mut readers = Vec::with_capacity(3);
            if let Some(stdout) = child.stdout.take() {
                readers.push(spawn_output_reader(stdout, out_tx.clone()));
            }
            if let Some(stderr) = child.stderr.take() {
                readers.push(spawn_output_reader(stderr, out_tx.clone()));
            }
            drop(out_tx);

            let stdin_tx = if interactive {
                if let Some(mut stdin) = child.stdin.take() {
                    let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
                    readers.push(tokio::spawn(async move {
                        while let Some(bytes) = rx.recv().await {
                            if stdin.write_all(&bytes).await.is_err() {
                                break;
                            }
                            let _ = stdin.flush().await;
                        }
                    }));
                    Some(tx)
                } else {
                    None
                }
            } else {
                None
            };

            let inner = Arc::new(ShellRunningTaskInner {
                pid,
                interactive,
                stdin_tx: Mutex::new(stdin_tx),
                outcome: Mutex::new(None),
                done_notify: Notify::new(),
                stopped: AtomicBool::new(false),
                readers: Mutex::new(readers),
            });

            let monitor_inner = Arc::clone(&inner);
            tokio::spawn(async move {
                let mut exit: Option<std::io::Result<std::process::ExitStatus>> = None;
                let mut readers_open = true;
                let mut idle_deadline: Option<tokio::time::Instant> = None;

                loop {
                    if !readers_open && exit.is_some() {
                        break;
                    }
                    tokio::select! {
                        chunk = out_rx.recv(), if readers_open => match chunk {
                            Some(bytes) => {
                                output.push(&bytes);
                                if exit.is_some() {
                                    idle_deadline = Some(tokio::time::Instant::now() + EXIT_IDLE_GRACE);
                                }
                            }
                            None => {
                                readers_open = false;
                                idle_deadline = None;
                            }
                        },
                        status = child.wait(), if exit.is_none() => {
                            exit = Some(status);
                            if readers_open {
                                idle_deadline = Some(tokio::time::Instant::now() + EXIT_IDLE_GRACE);
                            }
                        }
                        _ = tokio::time::sleep_until(idle_deadline.unwrap_or_else(tokio::time::Instant::now)), if idle_deadline.is_some() => {
                            while let Ok(bytes) = out_rx.try_recv() {
                                output.push(&bytes);
                            }
                            monitor_inner.abort_tasks();
                            readers_open = false;
                            idle_deadline = None;
                        }
                        _ = cancel.cancelled() => {
                            kill_process_group(pid);
                            let _ = child.start_kill();
                            let _ = tokio::time::timeout(Duration::from_millis(200), child.wait()).await;
                            while let Ok(bytes) = out_rx.try_recv() {
                                output.push(&bytes);
                            }
                            monitor_inner.abort_tasks();
                            monitor_inner.set_outcome(TaskOutcome::Cancelled(TaskCancelReason::Requested));
                            return;
                        }
                    }
                }

                monitor_inner.abort_tasks();
                monitor_inner
                    .stdin_tx
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take();

                if monitor_inner.stopped.load(Ordering::Acquire) {
                    monitor_inner.set_outcome(TaskOutcome::Cancelled(TaskCancelReason::Requested));
                    return;
                }

                let outcome = match exit {
                    Some(Ok(status)) => {
                        let code = status.code();
                        let signal = exit_signal(&status);
                        TaskOutcome::Exited(TaskExit {
                            code,
                            signal,
                            summary: Some(match (code, signal) {
                                (Some(c), None) => format!("exit code {c}"),
                                (_, Some(sig)) => format!("signal {sig}"),
                                (None, None) => "exited".to_string(),
                            }),
                        })
                    }
                    Some(Err(err)) => TaskOutcome::Failed(TaskError::new(format!(
                        "shell task wait failed: {err}"
                    ))),
                    None => TaskOutcome::Failed(TaskError::new("shell task exited without status")),
                };
                monitor_inner.set_outcome(outcome);
            });

            Ok(Box::new(ShellRunningTask { inner }) as Box<dyn RunningTask>)
        })
    }
}
