//! Per-extension isolated Lua VM actor.
//!
//! Each extension loaded by [`super::LuaRuntimeAdapter`] owns a dedicated OS
//! thread running a current-thread Tokio runtime, a `LocalSet`, and a single
//! `!Send` `mlua::Lua` state. Nothing mutable is shared across extensions.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use loom_core::{CancellationToken, ToolUpdateSender};
use loom_ext::abi::{AbiExecutionScope, HostServiceRouter};
use mlua::{HookTriggers, Lua, Value, VmState};
use serde_json::Value as JsonValue;
use tokio::sync::{mpsc, oneshot};

use crate::convert::{LuaReply, json_to_lua, reply_from_value};
use crate::isolated::bridge::build_isolated_ctx;
use crate::isolated::lua_api::{IsolatedRegistration, IsolatedSetupState, setup_isolated_lua};
use crate::runtime::CALLBACKS_KEY;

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
}

enum VmCommand {
    ExecuteScript {
        source: String,
        script: String,
        scope: AbiExecutionScope,
        cancel: CancellationToken,
        cancel_flag: Arc<AtomicBool>,
        reply: oneshot::Sender<ScriptLoadOutcome>,
    },
    Invoke {
        callback_key: String,
        payload: JsonValue,
        scope: AbiExecutionScope,
        cancel: CancellationToken,
        cancel_flag: Arc<AtomicBool>,
        reply: oneshot::Sender<Result<LuaReply, String>>,
    },
    Tool {
        callback_key: String,
        args: JsonValue,
        call_id: String,
        tool_name: String,
        scope: AbiExecutionScope,
        cancel: CancellationToken,
        cancel_flag: Arc<AtomicBool>,
        updates: Option<ToolUpdateSender>,
        reply: oneshot::Sender<Result<LuaReply, String>>,
    },
    Command {
        callback_key: String,
        args: String,
        scope: AbiExecutionScope,
        cancel: CancellationToken,
        cancel_flag: Arc<AtomicBool>,
        reply: oneshot::Sender<Result<LuaReply, String>>,
    },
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
    sender: Mutex<Option<mpsc::UnboundedSender<VmCommand>>>,
    join: Mutex<Option<JoinHandle<()>>>,
    shutdown: Arc<AtomicBool>,
    runtime_errors: Mutex<Vec<String>>,
}

impl Drop for IsolatedVmInner {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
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
        extension_id: String,
        generation: u64,
        root_dir: Option<PathBuf>,
        config: JsonValue,
        callback_timeout: Duration,
        router: Arc<dyn HostServiceRouter>,
    ) -> Result<Self, String> {
        let shutdown = Arc::new(AtomicBool::new(false));
        let (sender, receiver) = mpsc::unbounded_channel();
        let (init_tx, init_rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);
        let thread_shutdown = Arc::clone(&shutdown);
        let thread_ext_id = extension_id.clone();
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
                        callback_timeout,
                        router,
                        thread_shutdown,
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
                    sender: Mutex::new(Some(sender)),
                    join: Mutex::new(Some(join)),
                    shutdown,
                    runtime_errors: Mutex::new(Vec::new()),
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

    pub(crate) fn record_error(&self, message: impl Into<String>) {
        self.inner
            .runtime_errors
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(message.into());
    }

    fn send(&self, command: VmCommand) -> Result<(), String> {
        let sender = self.inner.sender.lock().unwrap_or_else(|e| e.into_inner());
        let Some(sender) = sender.as_ref() else {
            return Err("isolated lua vm is shut down".to_string());
        };
        sender
            .send(command)
            .map_err(|_| "isolated lua vm is shut down".to_string())
    }

    pub(crate) async fn execute_script(
        &self,
        source: String,
        script: String,
        scope: AbiExecutionScope,
        cancel: CancellationToken,
    ) -> Result<ScriptLoadOutcome, String> {
        let cancel_flag = Arc::new(AtomicBool::new(cancel.is_cancelled()));
        let mut cancel_guard = CancelOnDrop::new(Arc::clone(&cancel_flag));
        let (tx, mut rx) = oneshot::channel();
        self.send(VmCommand::ExecuteScript {
            source,
            script,
            scope,
            cancel: cancel.clone(),
            cancel_flag: Arc::clone(&cancel_flag),
            reply: tx,
        })?;
        let outcome = await_with_cancel(&mut rx, &cancel, &cancel_flag)
            .await
            .map_err(|_| "isolated lua vm stopped before replying".to_string());
        cancel_guard.disarm();
        outcome
    }

    pub(crate) async fn invoke(
        &self,
        callback_key: String,
        payload: JsonValue,
        scope: AbiExecutionScope,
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
            cancel: cancel.clone(),
            cancel_flag: Arc::clone(&cancel_flag),
            reply: tx,
        })?;
        let outcome = await_with_cancel(&mut rx, &cancel, &cancel_flag)
            .await
            .map_err(|_| "isolated lua vm stopped before replying".to_string())?;
        cancel_guard.disarm();
        outcome
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn call_tool(
        &self,
        callback_key: String,
        args: JsonValue,
        call_id: String,
        tool_name: String,
        scope: AbiExecutionScope,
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
            scope,
            cancel: cancel.clone(),
            cancel_flag: Arc::clone(&cancel_flag),
            updates,
            reply: tx,
        })?;
        let outcome = await_with_cancel(&mut rx, &cancel, &cancel_flag)
            .await
            .map_err(|_| "isolated lua vm stopped before replying".to_string())?;
        cancel_guard.disarm();
        outcome
    }

    pub(crate) async fn call_command(
        &self,
        callback_key: String,
        args: String,
        scope: AbiExecutionScope,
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
            cancel: cancel.clone(),
            cancel_flag: Arc::clone(&cancel_flag),
            reply: tx,
        })?;
        let outcome = await_with_cancel(&mut rx, &cancel, &cancel_flag)
            .await
            .map_err(|_| "isolated lua vm stopped before replying".to_string())?;
        cancel_guard.disarm();
        outcome
    }

    pub(crate) async fn shutdown(&self, grace: Duration) {
        self.inner.shutdown.store(true, Ordering::SeqCst);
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
async fn run_vm_loop(
    extension_id: String,
    generation: u64,
    root_dir: Option<PathBuf>,
    config: JsonValue,
    callback_timeout: Duration,
    router: Arc<dyn HostServiceRouter>,
    shutdown: Arc<AtomicBool>,
    mut receiver: mpsc::UnboundedReceiver<VmCommand>,
    init_tx: std::sync::mpsc::SyncSender<Result<(), String>>,
) {
    let lua = Lua::new();
    let deadline: Rc<Cell<Option<Instant>>> = Rc::new(Cell::new(None));
    let active_cancel: Rc<RefCell<Option<Arc<AtomicBool>>>> = Rc::new(RefCell::new(None));
    let state = Rc::new(RefCell::new(IsolatedSetupState::new(
        extension_id,
        generation,
        root_dir,
        config,
        callback_timeout,
        router,
    )));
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

    while let Some(command) = receiver.recv().await {
        if shutdown.load(Ordering::Acquire) {
            break;
        }
        match command {
            VmCommand::Shutdown => break,
            VmCommand::ExecuteScript {
                source,
                script,
                scope,
                cancel,
                cancel_flag,
                reply,
            } => {
                let outcome = execute_script_on_vm(
                    &lua,
                    &state,
                    &deadline,
                    &active_cancel,
                    callback_timeout,
                    source,
                    script,
                    scope,
                    cancel,
                    cancel_flag,
                );
                let _ = reply.send(outcome);
            }
            VmCommand::Invoke {
                callback_key,
                payload,
                scope,
                cancel,
                cancel_flag,
                reply,
            } => {
                let res = invoke_on_vm(
                    &lua,
                    &state,
                    &deadline,
                    &active_cancel,
                    callback_timeout,
                    callback_key,
                    scope,
                    cancel,
                    cancel_flag,
                    None,
                    |lua, state| {
                        let event_val = json_to_lua(lua, &payload)
                            .map_err(|e| format!("failed to convert callback payload: {e}"))?;
                        let ctx = build_isolated_ctx(lua, state, None, None)
                            .map_err(|e| e.to_string())?;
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
                scope,
                cancel,
                cancel_flag,
                updates,
                reply,
            } => {
                let res = invoke_on_vm(
                    &lua,
                    &state,
                    &deadline,
                    &active_cancel,
                    callback_timeout,
                    callback_key,
                    scope,
                    cancel,
                    cancel_flag,
                    updates,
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
                cancel,
                cancel_flag,
                reply,
            } => {
                let res = invoke_on_vm(
                    &lua,
                    &state,
                    &deadline,
                    &active_cancel,
                    callback_timeout,
                    callback_key,
                    scope,
                    cancel,
                    cancel_flag,
                    None,
                    |lua, state| {
                        let args_val =
                            Value::String(lua.create_string(&args).map_err(|e| e.to_string())?);
                        let ctx = build_isolated_ctx(lua, state, None, None)
                            .map_err(|e| e.to_string())?;
                        Ok(vec![args_val, Value::Table(ctx)])
                    },
                );
                let _ = reply.send(res);
            }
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
    {
        let mut st = state.borrow_mut();
        st.registrations.clear();
        st.accepting = true;
        st.active_call = Some(ActiveVmCall {
            scope,
            cancel,
            updates: None,
            deadline: Some(at),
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
    cancel: CancellationToken,
    cancel_flag: Arc<AtomicBool>,
    updates: Option<ToolUpdateSender>,
    build_args: F,
) -> Result<LuaReply, String>
where
    F: FnOnce(&Lua, &Rc<RefCell<IsolatedSetupState>>) -> Result<Vec<Value>, String>,
{
    if cancel_flag.load(Ordering::Acquire) || cancel.is_cancelled() {
        return Err("extension callback cancelled".to_string());
    }
    let at = Instant::now() + callback_timeout;
    let previous = state.borrow_mut().active_call.replace(ActiveVmCall {
        scope,
        cancel,
        updates,
        deadline: Some(at),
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
        *active_cancel.borrow_mut() = Some(cancel_flag);
        deadline.set(Some(at));
        let call_res = func
            .call::<Value>(mlua::MultiValue::from_vec(args))
            .map_err(|e| e.to_string())
            .and_then(reply_from_value);
        deadline.set(None);
        *active_cancel.borrow_mut() = None;
        call_res
    })();
    state.borrow_mut().active_call = previous;
    result
}
