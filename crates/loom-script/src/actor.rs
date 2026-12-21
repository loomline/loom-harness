//! Dedicated Rust thread and channel actor owning one Lua VM generation.
//!
//! Each published generation gets one OS thread with a current-thread Tokio
//! runtime and a `LocalSet`; the `!Send` `mlua::Lua` state never leaves that
//! thread. Rust callers send owned commands (with the generation and JSON-safe
//! payloads) through a channel and await an owned reply. Commands execute one at
//! a time in arrival order, so callbacks on one host serialize deterministically
//! while separate generations are fully independent.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use futures::channel::mpsc::UnboundedSender as EventSender;
use loom_core::{CancellationToken, LoomError, ModelEvent, ToolUpdateSender};
use loom_ext::{ExtensionContext, Generation};
use mlua::{HookTriggers, Lua, Value, VmState};
use serde_json::Value as JsonValue;
use tokio::sync::{mpsc, oneshot};

use crate::convert::{LuaReply, json_to_lua, lua_to_json, reply_from_value};
use crate::lua_api::setup_lua;
use crate::provider::parse_provider_event;
use crate::reentrant::{ReentrantRequest, ReentrantStack};
use crate::registrations::{RegistrationDescriptor, SetupState};
use crate::runtime::{
    RuntimeErrors, append_entry_function, callback, callback_ctx_table, command_ctx_table,
    tool_ctx_table,
};

pub(crate) struct ScriptOutcome {
    pub(crate) error: Option<String>,
    pub(crate) registrations: Vec<RegistrationDescriptor>,
}

struct ActorMessage {
    generation: Generation,
    command: ActorCommand,
}

enum ActorCommand {
    ExecuteScript {
        context: ExtensionContext,
        source: String,
        script: String,
        reply: oneshot::Sender<ScriptOutcome>,
    },
    Invoke {
        context: ExtensionContext,
        callback_key: String,
        payload: JsonValue,
        reply: oneshot::Sender<Result<LuaReply, String>>,
    },
    Tool {
        context: ExtensionContext,
        callback_key: String,
        args: JsonValue,
        call_id: String,
        tool_name: String,
        cancel: CancellationToken,
        updates: Option<ToolUpdateSender>,
        reply: oneshot::Sender<Result<LuaReply, String>>,
    },
    Command {
        context: ExtensionContext,
        callback_key: String,
        args: String,
        reply: oneshot::Sender<Result<LuaReply, String>>,
    },
    Stream {
        context: ExtensionContext,
        callback_key: String,
        name: String,
        request: JsonValue,
        events: EventSender<ModelEvent>,
    },
}

struct ActorInner {
    sender: Mutex<Option<mpsc::UnboundedSender<ActorMessage>>>,
    join: Mutex<Option<JoinHandle<()>>>,
    shutdown: Arc<AtomicBool>,
    runtime_errors: Arc<RuntimeErrors>,
    reentrant: ReentrantStack,
}

impl Drop for ActorInner {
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

/// Cheap cloneable handle to one generation actor. Dropping the last handle
/// wakes and joins the actor thread after any in-flight command completes.
#[derive(Clone)]
pub(crate) struct ActorHandle {
    generation: Generation,
    inner: Arc<ActorInner>,
}

impl ActorHandle {
    pub(crate) fn record_error(&self, source: impl Into<String>, message: impl Into<String>) {
        self.inner.runtime_errors.record(source, message);
    }

    pub(crate) fn take_errors(&self) -> Vec<crate::ExtensionError> {
        self.inner.runtime_errors.take()
    }

    fn send(&self, command: ActorCommand) -> Result<(), String> {
        let sender = self.inner.sender.lock().unwrap_or_else(|e| e.into_inner());
        let Some(sender) = sender.as_ref() else {
            return Err("extension actor is shut down".to_string());
        };
        sender
            .send(ActorMessage {
                generation: self.generation,
                command,
            })
            .map_err(|_| "extension actor is shut down".to_string())
    }

    pub(crate) fn execute_script_blocking(
        &self,
        context: ExtensionContext,
        source: String,
        script: String,
    ) -> Result<ScriptOutcome, String> {
        let (tx, rx) = oneshot::channel();
        self.send(ActorCommand::ExecuteScript {
            context,
            source,
            script,
            reply: tx,
        })?;
        futures::executor::block_on(rx)
            .map_err(|_| "extension actor stopped before replying".to_string())
    }

    pub(crate) async fn invoke(
        &self,
        callback_key: String,
        payload: JsonValue,
        context: ExtensionContext,
    ) -> Result<LuaReply, String> {
        if let Some(sender) = self.inner.reentrant.top() {
            let (tx, rx) = oneshot::channel();
            sender
                .send(ReentrantRequest::Invoke {
                    context,
                    callback_key,
                    payload,
                    reply: tx,
                })
                .map_err(|_| "nested tool bridge stopped before replying".to_string())?;
            return rx
                .await
                .map_err(|_| "nested tool bridge stopped before replying".to_string())?;
        }
        let (tx, rx) = oneshot::channel();
        self.send(ActorCommand::Invoke {
            context,
            callback_key,
            payload,
            reply: tx,
        })?;
        rx.await
            .map_err(|_| "extension actor stopped before replying".to_string())?
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn call_tool(
        &self,
        callback_key: String,
        args: JsonValue,
        context: ExtensionContext,
        call_id: String,
        tool_name: String,
        cancel: CancellationToken,
        updates: Option<ToolUpdateSender>,
    ) -> Result<LuaReply, String> {
        if let Some(sender) = self.inner.reentrant.top() {
            let (tx, rx) = oneshot::channel();
            sender
                .send(ReentrantRequest::Tool {
                    context,
                    callback_key,
                    args,
                    call_id,
                    tool_name,
                    cancel,
                    updates,
                    reply: tx,
                })
                .map_err(|_| "nested tool bridge stopped before replying".to_string())?;
            return rx
                .await
                .map_err(|_| "nested tool bridge stopped before replying".to_string())?;
        }
        let (tx, rx) = oneshot::channel();
        self.send(ActorCommand::Tool {
            context,
            callback_key,
            args,
            call_id,
            tool_name,
            cancel,
            updates,
            reply: tx,
        })?;
        rx.await
            .map_err(|_| "extension actor stopped before replying".to_string())?
    }

    pub(crate) async fn call_command(
        &self,
        callback_key: String,
        args: String,
        context: ExtensionContext,
    ) -> Result<LuaReply, String> {
        if let Some(sender) = self.inner.reentrant.top() {
            let (tx, rx) = oneshot::channel();
            sender
                .send(ReentrantRequest::Command {
                    context,
                    callback_key,
                    args,
                    reply: tx,
                })
                .map_err(|_| "nested tool bridge stopped before replying".to_string())?;
            return rx
                .await
                .map_err(|_| "nested tool bridge stopped before replying".to_string())?;
        }
        let (tx, rx) = oneshot::channel();
        self.send(ActorCommand::Command {
            context,
            callback_key,
            args,
            reply: tx,
        })?;
        rx.await
            .map_err(|_| "extension actor stopped before replying".to_string())?
    }

    pub(crate) fn send_stream(
        &self,
        callback_key: String,
        name: String,
        request: JsonValue,
        context: ExtensionContext,
        events: EventSender<ModelEvent>,
    ) -> Result<(), String> {
        if self.inner.reentrant.top().is_some() {
            return Err("provider stream unsupported during nested tool execution".to_string());
        }
        self.send(ActorCommand::Stream {
            context,
            callback_key,
            name,
            request,
            events,
        })
    }
}

fn fail_stream(
    name: &str,
    message: String,
    events: &EventSender<ModelEvent>,
    runtime_errors: &RuntimeErrors,
) {
    runtime_errors.record(format!("provider:{name}"), message.clone());
    let _ = events.unbounded_send(ModelEvent::Error(LoomError::provider(format!(
        "extension provider `{name}` failed: {message}"
    ))));
}

struct Actor {
    generation: Generation,
    lua: Lua,
    state: Rc<RefCell<SetupState>>,
    workspace: PathBuf,
    config_dir: Option<PathBuf>,
    runtime_errors: Arc<RuntimeErrors>,
    deadline: Rc<Cell<Option<Instant>>>,
    callback_timeout: Duration,
}

impl Actor {
    fn arm_deadline(&self) {
        self.deadline
            .set(Some(Instant::now() + self.callback_timeout));
    }

    fn disarm_deadline(&self) {
        self.deadline.set(None);
    }

    async fn handle(&mut self, message: ActorMessage) {
        let generation = self.state_generation();
        if message.generation != generation {
            let stale = format!(
                "stale extension generation: actor is generation {}, message is generation {}",
                generation, message.generation
            );
            match message.command {
                ActorCommand::ExecuteScript { reply, .. } => {
                    let _ = reply.send(ScriptOutcome {
                        error: Some(stale),
                        registrations: Vec::new(),
                    });
                }
                ActorCommand::Invoke { reply, .. }
                | ActorCommand::Tool { reply, .. }
                | ActorCommand::Command { reply, .. } => {
                    let _ = reply.send(Err(stale));
                }
                ActorCommand::Stream { name, events, .. } => {
                    fail_stream(&name, stale, &events, &self.runtime_errors);
                }
            }
            return;
        }
        match message.command {
            ActorCommand::ExecuteScript {
                context,
                source,
                script,
                reply,
            } => {
                let outcome = self.execute_script(context, source, script).await;
                let _ = reply.send(outcome);
            }
            ActorCommand::Invoke {
                context,
                callback_key,
                payload,
                reply,
            } => {
                let result = match build_invoke_args(
                    &self.lua,
                    &self.state,
                    &self.workspace,
                    self.config_dir.as_deref(),
                    &context,
                    payload,
                ) {
                    Ok(args) => self.invoke_callback(context, args, callback_key).await,
                    Err(error) => Err(error),
                };
                let _ = reply.send(result);
            }
            ActorCommand::Tool {
                context,
                callback_key,
                args,
                call_id,
                tool_name,
                cancel,
                updates,
                reply,
            } => {
                let result = match build_tool_args(
                    &self.lua,
                    &self.state,
                    &self.workspace,
                    self.config_dir.as_deref(),
                    &context,
                    args,
                    &call_id,
                    &tool_name,
                    cancel,
                    updates,
                ) {
                    Ok(args) => self.invoke_callback(context, args, callback_key).await,
                    Err(error) => Err(error),
                };
                let _ = reply.send(result);
            }
            ActorCommand::Command {
                context,
                callback_key,
                args,
                reply,
            } => {
                let result = match build_command_args(
                    &self.lua,
                    &self.state,
                    &self.workspace,
                    self.config_dir.as_deref(),
                    &context,
                    args,
                ) {
                    Ok(args) => self.invoke_callback(context, args, callback_key).await,
                    Err(error) => Err(error),
                };
                let _ = reply.send(result);
            }
            ActorCommand::Stream {
                context,
                callback_key,
                name,
                request,
                events,
            } => {
                self.stream(context, callback_key, name, request, &events)
                    .await;
                events.close_channel();
            }
        }
    }

    fn state_generation(&self) -> Generation {
        self.generation
    }
}

#[allow(clippy::too_many_arguments)]
fn build_invoke_args(
    lua: &Lua,
    state: &Rc<RefCell<SetupState>>,
    workspace: &Path,
    config_dir: Option<&Path>,
    context: &ExtensionContext,
    payload: JsonValue,
) -> Result<Vec<Value>, String> {
    let value = json_to_lua(lua, &payload)
        .map_err(|error| format!("failed to convert callback payload: {error}"))?;
    let append_entry = append_entry_function(lua).map_err(|error| error.to_string())?;
    let ctx = callback_ctx_table(lua, workspace, config_dir, append_entry, context, state)
        .map_err(|error| error.to_string())?;
    Ok(vec![value, Value::Table(ctx)])
}

#[allow(clippy::too_many_arguments)]
fn build_tool_args(
    lua: &Lua,
    state: &Rc<RefCell<SetupState>>,
    workspace: &Path,
    config_dir: Option<&Path>,
    context: &ExtensionContext,
    args: JsonValue,
    call_id: &str,
    tool_name: &str,
    cancel: CancellationToken,
    updates: Option<ToolUpdateSender>,
) -> Result<Vec<Value>, String> {
    let args = json_to_lua(lua, &args)
        .map_err(|error| format!("failed to convert arguments to Lua: {error}"))?;
    let append_entry = append_entry_function(lua).map_err(|error| error.to_string())?;
    let ctx = tool_ctx_table(
        lua,
        call_id,
        tool_name,
        workspace,
        config_dir,
        cancel,
        updates,
        append_entry,
        context,
        state,
    )
    .map_err(|error| error.to_string())?;
    Ok(vec![args, Value::Table(ctx)])
}

fn build_command_args(
    lua: &Lua,
    state: &Rc<RefCell<SetupState>>,
    workspace: &Path,
    config_dir: Option<&Path>,
    context: &ExtensionContext,
    args: String,
) -> Result<Vec<Value>, String> {
    let append_entry = append_entry_function(lua).map_err(|error| error.to_string())?;
    let ctx = command_ctx_table(lua, workspace, config_dir, append_entry, context, state)
        .map_err(|error| error.to_string())?;
    let args = Value::String(
        lua.create_string(&args)
            .map_err(|error| error.to_string())?,
    );
    Ok(vec![args, Value::Table(ctx)])
}

fn invoke_reentrant(
    lua: &Lua,
    state: &Rc<RefCell<SetupState>>,
    context: &ExtensionContext,
    args: Vec<Value>,
    callback_key: &str,
) -> Result<LuaReply, String> {
    let (deadline, callback_timeout) = {
        let state = state.borrow();
        (Rc::clone(&state.deadline), state.callback_timeout)
    };
    let previous_deadline = deadline.get();
    match previous_deadline {
        Some(at) if Instant::now() >= at => {
            return Err(format!(
                "extension callback timed out after {} ms",
                callback_timeout.as_millis()
            ));
        }
        Some(_) => {}
        None => deadline.set(Some(Instant::now() + callback_timeout)),
    }
    let func = match callback(lua, callback_key) {
        Ok(func) => func,
        Err(error) => {
            deadline.set(previous_deadline);
            return Err(error.to_string());
        }
    };
    let previous = {
        let mut state = state.borrow_mut();
        state.active_context.replace(context.clone())
    };
    let result = func
        .call::<Value>(mlua::MultiValue::from_vec(args))
        .map_err(|e| e.to_string())
        .and_then(reply_from_value);
    state.borrow_mut().active_context = previous;
    deadline.set(previous_deadline);
    result
}

pub(crate) fn handle_reentrant_request(
    lua: &Lua,
    state: &Rc<RefCell<SetupState>>,
    workspace: &Path,
    config_dir: Option<&Path>,
    request: ReentrantRequest,
) {
    match request {
        ReentrantRequest::Invoke {
            context,
            callback_key,
            payload,
            reply,
        } => {
            let result =
                match build_invoke_args(lua, state, workspace, config_dir, &context, payload) {
                    Ok(args) => invoke_reentrant(lua, state, &context, args, &callback_key),
                    Err(error) => Err(error),
                };
            context.flush_runtime_inputs();
            let _ = reply.send(result);
        }
        ReentrantRequest::Tool {
            context,
            callback_key,
            args,
            call_id,
            tool_name,
            cancel,
            updates,
            reply,
        } => {
            let result = match build_tool_args(
                lua, state, workspace, config_dir, &context, args, &call_id, &tool_name, cancel,
                updates,
            ) {
                Ok(args) => invoke_reentrant(lua, state, &context, args, &callback_key),
                Err(error) => Err(error),
            };
            context.flush_runtime_inputs();
            let _ = reply.send(result);
        }
        ReentrantRequest::Command {
            context,
            callback_key,
            args,
            reply,
        } => {
            let result = match build_command_args(lua, state, workspace, config_dir, &context, args)
            {
                Ok(args) => invoke_reentrant(lua, state, &context, args, &callback_key),
                Err(error) => Err(error),
            };
            context.flush_runtime_inputs();
            let _ = reply.send(result);
        }
    }
}

impl Actor {
    async fn execute_script(
        &mut self,
        context: ExtensionContext,
        source: String,
        script: String,
    ) -> ScriptOutcome {
        {
            let mut state = self.state.borrow_mut();
            state.take_registrations();
            state.active_context = Some(context);
            state.accepting = true;
        }
        let chunk_name = format!("@{source}");
        self.arm_deadline();
        let error = match self.lua.load(&script).set_name(chunk_name).exec() {
            Ok(()) => None,
            Err(error) => Some(error.to_string()),
        };
        self.disarm_deadline();
        let registrations = {
            let mut state = self.state.borrow_mut();
            state.accepting = false;
            state.active_context = None;
            state.take_registrations()
        };
        ScriptOutcome {
            error,
            registrations,
        }
    }

    async fn invoke_callback(
        &mut self,
        context: ExtensionContext,
        args: Vec<Value>,
        callback_key: String,
    ) -> Result<LuaReply, String> {
        let func = callback(&self.lua, &callback_key).map_err(|e| e.to_string())?;
        let previous = {
            let mut state = self.state.borrow_mut();
            state.active_context.replace(context)
        };
        self.arm_deadline();
        let result = func
            .call::<Value>(mlua::MultiValue::from_vec(args))
            .map_err(|e| e.to_string())
            .and_then(reply_from_value);
        self.disarm_deadline();
        self.state.borrow_mut().active_context = previous;
        result
    }

    async fn stream(
        &mut self,
        context: ExtensionContext,
        callback_key: String,
        name: String,
        request: JsonValue,
        events: &EventSender<ModelEvent>,
    ) {
        let request_value = match json_to_lua(&self.lua, &request) {
            Ok(value) => value,
            Err(error) => {
                fail_stream(
                    &name,
                    format!("failed to convert request to Lua: {error}"),
                    events,
                    &self.runtime_errors,
                );
                return;
            }
        };
        let func = match callback(&self.lua, &callback_key) {
            Ok(func) => func,
            Err(error) => {
                fail_stream(&name, error.to_string(), events, &self.runtime_errors);
                return;
            }
        };
        let emitted = Rc::new(Cell::new(0usize));
        let emit_counter = Rc::clone(&emitted);
        let emit_events = events.clone();
        let emit_name = name.clone();
        let emit_fn = match self
            .lua
            .create_function(move |_, item: Value| -> mlua::Result<bool> {
                let json = lua_to_json(item).map_err(|error| {
                    mlua::Error::RuntimeError(format!(
                        "invalid model event from extension provider `{}`: {error}",
                        emit_name
                    ))
                })?;
                let event =
                    parse_provider_event(json, &emit_name).map_err(mlua::Error::RuntimeError)?;
                emit_counter.set(emit_counter.get() + 1);
                Ok(emit_events.unbounded_send(event).is_ok())
            }) {
            Ok(func) => func,
            Err(error) => {
                fail_stream(
                    &name,
                    format!("failed to create emit callback: {error}"),
                    events,
                    &self.runtime_errors,
                );
                return;
            }
        };

        let flush_context = context.clone();
        let previous = {
            let mut state = self.state.borrow_mut();
            state.active_context.replace(context)
        };
        self.arm_deadline();
        let result = func.call::<Value>((request_value, emit_fn));
        self.disarm_deadline();
        self.state.borrow_mut().active_context = previous;
        flush_context.flush_runtime_inputs();

        match result {
            Ok(value) => {
                if emitted.get() > 0 {
                    // Streaming emit takes precedence; a returned array is
                    // ignored to avoid emitting the same events twice.
                    return;
                }
                self.emit_returned(&name, value, events);
            }
            Err(error) => {
                fail_stream(&name, error.to_string(), events, &self.runtime_errors);
            }
        }
    }

    fn emit_returned(&self, name: &str, value: Value, events: &EventSender<ModelEvent>) {
        let json = match value {
            Value::Table(_) => match lua_to_json(value) {
                Ok(json) => json,
                Err(error) => {
                    fail_stream(name, error, events, &self.runtime_errors);
                    return;
                }
            },
            other => {
                fail_stream(
                    name,
                    format!(
                        "stream callback must return a table of events, got {}",
                        other.type_name()
                    ),
                    events,
                    &self.runtime_errors,
                );
                return;
            }
        };
        let items = match json {
            JsonValue::Array(items) => items,
            JsonValue::Object(map) if map.is_empty() => Vec::new(),
            other => {
                fail_stream(
                    name,
                    format!("stream callback must return an array table of events, got {other}"),
                    events,
                    &self.runtime_errors,
                );
                return;
            }
        };
        for item in items {
            match parse_provider_event(item, name) {
                Ok(event) => {
                    let _ = events.unbounded_send(event);
                }
                Err(message) => {
                    self.runtime_errors
                        .record(format!("provider:{name}"), message.clone());
                    let _ = events.unbounded_send(ModelEvent::Error(LoomError::provider(message)));
                }
            }
        }
    }
}

/// Spawns a dedicated Lua actor thread for `generation`.
pub(crate) fn spawn_actor(
    generation: Generation,
    workspace: PathBuf,
    config_dir: Option<PathBuf>,
    callback_timeout: Duration,
    model_catalog: Option<JsonValue>,
) -> Result<ActorHandle, String> {
    let runtime_errors = Arc::new(RuntimeErrors::new());
    let shutdown = Arc::new(AtomicBool::new(false));
    let reentrant = ReentrantStack::new();
    let (sender, receiver) = mpsc::unbounded_channel();
    let (init_tx, init_rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);
    let thread_errors = Arc::clone(&runtime_errors);
    let thread_shutdown = Arc::clone(&shutdown);
    let thread_reentrant = reentrant.clone();
    let thread_workspace = workspace.clone();
    let thread_config_dir = config_dir.clone();
    let join = std::thread::Builder::new()
        .name(format!("loom-lua-gen-{}", generation))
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
                let lua = Lua::new();
                let deadline: Rc<Cell<Option<Instant>>> = Rc::new(Cell::new(None));
                let state = Rc::new(RefCell::new(SetupState::new(
                    thread_reentrant,
                    model_catalog,
                    Rc::clone(&deadline),
                    callback_timeout,
                )));
                if let Err(error) = setup_lua(&lua, &state) {
                    let _ = init_tx.send(Err(error.to_string()));
                    return;
                }
                let hook_deadline = Rc::clone(&deadline);
                let timeout_ms = callback_timeout.as_millis();
                lua.set_hook(
                    HookTriggers::new().every_nth_instruction(1_000),
                    move |_lua, _debug| {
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
                let mut actor = Actor {
                    generation,
                    lua,
                    state,
                    workspace: thread_workspace,
                    config_dir: thread_config_dir,
                    runtime_errors: thread_errors,
                    deadline,
                    callback_timeout,
                };
                let mut receiver = receiver;
                while let Some(message) = receiver.recv().await {
                    if thread_shutdown.load(Ordering::SeqCst) {
                        break;
                    }
                    actor.handle(message).await;
                }
            });
        })
        .map_err(|error| format!("failed to spawn extension actor thread: {error}"))?;
    match init_rx.recv() {
        Ok(Ok(())) => Ok(ActorHandle {
            generation,
            inner: Arc::new(ActorInner {
                sender: Mutex::new(Some(sender)),
                join: Mutex::new(Some(join)),
                shutdown,
                runtime_errors,
                reentrant,
            }),
        }),
        Ok(Err(error)) => {
            let _ = join.join();
            Err(error)
        }
        Err(error) => {
            let _ = join.join();
            Err(format!("extension actor failed to initialize: {error}"))
        }
    }
}
