//! Per-extension isolated Lua VM actor.
//!
//! Each extension loaded by [`super::LuaRuntimeAdapter`] owns a dedicated OS
//! thread running a current-thread Tokio runtime, a `LocalSet`, and a single
//! `!Send` `mlua::Lua` state. Nothing mutable is shared across extensions.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use futures::channel::mpsc::UnboundedSender;
use loom_core::{CancellationToken, ModelEvent, ToolUpdateSender};
use loom_ext::abi::{AbiExecutionScope, CallLease, CapabilityGrant, HostServiceRouter};
use mlua::{HookTriggers, Lua, Value, VmState};
use serde_json::Value as JsonValue;
use tokio::sync::{mpsc, oneshot};

use crate::convert::{LuaReply, json_to_lua, reply_from_value};
use crate::isolated::bridge::build_isolated_ctx;
use crate::isolated::lua_api::{
    CALLBACKS_KEY, IsolatedRegistration, IsolatedSetupState, setup_isolated_lua,
};
use crate::isolated::stream::handle_stream_provider;
use crate::thread_bridge::{ActiveCancelSlotGuard, create_sandboxed_lua, resolve_bridge_handle};

pub(crate) const INSTRUCTION_HOOK_INTERVAL: u32 = 1_024;

pub(crate) struct ScriptLoadOutcome {
    pub(crate) error: Option<String>,
    pub(crate) registrations: Vec<IsolatedRegistration>,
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
    active_scope: Arc<RwLock<AbiExecutionScope>>,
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
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn spawn(
        extension_id: String,
        generation: u64,
        root_dir: Option<PathBuf>,
        config: JsonValue,
        grant: CapabilityGrant,
        model_catalog: Option<JsonValue>,
        callback_timeout: Duration,
        router: Arc<dyn HostServiceRouter>,
        runtime_handle: Option<tokio::runtime::Handle>,
    ) -> Result<Self, String> {
        let shutdown = Arc::new(AtomicBool::new(false));
        let vm_cancel = CancellationToken::new();
        let active_call_cancel = Arc::new(Mutex::new(None));
        let runtime_errors = Arc::new(Mutex::new(Vec::new()));
        let active_scope = Arc::new(RwLock::new(AbiExecutionScope::root("default")));
        let bridge_handle = resolve_bridge_handle(runtime_handle.as_ref());
        let (sender, receiver) = mpsc::unbounded_channel();
        let (init_tx, init_rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);
        let thread_shutdown = Arc::clone(&shutdown);
        let thread_active_cancel = Arc::clone(&active_call_cancel);
        let thread_errors = Arc::clone(&runtime_errors);
        let thread_ext_id = extension_id.clone();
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
                    run_vm_loop(
                        thread_ext_id,
                        generation,
                        root_dir,
                        config,
                        grant,
                        model_catalog,
                        callback_timeout,
                        thread_router,
                        bridge_handle,
                        thread_shutdown,
                        thread_active_cancel,
                        thread_errors,
                        receiver,
                        init_tx,
                    )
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
                    active_scope,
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

    pub(crate) fn set_active_scope(&self, scope: AbiExecutionScope) {
        *self
            .inner
            .active_scope
            .write()
            .unwrap_or_else(|e| e.into_inner()) = scope;
    }

    pub(crate) fn current_scope(&self) -> AbiExecutionScope {
        self.inner
            .active_scope
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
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
    pub(crate) fn enqueue_invoke(
        &self,
        callback_key: String,
        payload: JsonValue,
        scope: AbiExecutionScope,
        call_lease: Option<CallLease>,
    ) -> Result<(), String> {
        let (tx, _rx) = oneshot::channel();
        self.send(VmCommand::Invoke {
            callback_key,
            payload,
            scope,
            call_lease,
            cancel: CancellationToken::new(),
            cancel_flag: Arc::new(AtomicBool::new(false)),
            reply: tx,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn call_tool(
        &self,
        callback_key: String,
        args: JsonValue,
        call_id: String,
        tool_name: String,
        resume: Option<loom_core::ToolResumeContext>,
        scope: AbiExecutionScope,
        call_lease: Option<CallLease>,
        cancel: CancellationToken,
        updates: Option<ToolUpdateSender>,
    ) -> Result<LuaReply, String> {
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

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn send_stream(
        &self,
        callback_key: String,
        name: String,
        request: JsonValue,
        scope: AbiExecutionScope,
        call_lease: Option<CallLease>,
        cancel: CancellationToken,
        events: UnboundedSender<ModelEvent>,
    ) -> Result<(), String> {
        self.send(VmCommand::StreamProvider {
            callback_key,
            name,
            request,
            scope,
            call_lease,
            cancel,
            events,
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

#[allow(clippy::too_many_arguments)]
fn dispatch_vm_command(
    command: VmCommand,
    lua: &Lua,
    state: &Rc<RefCell<IsolatedSetupState>>,
    deadline: &Rc<Cell<Option<Instant>>>,
    active_cancel: &Rc<RefCell<Option<Arc<AtomicBool>>>>,
    callback_timeout: Duration,
    runtime_errors: &Arc<Mutex<Vec<String>>>,
) -> bool {
    match command {
        VmCommand::Shutdown => return true,
        VmCommand::ClearEphemeral => {
            state.borrow_mut().ephemeral.clear();
        }
        VmCommand::ExecuteScript {
            source,
            script,
            scope,
            call_lease,
            cancel,
            cancel_flag,
            reply,
        } => {
            let outcome = execute_script_on_vm(
                lua,
                state,
                deadline,
                active_cancel,
                callback_timeout,
                source,
                script,
                scope,
                call_lease,
                cancel,
                cancel_flag,
            );
            let _ = reply.send(outcome);
        }
        VmCommand::Invoke {
            callback_key,
            payload,
            scope,
            call_lease,
            cancel,
            cancel_flag,
            reply,
        } => {
            let res = invoke_on_vm(
                lua,
                state,
                deadline,
                active_cancel,
                callback_timeout,
                callback_key,
                scope,
                call_lease,
                cancel,
                cancel_flag,
                None,
                None,
                None,
                |lua, state| {
                    let event_val = json_to_lua(lua, &payload)
                        .map_err(|e| format!("failed to convert callback payload: {e}"))?;
                    let ctx =
                        build_isolated_ctx(lua, state, None, None).map_err(|e| e.to_string())?;
                    Ok(vec![event_val, Value::Table(ctx)])
                },
            );
            let _ = reply.send(res);
        }
        VmCommand::Tool {
            callback_key,
            args,
            call_id,
            tool_name,
            resume,
            scope,
            call_lease,
            cancel,
            cancel_flag,
            updates,
            reply,
        } => {
            let res = invoke_on_vm(
                lua,
                state,
                deadline,
                active_cancel,
                callback_timeout,
                callback_key,
                scope,
                call_lease,
                cancel,
                cancel_flag,
                updates,
                Some(call_id.clone()),
                resume,
                |lua, state| {
                    let args_val = json_to_lua(lua, &args)
                        .map_err(|e| format!("failed to convert tool arguments: {e}"))?;
                    let ctx = build_isolated_ctx(lua, state, Some(&call_id), Some(&tool_name))
                        .map_err(|e| e.to_string())?;
                    Ok(vec![args_val, Value::Table(ctx)])
                },
            );
            let _ = reply.send(res);
        }
        VmCommand::Command {
            callback_key,
            args,
            scope,
            call_lease,
            cancel,
            cancel_flag,
            reply,
        } => {
            let res = invoke_on_vm(
                lua,
                state,
                deadline,
                active_cancel,
                callback_timeout,
                callback_key,
                scope,
                call_lease,
                cancel,
                cancel_flag,
                None,
                None,
                None,
                |lua, state| {
                    let args_val =
                        Value::String(lua.create_string(&args).map_err(|e| e.to_string())?);
                    let ctx =
                        build_isolated_ctx(lua, state, None, None).map_err(|e| e.to_string())?;
                    Ok(vec![args_val, Value::Table(ctx)])
                },
            );
            let _ = reply.send(res);
        }
        VmCommand::StreamProvider {
            callback_key,
            name,
            request,
            scope,
            call_lease,
            cancel,
            events,
        } => {
            handle_stream_provider(
                lua,
                state,
                deadline,
                active_cancel,
                callback_timeout,
                runtime_errors,
                callback_key,
                name,
                request,
                scope,
                call_lease,
                cancel,
                events,
            );
        }
    }
    false
}

#[allow(clippy::too_many_arguments)]
async fn run_vm_loop(
    extension_id: String,
    generation: u64,
    root_dir: Option<PathBuf>,
    config: JsonValue,
    grant: CapabilityGrant,
    model_catalog: Option<JsonValue>,
    callback_timeout: Duration,
    router: Arc<dyn HostServiceRouter>,
    bridge_handle: tokio::runtime::Handle,
    shutdown: Arc<AtomicBool>,
    active_call_cancel: Arc<Mutex<Option<CancellationToken>>>,
    runtime_errors: Arc<Mutex<Vec<String>>>,
    receiver: mpsc::UnboundedReceiver<VmCommand>,
    init_tx: std::sync::mpsc::SyncSender<Result<(), String>>,
) {
    let lua = match create_sandboxed_lua() {
        Ok(lua) => lua,
        Err(error) => {
            let _ = init_tx.send(Err(error.to_string()));
            return;
        }
    };
    let deadline: Rc<Cell<Option<Instant>>> = Rc::new(Cell::new(None));
    let active_cancel: Rc<RefCell<Option<Arc<AtomicBool>>>> = Rc::new(RefCell::new(None));
    let mut initial_state = IsolatedSetupState::new(
        extension_id,
        generation,
        root_dir,
        config,
        grant,
        model_catalog,
        callback_timeout,
        router,
    );
    initial_state.bridge_handle = Some(bridge_handle.clone());
    initial_state.active_call_cancel = active_call_cancel;
    let state = Rc::new(RefCell::new(initial_state));
    let shared_rx = Rc::new(RefCell::new(receiver));
    {
        let pump_lua = lua.clone();
        let pump_state = Rc::clone(&state);
        let pump_deadline = Rc::clone(&deadline);
        let pump_cancel = Rc::clone(&active_cancel);
        let pump_errors = Arc::clone(&runtime_errors);
        let pump_shutdown = Arc::clone(&shutdown);
        let pump_rx = Rc::clone(&shared_rx);
        let pump_handle = bridge_handle;
        state.borrow_mut().router_pump = Some(Rc::new(
            move |what, call, router, remaining, timeout, cancel_for_timeout| {
                if remaining.is_zero() {
                    cancel_for_timeout.cancel();
                    return Err(mlua::Error::RuntimeError(format!(
                        "{what}: extension callback timed out after {} ms",
                        timeout.as_millis()
                    )));
                }
                let (reply_tx, reply_rx) =
                    std::sync::mpsc::sync_channel::<Result<JsonValue, loom_core::LoomError>>(1);
                let worker_cancel = cancel_for_timeout.clone();
                pump_handle.spawn(async move {
                    let outcome = tokio::select! {
                        timed = tokio::time::timeout(remaining, router.invoke(call)) => match timed {
                            Ok(result) => result.map_err(|e| e.to_loom_error()),
                            Err(_) => {
                                worker_cancel.cancel();
                                Err(loom_core::LoomError::new(
                                    loom_core::ErrorKind::Timeout,
                                    format!(
                                        "extension callback timed out after {} ms",
                                        timeout.as_millis()
                                    ),
                                ))
                            }
                        },
                        () = worker_cancel.cancelled() => Err(loom_core::LoomError::cancel()),
                    };
                    let _ = reply_tx.send(outcome);
                });
                let wait_until = Instant::now() + remaining;
                loop {
                    if pump_shutdown.load(Ordering::Acquire) {
                        cancel_for_timeout.cancel();
                        break Err(mlua::Error::RuntimeError(format!(
                            "{what}: extension vm shutting down"
                        )));
                    }
                    if Instant::now() >= wait_until {
                        cancel_for_timeout.cancel();
                        break Err(mlua::Error::RuntimeError(format!(
                            "{what}: extension callback timed out after {} ms",
                            timeout.as_millis()
                        )));
                    }
                    let next_cmd = pump_rx.borrow_mut().try_recv().ok();
                    if let Some(cmd) = next_cmd {
                        let stop = dispatch_vm_command(
                            cmd,
                            &pump_lua,
                            &pump_state,
                            &pump_deadline,
                            &pump_cancel,
                            timeout,
                            &pump_errors,
                        );
                        if stop {
                            pump_shutdown.store(true, Ordering::SeqCst);
                        }
                        continue;
                    }
                    match reply_rx.recv_timeout(Duration::from_millis(1)) {
                        Ok(Ok(value)) => break Ok(value),
                        Ok(Err(error)) => {
                            break Err(mlua::Error::RuntimeError(format!(
                                "{what}: {}",
                                error.message
                            )));
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                            break Err(mlua::Error::RuntimeError(format!(
                                "{what}: extension bridge task cancelled"
                            )));
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                    }
                }
            },
        ));
    }
    if let Err(error) = setup_isolated_lua(&lua, &state) {
        let _ = init_tx.send(Err(error.to_string()));
        return;
    }
    let hook_deadline = Rc::clone(&deadline);
    let hook_cancel = Rc::clone(&active_cancel);
    let hook_shutdown = Arc::clone(&shutdown);
    let timeout_ms = callback_timeout.as_millis();
    lua.set_hook(
        HookTriggers::new().every_nth_instruction(INSTRUCTION_HOOK_INTERVAL),
        move |_lua, _debug| {
            if hook_shutdown.load(Ordering::Acquire) {
                return Err(mlua::Error::RuntimeError(
                    "extension vm shutting down".to_string(),
                ));
            }
            if let Some(flag) = hook_cancel.borrow().as_ref()
                && flag.load(Ordering::Relaxed)
            {
                return Err(mlua::Error::RuntimeError(
                    "extension callback cancelled".to_string(),
                ));
            }
            if let Some(at) = hook_deadline.get()
                && Instant::now() >= at
            {
                return Err(mlua::Error::RuntimeError(format!(
                    "extension callback timed out after {timeout_ms} ms"
                )));
            }
            Ok(VmState::Continue)
        },
    );
    let _ = init_tx.send(Ok(()));

    loop {
        let next = std::future::poll_fn(|cx| shared_rx.borrow_mut().poll_recv(cx)).await;
        let Some(command) = next else {
            break;
        };
        if shutdown.load(Ordering::Acquire) {
            break;
        }
        if dispatch_vm_command(
            command,
            &lua,
            &state,
            &deadline,
            &active_cancel,
            callback_timeout,
            &runtime_errors,
        ) {
            break;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn execute_script_on_vm(
    lua: &Lua,
    state: &Rc<RefCell<IsolatedSetupState>>,
    deadline: &Rc<Cell<Option<Instant>>>,
    active_cancel: &Rc<RefCell<Option<Arc<AtomicBool>>>>,
    callback_timeout: Duration,
    source: String,
    script: String,
    scope: AbiExecutionScope,
    call_lease: Option<CallLease>,
    cancel: CancellationToken,
    cancel_flag: Arc<AtomicBool>,
) -> ScriptLoadOutcome {
    if cancel_flag.load(Ordering::Acquire) || cancel.is_cancelled() {
        return ScriptLoadOutcome {
            error: Some("extension script load cancelled".to_string()),
            registrations: Vec::new(),
        };
    }
    let at = Instant::now() + callback_timeout;
    let slot = Arc::clone(&state.borrow().active_call_cancel);
    let _slot_guard = ActiveCancelSlotGuard::enter(&slot, cancel.clone());
    {
        let mut st = state.borrow_mut();
        st.registrations.clear();
        st.accepting = true;
        st.active_call = Some(ActiveVmCall {
            scope,
            cancel,
            updates: None,
            deadline: Some(at),
            call_id: None,
            call_lease,
            resume: None,
        });
    }
    *active_cancel.borrow_mut() = Some(cancel_flag);
    deadline.set(Some(at));
    let chunk_name = format!("@{source}");
    let error = lua
        .load(&script)
        .set_name(chunk_name)
        .exec()
        .err()
        .map(|e| e.to_string());
    deadline.set(None);
    *active_cancel.borrow_mut() = None;
    let registrations = {
        let mut st = state.borrow_mut();
        st.accepting = false;
        st.active_call = None;
        std::mem::take(&mut st.registrations)
    };
    ScriptLoadOutcome {
        error,
        registrations,
    }
}

#[allow(clippy::too_many_arguments)]
fn invoke_on_vm<F>(
    lua: &Lua,
    state: &Rc<RefCell<IsolatedSetupState>>,
    deadline: &Rc<Cell<Option<Instant>>>,
    active_cancel: &Rc<RefCell<Option<Arc<AtomicBool>>>>,
    callback_timeout: Duration,
    callback_key: String,
    scope: AbiExecutionScope,
    call_lease: Option<CallLease>,
    cancel: CancellationToken,
    cancel_flag: Arc<AtomicBool>,
    updates: Option<ToolUpdateSender>,
    call_id: Option<String>,
    resume: Option<loom_core::ToolResumeContext>,
    build_args: F,
) -> Result<LuaReply, String>
where
    F: FnOnce(&Lua, &Rc<RefCell<IsolatedSetupState>>) -> Result<Vec<Value>, String>,
{
    if cancel_flag.load(Ordering::Acquire) || cancel.is_cancelled() {
        return Err("extension callback cancelled".to_string());
    }
    let at = Instant::now() + callback_timeout;
    let slot = Arc::clone(&state.borrow().active_call_cancel);
    let _slot_guard = ActiveCancelSlotGuard::enter(&slot, cancel.clone());
    let previous = state.borrow_mut().active_call.replace(ActiveVmCall {
        scope,
        cancel,
        updates,
        deadline: Some(at),
        call_id,
        call_lease,
        resume,
    });
    let result = (|| {
        let callbacks: mlua::Table = lua
            .named_registry_value(CALLBACKS_KEY)
            .map_err(|e| e.to_string())?;
        let func = match callbacks.get::<Value>(callback_key.as_str()) {
            Ok(Value::Function(f)) => f,
            Ok(Value::Nil) => {
                return Err(format!(
                    "extension callback `{callback_key}` is not registered"
                ));
            }
            Ok(other) => {
                return Err(format!(
                    "extension callback `{callback_key}` is not a function (got {})",
                    other.type_name()
                ));
            }
            Err(e) => return Err(e.to_string()),
        };
        let args = build_args(lua, state)?;
        let prev_cancel = active_cancel.borrow_mut().replace(cancel_flag);
        let prev_deadline = deadline.replace(Some(at));
        let call_res = func
            .call::<Value>(mlua::MultiValue::from_vec(args))
            .map_err(|e| e.to_string())
            .and_then(reply_from_value);
        deadline.set(prev_deadline);
        *active_cancel.borrow_mut() = prev_cancel;
        call_res
    })();
    state.borrow_mut().active_call = previous;
    result
}
