//! Per-extension isolated Lua VM actor.
//!
//! Each extension loaded by [`super::LuaRuntimeAdapter`] owns a dedicated OS
//! thread running a current-thread Tokio runtime, a `LocalSet`, and a single
//! `!Send` `mlua::Lua` state. Nothing mutable is shared across extensions.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use futures::channel::mpsc::UnboundedSender;
use loom_core::{CancellationToken, ModelEvent, ToolUpdateSender};
use loom_ext::abi::{AbiExecutionScope, CallLease, HostServiceRouter};
use serde_json::Value as JsonValue;
use tokio::sync::{mpsc, oneshot};

use crate::convert::LuaReply;
use crate::isolated::lua_api::{IsolatedRegistration, IsolatedVmConfig};
use crate::thread_bridge::resolve_bridge_handle;

#[path = "vm_loop.rs"]
mod vm_loop;

use vm_loop::{VmLoopParams, run_vm_loop};

pub(crate) const INSTRUCTION_HOOK_INTERVAL: u32 = 1_024;

pub(crate) struct ScriptLoadOutcome {
    pub(crate) error: Option<String>,
    pub(crate) registrations: Vec<IsolatedRegistration>,
}

/// Parameters for invoking a registered Lua tool callback.
pub(crate) struct ToolCallRequest {
    pub(crate) callback_key: String,
    pub(crate) args: JsonValue,
    pub(crate) call_id: String,
    pub(crate) tool_name: String,
    pub(crate) resume: Option<loom_core::ToolResumeContext>,
    pub(crate) scope: AbiExecutionScope,
    pub(crate) call_lease: Option<CallLease>,
    pub(crate) cancel: CancellationToken,
    pub(crate) updates: Option<ToolUpdateSender>,
}

/// Parameters for starting a Lua provider streaming callback.
pub(crate) struct StreamProviderRequest {
    pub(crate) callback_key: String,
    pub(crate) name: String,
    pub(crate) request: JsonValue,
    pub(crate) scope: AbiExecutionScope,
    pub(crate) call_lease: Option<CallLease>,
    pub(crate) cancel: CancellationToken,
    pub(crate) events: UnboundedSender<ModelEvent>,
}

/// Active call context exposed to host-service bridge closures while a single
/// Lua chunk or callback executes on the VM thread.
#[derive(Clone)]
pub(crate) struct ActiveVmCall {
    pub(crate) scope: AbiExecutionScope,
    pub(crate) cancel: CancellationToken,
    pub(crate) updates: Option<ToolUpdateSender>,
    pub(crate) deadline: Option<Instant>,
    pub(crate) call_id: Option<String>,
    pub(crate) call_lease: Option<CallLease>,
    pub(crate) resume: Option<loom_core::ToolResumeContext>,
}

enum VmCommand {
    ExecuteScript {
        source: String,
        script: String,
        scope: AbiExecutionScope,
        call_lease: Option<CallLease>,
        cancel: CancellationToken,
        cancel_flag: Arc<AtomicBool>,
        reply: oneshot::Sender<ScriptLoadOutcome>,
    },
    Invoke {
        callback_key: String,
        payload: JsonValue,
        scope: AbiExecutionScope,
        call_lease: Option<CallLease>,
        lease_guards: Vec<Arc<dyn std::any::Any + Send + Sync>>,
        cancel: CancellationToken,
        cancel_flag: Arc<AtomicBool>,
        reply: oneshot::Sender<Result<LuaReply, String>>,
    },
    Tool {
        callback_key: String,
        args: JsonValue,
        call_id: String,
        tool_name: String,
        resume: Option<loom_core::ToolResumeContext>,
        scope: AbiExecutionScope,
        call_lease: Option<CallLease>,
        cancel: CancellationToken,
        cancel_flag: Arc<AtomicBool>,
        updates: Option<ToolUpdateSender>,
        reply: oneshot::Sender<Result<LuaReply, String>>,
    },
    Command {
        callback_key: String,
        args: String,
        scope: AbiExecutionScope,
        call_lease: Option<CallLease>,
        cancel: CancellationToken,
        cancel_flag: Arc<AtomicBool>,
        reply: oneshot::Sender<Result<LuaReply, String>>,
    },
    StreamProvider {
        callback_key: String,
        name: String,
        request: JsonValue,
        scope: AbiExecutionScope,
        call_lease: Option<CallLease>,
        cancel: CancellationToken,
        events: UnboundedSender<ModelEvent>,
    },
    ClearEphemeral,
    Shutdown,
}

struct CancelOnDrop {
    flag: Arc<AtomicBool>,
    armed: bool,
}

impl CancelOnDrop {
    fn new(flag: Arc<AtomicBool>) -> Self {
        Self { flag, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if self.armed {
            self.flag.store(true, Ordering::Release);
        }
    }
}

struct IsolatedVmInner {
    extension_id: String,
    generation: u64,
    sender: Mutex<Option<mpsc::UnboundedSender<VmCommand>>>,
    join: Mutex<Option<JoinHandle<()>>>,
    shutdown: Arc<AtomicBool>,
    vm_cancel: CancellationToken,
    active_call_cancel: Arc<Mutex<Option<CancellationToken>>>,
    runtime_errors: Arc<Mutex<Vec<String>>>,
    router: Arc<dyn HostServiceRouter>,
}

impl Drop for IsolatedVmInner {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        self.vm_cancel.cancel();
        if let Some(token) = self
            .active_call_cancel
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            token.cancel();
        }
        let sender = self.sender.lock().unwrap_or_else(|e| e.into_inner()).take();
        drop(sender);
        let join = self.join.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(join) = join {
            let _ = join.join();
        }
    }
}

#[derive(Clone)]
pub(crate) struct IsolatedVm {
    inner: Arc<IsolatedVmInner>,
}

impl IsolatedVm {
    pub(crate) fn spawn(
        config: IsolatedVmConfig,
        router: Arc<dyn HostServiceRouter>,
        runtime_handle: Option<tokio::runtime::Handle>,
    ) -> Result<Self, String> {
        let shutdown = Arc::new(AtomicBool::new(false));
        let vm_cancel = CancellationToken::new();
        let active_call_cancel = Arc::new(Mutex::new(None));
        let runtime_errors = Arc::new(Mutex::new(Vec::new()));
        let bridge_handle = resolve_bridge_handle(runtime_handle.as_ref());
        let (sender, receiver) = mpsc::unbounded_channel();
        let (init_tx, init_rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);
        let extension_id = config.extension_id.clone();
        let generation = config.generation;
        let thread_shutdown = Arc::clone(&shutdown);
        let thread_vm_cancel = vm_cancel.clone();
        let thread_active_cancel = Arc::clone(&active_call_cancel);
        let thread_errors = Arc::clone(&runtime_errors);
        let thread_router = Arc::clone(&router);
        let thread_name = format!("loom-lua-iso-{extension_id}");
        let join = std::thread::Builder::new()
            .name(thread_name)
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_current_thread().build() {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        let _ = init_tx.send(Err(error.to_string()));
                        return;
                    }
                };
                let local = tokio::task::LocalSet::new();
                local.block_on(&runtime, async move {
                    run_vm_loop(VmLoopParams {
                        config,
                        router: thread_router,
                        bridge_handle,
                        shutdown: thread_shutdown,
                        vm_cancel: thread_vm_cancel,
                        active_call_cancel: thread_active_cancel,
                        runtime_errors: thread_errors,
                        receiver,
                        init_tx,
                    })
                    .await;
                });
            })
            .map_err(|error| format!("failed to spawn isolated lua vm: {error}"))?;

        match init_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                inner: Arc::new(IsolatedVmInner {
                    extension_id,
                    generation,
                    sender: Mutex::new(Some(sender)),
                    join: Mutex::new(Some(join)),
                    shutdown,
                    vm_cancel,
                    active_call_cancel,
                    runtime_errors,
                    router,
                }),
            }),
            Ok(Err(error)) => {
                let _ = join.join();
                Err(error)
            }
            Err(error) => {
                let _ = join.join();
                Err(format!("isolated lua vm failed to initialize: {error}"))
            }
        }
    }

    pub(crate) fn extension_id(&self) -> &str {
        &self.inner.extension_id
    }

    pub(crate) fn generation(&self) -> u64 {
        self.inner.generation
    }

    pub(crate) fn router(&self) -> &Arc<dyn HostServiceRouter> {
        &self.inner.router
    }

    pub(crate) fn child_cancel(&self) -> CancellationToken {
        self.inner.vm_cancel.child_token()
    }

    pub(crate) fn record_error(&self, message: impl Into<String>) {
        self.inner
            .runtime_errors
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(message.into());
    }

    pub(crate) fn take_runtime_errors(&self) -> Vec<String> {
        std::mem::take(
            &mut *self
                .inner
                .runtime_errors
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
        )
    }

    fn send(&self, command: VmCommand) -> Result<(), String> {
        let sender = self.inner.sender.lock().unwrap_or_else(|e| e.into_inner());
        let Some(sender) = sender.as_ref() else {
            return Err("stale extension generation: isolated lua vm is shut down".to_string());
        };
        sender
            .send(command)
            .map_err(|_| "stale extension generation: isolated lua vm is shut down".to_string())
    }

    pub(crate) fn clear_ephemeral(&self) -> Result<(), String> {
        self.send(VmCommand::ClearEphemeral)
    }

    pub(crate) async fn execute_script(
        &self,
        source: String,
        script: String,
        scope: AbiExecutionScope,
        call_lease: Option<CallLease>,
        cancel: CancellationToken,
    ) -> Result<ScriptLoadOutcome, String> {
        let cancel_flag = Arc::new(AtomicBool::new(cancel.is_cancelled()));
        let mut cancel_guard = CancelOnDrop::new(Arc::clone(&cancel_flag));
        let (tx, mut rx) = oneshot::channel();
        self.send(VmCommand::ExecuteScript {
            source,
            script,
            scope,
            call_lease,
            cancel: cancel.clone(),
            cancel_flag: Arc::clone(&cancel_flag),
            reply: tx,
        })?;
        let outcome = await_with_cancel(&mut rx, &cancel, &cancel_flag)
            .await
            .map_err(|_| {
                "stale extension generation: isolated lua vm stopped before replying".to_string()
            });
        cancel_guard.disarm();
        outcome
    }

    pub(crate) async fn invoke_with_lease(
        &self,
        callback_key: String,
        payload: JsonValue,
        scope: AbiExecutionScope,
        call_lease: Option<CallLease>,
        cancel: CancellationToken,
    ) -> Result<LuaReply, String> {
        if cancel.is_cancelled() {
            return Err("extension callback cancelled".to_string());
        }
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let mut cancel_guard = CancelOnDrop::new(Arc::clone(&cancel_flag));
        let (tx, mut rx) = oneshot::channel();
        self.send(VmCommand::Invoke {
            callback_key,
            payload,
            scope,
            call_lease,
            lease_guards: Vec::new(),
            cancel: cancel.clone(),
            cancel_flag: Arc::clone(&cancel_flag),
            reply: tx,
        })?;
        let outcome = await_with_cancel(&mut rx, &cancel, &cancel_flag)
            .await
            .map_err(|_| {
                "stale extension generation: isolated lua vm stopped before replying".to_string()
            })?;
        cancel_guard.disarm();
        outcome
    }

    /// Enqueues a lifecycle callback onto the actor's FIFO mailbox without
    /// waiting for completion. Used for notification events (such as
    /// `extension_input_result`) that may be emitted while the actor thread is
    /// blocked inside a synchronous host-service call (`block_on_context`).
    ///
    /// Any `lease_guards` attached stay alive inside the mailbox until the
    /// callback finishes executing or the VM drops queued commands on shutdown.
    pub(crate) fn enqueue_invoke(
        &self,
        callback_key: String,
        payload: JsonValue,
        scope: AbiExecutionScope,
        call_lease: Option<CallLease>,
        lease_guards: Vec<Arc<dyn std::any::Any + Send + Sync>>,
    ) -> Result<(), String> {
        let (tx, _rx) = oneshot::channel();
        self.send(VmCommand::Invoke {
            callback_key,
            payload,
            scope,
            call_lease,
            lease_guards,
            cancel: CancellationToken::new(),
            cancel_flag: Arc::new(AtomicBool::new(false)),
            reply: tx,
        })
    }

    pub(crate) async fn call_tool(&self, request: ToolCallRequest) -> Result<LuaReply, String> {
        let ToolCallRequest {
            callback_key,
            args,
            call_id,
            tool_name,
            resume,
            scope,
            call_lease,
            cancel,
            updates,
        } = request;
        if cancel.is_cancelled() {
            return Err("extension callback cancelled".to_string());
        }
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let mut cancel_guard = CancelOnDrop::new(Arc::clone(&cancel_flag));
        let (tx, mut rx) = oneshot::channel();
        self.send(VmCommand::Tool {
            callback_key,
            args,
            call_id,
            tool_name,
            resume,
            scope,
            call_lease,
            cancel: cancel.clone(),
            cancel_flag: Arc::clone(&cancel_flag),
            updates,
            reply: tx,
        })?;
        let outcome = await_with_cancel(&mut rx, &cancel, &cancel_flag)
            .await
            .map_err(|_| {
                "stale extension generation: isolated lua vm stopped before replying".to_string()
            })?;
        cancel_guard.disarm();
        outcome
    }

    pub(crate) async fn call_command(
        &self,
        callback_key: String,
        args: String,
        scope: AbiExecutionScope,
        call_lease: Option<CallLease>,
        cancel: CancellationToken,
    ) -> Result<LuaReply, String> {
        if cancel.is_cancelled() {
            return Err("extension callback cancelled".to_string());
        }
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let mut cancel_guard = CancelOnDrop::new(Arc::clone(&cancel_flag));
        let (tx, mut rx) = oneshot::channel();
        self.send(VmCommand::Command {
            callback_key,
            args,
            scope,
            call_lease,
            cancel: cancel.clone(),
            cancel_flag: Arc::clone(&cancel_flag),
            reply: tx,
        })?;
        let outcome = await_with_cancel(&mut rx, &cancel, &cancel_flag)
            .await
            .map_err(|_| {
                "stale extension generation: isolated lua vm stopped before replying".to_string()
            })?;
        cancel_guard.disarm();
        outcome
    }

    pub(crate) fn send_stream(&self, request: StreamProviderRequest) -> Result<(), String> {
        self.send(VmCommand::StreamProvider {
            callback_key: request.callback_key,
            name: request.name,
            request: request.request,
            scope: request.scope,
            call_lease: request.call_lease,
            cancel: request.cancel,
            events: request.events,
        })
    }

    pub(crate) async fn shutdown(&self, grace: Duration) {
        self.inner.shutdown.store(true, Ordering::SeqCst);
        self.inner.vm_cancel.cancel();
        if let Some(token) = self
            .inner
            .active_call_cancel
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            token.cancel();
        }
        let sender = self
            .inner
            .sender
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(sender) = sender {
            let _ = sender.send(VmCommand::Shutdown);
            drop(sender);
        }
        let join = self
            .inner
            .join
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(join) = join {
            let deadline = Instant::now() + grace;
            while !join.is_finished() && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            if join.is_finished() {
                let _ = join.join();
            } else {
                // Re-attach handle so Drop joins once the VM exits.
                *self.inner.join.lock().unwrap_or_else(|e| e.into_inner()) = Some(join);
            }
        }
    }
}

async fn await_with_cancel<T>(
    rx: &mut oneshot::Receiver<T>,
    cancel: &CancellationToken,
    cancel_flag: &Arc<AtomicBool>,
) -> Result<T, oneshot::error::RecvError> {
    tokio::select! {
        result = &mut *rx => result,
        () = cancel.cancelled() => {
            cancel_flag.store(true, Ordering::Release);
            rx.await
        }
    }
}
