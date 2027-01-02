//! Isolated Lua VM actor event loop, re-entrant notification pump, and
//! chunk/callback execution helpers.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use loom_core::{CancellationToken, ToolUpdateSender};
use loom_ext::abi::{AbiExecutionScope, CallLease, HostServiceRouter};
use mlua::{HookTriggers, Lua, Value, VmState};
use serde_json::Value as JsonValue;
use tokio::sync::mpsc;

use crate::convert::{LuaReply, json_to_lua, reply_from_value};
use crate::isolated::bridge::build_isolated_ctx;
use crate::isolated::lua_api::{
    CALLBACKS_KEY, IsolatedSetupState, IsolatedVmConfig, setup_isolated_lua,
};
use crate::isolated::stream::{StreamVmContext, handle_stream_provider};
use crate::thread_bridge::{ActiveCancelSlotGuard, create_sandboxed_lua};

use super::{
    ActiveVmCall, INSTRUCTION_HOOK_INTERVAL, ScriptLoadOutcome, StreamProviderRequest, VmCommand,
};

pub(super) struct VmLoopParams {
    pub(super) config: IsolatedVmConfig,
    pub(super) router: Arc<dyn HostServiceRouter>,
    pub(super) bridge_handle: tokio::runtime::Handle,
    pub(super) shutdown: Arc<AtomicBool>,
    pub(super) vm_cancel: CancellationToken,
    pub(super) active_call_cancel: Arc<Mutex<Option<CancellationToken>>>,
    pub(super) runtime_errors: Arc<Mutex<Vec<String>>>,
    pub(super) receiver: mpsc::UnboundedReceiver<VmCommand>,
    pub(super) init_tx: std::sync::mpsc::SyncSender<Result<(), String>>,
}

struct VmLoopCtx<'a> {
    lua: &'a Lua,
    state: &'a Rc<RefCell<IsolatedSetupState>>,
    deadline: &'a Rc<Cell<Option<Instant>>>,
    active_cancel: &'a Rc<RefCell<Option<Arc<AtomicBool>>>>,
    callback_timeout: Duration,
    runtime_errors: &'a Arc<Mutex<Vec<String>>>,
}

struct ExecuteScriptRequest {
    source: String,
    script: String,
    scope: AbiExecutionScope,
    call_lease: Option<CallLease>,
    cancel: CancellationToken,
    cancel_flag: Arc<AtomicBool>,
}

struct InvokeRequest {
    callback_key: String,
    scope: AbiExecutionScope,
    call_lease: Option<CallLease>,
    cancel: CancellationToken,
    cancel_flag: Arc<AtomicBool>,
    updates: Option<ToolUpdateSender>,
    call_id: Option<String>,
    resume: Option<loom_core::ToolResumeContext>,
}

const MAX_REENTRANT_DEPTH: usize = 16;

struct ReentrantDepthGuard {
    depth: Rc<Cell<usize>>,
}

impl ReentrantDepthGuard {
    fn enter(depth: &Rc<Cell<usize>>) -> Option<Self> {
        let current = depth.get();
        if current >= MAX_REENTRANT_DEPTH {
            return None;
        }
        depth.set(current + 1);
        Some(Self {
            depth: Rc::clone(depth),
        })
    }
}

impl Drop for ReentrantDepthGuard {
    fn drop(&mut self) {
        self.depth.set(self.depth.get().saturating_sub(1));
    }
}

/// Returns true for commands that may safely execute re-entrantly while the VM
/// thread is parked inside `router_pump` (which is only entered by re-entrant
/// router bridges such as nested `ctx.execute_tool`).
fn is_reentrant_safe(command: &VmCommand) -> bool {
    match command {
        VmCommand::Shutdown | VmCommand::ClearEphemeral | VmCommand::Tool { .. } => true,
        VmCommand::Invoke { callback_key, .. } => {
            callback_key.starts_with("lifecycle:extension_input_result:")
                || callback_key.starts_with("hook:")
                || callback_key.starts_with("mw:")
                || callback_key.starts_with("custom_point:")
        }
        VmCommand::ExecuteScript { .. }
        | VmCommand::Command { .. }
        | VmCommand::StreamProvider { .. } => false,
    }
}

fn dispatch_vm_command(command: VmCommand, ctx: &VmLoopCtx<'_>) -> bool {
    match command {
        VmCommand::Shutdown => return true,
        VmCommand::ClearEphemeral => {
            ctx.state.borrow_mut().ephemeral.clear();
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
                ctx,
                ExecuteScriptRequest {
                    source,
                    script,
                    scope,
                    call_lease,
                    cancel,
                    cancel_flag,
                },
            );
            let _ = reply.send(outcome);
        }
        VmCommand::Invoke {
            callback_key,
            payload,
            scope,
            call_lease,
            lease_guards,
            cancel,
            cancel_flag,
            reply,
        } => {
            let _lease_guards = lease_guards;
            let res = invoke_on_vm(
                ctx,
                InvokeRequest {
                    callback_key,
                    scope,
                    call_lease,
                    cancel,
                    cancel_flag,
                    updates: None,
                    call_id: None,
                    resume: None,
                },
                |lua, state| {
                    let event_val = json_to_lua(lua, &payload)
                        .map_err(|e| format!("failed to convert callback payload: {e}"))?;
                    let call_ctx =
                        build_isolated_ctx(lua, state, None, None).map_err(|e| e.to_string())?;
                    Ok(vec![event_val, Value::Table(call_ctx)])
                },
            );
            let _ = reply.send(res);
            drop(_lease_guards);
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
                ctx,
                InvokeRequest {
                    callback_key,
                    scope,
                    call_lease,
                    cancel,
                    cancel_flag,
                    updates,
                    call_id: Some(call_id.clone()),
                    resume,
                },
                |lua, state| {
                    let args_val = json_to_lua(lua, &args)
                        .map_err(|e| format!("failed to convert tool arguments: {e}"))?;
                    let call_ctx = build_isolated_ctx(lua, state, Some(&call_id), Some(&tool_name))
                        .map_err(|e| e.to_string())?;
                    Ok(vec![args_val, Value::Table(call_ctx)])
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
                ctx,
                InvokeRequest {
                    callback_key,
                    scope,
                    call_lease,
                    cancel,
                    cancel_flag,
                    updates: None,
                    call_id: None,
                    resume: None,
                },
                |lua, state| {
                    let args_val =
                        Value::String(lua.create_string(&args).map_err(|e| e.to_string())?);
                    let call_ctx =
                        build_isolated_ctx(lua, state, None, None).map_err(|e| e.to_string())?;
                    Ok(vec![args_val, Value::Table(call_ctx)])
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
                StreamVmContext {
                    lua: ctx.lua,
                    state: ctx.state,
                    deadline: ctx.deadline,
                    active_cancel: ctx.active_cancel,
                    callback_timeout: ctx.callback_timeout,
                    runtime_errors: ctx.runtime_errors,
                },
                StreamProviderRequest {
                    callback_key,
                    name,
                    request,
                    scope,
                    call_lease,
                    cancel,
                    events,
                },
            );
        }
    }
    false
}

pub(super) async fn run_vm_loop(params: VmLoopParams) {
    let VmLoopParams {
        config,
        router,
        bridge_handle,
        shutdown,
        vm_cancel,
        active_call_cancel,
        runtime_errors,
        receiver,
        init_tx,
    } = params;
    let callback_timeout = config.callback_timeout;
    let lua = match create_sandboxed_lua() {
        Ok(lua) => lua,
        Err(error) => {
            let _ = init_tx.send(Err(error.to_string()));
            return;
        }
    };
    let deadline: Rc<Cell<Option<Instant>>> = Rc::new(Cell::new(None));
    let active_cancel: Rc<RefCell<Option<Arc<AtomicBool>>>> = Rc::new(RefCell::new(None));
    let mut initial_state = IsolatedSetupState::new(config, router);
    initial_state.bridge_handle = Some(bridge_handle.clone());
    initial_state.shutdown = Arc::clone(&shutdown);
    initial_state.vm_cancel = vm_cancel;
    initial_state.active_call_cancel = active_call_cancel;
    let state = Rc::new(RefCell::new(initial_state));
    let shared_rx = Rc::new(RefCell::new(receiver));
    let deferred: Rc<RefCell<VecDeque<VmCommand>>> = Rc::new(RefCell::new(VecDeque::new()));
    let reentrant_depth: Rc<Cell<usize>> = Rc::new(Cell::new(0));
    {
        let pump_lua = lua.clone();
        let pump_state = Rc::clone(&state);
        let pump_deadline = Rc::clone(&deadline);
        let pump_cancel = Rc::clone(&active_cancel);
        let pump_errors = Arc::clone(&runtime_errors);
        let pump_shutdown = Arc::clone(&shutdown);
        let pump_rx = Rc::clone(&shared_rx);
        let pump_deferred = Rc::clone(&deferred);
        let pump_depth = Rc::clone(&reentrant_depth);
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
                    if pump_shutdown.load(Ordering::Acquire) {
                        cancel_for_timeout.cancel();
                        break Err(mlua::Error::RuntimeError(format!(
                            "{what}: extension vm shutting down"
                        )));
                    }
                    if let Some(cmd) = next_cmd {
                        if !is_reentrant_safe(&cmd) {
                            pump_deferred.borrow_mut().push_back(cmd);
                            continue;
                        }
                        let Some(_depth_guard) = ReentrantDepthGuard::enter(&pump_depth) else {
                            let err_msg = format!(
                                "{what}: maximum re-entrant callback depth ({MAX_REENTRANT_DEPTH}) exceeded"
                            );
                            if let VmCommand::Invoke { reply, .. } = cmd {
                                let _ = reply.send(Err(err_msg.clone()));
                            } else if let VmCommand::Tool { reply, .. } = cmd {
                                let _ = reply.send(Err(err_msg.clone()));
                            }
                            cancel_for_timeout.cancel();
                            break Err(mlua::Error::RuntimeError(err_msg));
                        };
                        let pump_ctx = VmLoopCtx {
                            lua: &pump_lua,
                            state: &pump_state,
                            deadline: &pump_deadline,
                            active_cancel: &pump_cancel,
                            callback_timeout: timeout,
                            runtime_errors: &pump_errors,
                        };
                        let stop = dispatch_vm_command(cmd, &pump_ctx);
                        if stop {
                            pump_shutdown.store(true, Ordering::SeqCst);
                            cancel_for_timeout.cancel();
                            break Err(mlua::Error::RuntimeError(format!(
                                "{what}: extension vm shutting down"
                            )));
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
        let buffered = deferred.borrow_mut().pop_front();
        let command = match buffered {
            Some(cmd) => cmd,
            None => {
                let next = std::future::poll_fn(|cx| shared_rx.borrow_mut().poll_recv(cx)).await;
                let Some(cmd) = next else {
                    break;
                };
                cmd
            }
        };
        if shutdown.load(Ordering::Acquire) {
            break;
        }
        let loop_ctx = VmLoopCtx {
            lua: &lua,
            state: &state,
            deadline: &deadline,
            active_cancel: &active_cancel,
            callback_timeout,
            runtime_errors: &runtime_errors,
        };
        if dispatch_vm_command(command, &loop_ctx) {
            break;
        }
    }
}

fn execute_script_on_vm(ctx: &VmLoopCtx<'_>, req: ExecuteScriptRequest) -> ScriptLoadOutcome {
    let ExecuteScriptRequest {
        source,
        script,
        scope,
        call_lease,
        cancel,
        cancel_flag,
    } = req;
    let VmLoopCtx {
        lua,
        state,
        deadline,
        active_cancel,
        callback_timeout,
        ..
    } = ctx;
    if cancel_flag.load(Ordering::Acquire) || cancel.is_cancelled() {
        return ScriptLoadOutcome {
            error: Some("extension script load cancelled".to_string()),
            registrations: Vec::new(),
        };
    }
    let at = Instant::now() + *callback_timeout;
    let (slot, shutdown) = {
        let st = state.borrow();
        (Arc::clone(&st.active_call_cancel), Arc::clone(&st.shutdown))
    };
    let _slot_guard = ActiveCancelSlotGuard::enter(&slot, &shutdown, cancel.clone());
    let (prev_accepting, prev_active_call) = {
        let mut st = state.borrow_mut();
        st.registrations.clear();
        let prev_accepting = st.accepting;
        st.accepting = true;
        let prev_active_call = st.active_call.replace(ActiveVmCall {
            scope,
            cancel,
            updates: None,
            deadline: Some(at),
            call_id: None,
            call_lease,
            resume: None,
        });
        (prev_accepting, prev_active_call)
    };
    let prev_cancel = active_cancel.borrow_mut().replace(cancel_flag);
    let prev_deadline = deadline.replace(Some(at));
    let chunk_name = format!("@{source}");
    let error = lua
        .load(&script)
        .set_name(chunk_name)
        .exec()
        .err()
        .map(|e| e.to_string());
    deadline.set(prev_deadline);
    *active_cancel.borrow_mut() = prev_cancel;
    let registrations = {
        let mut st = state.borrow_mut();
        st.accepting = prev_accepting;
        st.active_call = prev_active_call;
        std::mem::take(&mut st.registrations)
    };
    ScriptLoadOutcome {
        error,
        registrations,
    }
}

fn invoke_on_vm<F>(
    ctx: &VmLoopCtx<'_>,
    req: InvokeRequest,
    build_args: F,
) -> Result<LuaReply, String>
where
    F: FnOnce(&Lua, &Rc<RefCell<IsolatedSetupState>>) -> Result<Vec<Value>, String>,
{
    let InvokeRequest {
        callback_key,
        scope,
        call_lease,
        cancel,
        cancel_flag,
        updates,
        call_id,
        resume,
    } = req;
    let VmLoopCtx {
        lua,
        state,
        deadline,
        active_cancel,
        callback_timeout,
        ..
    } = ctx;
    if cancel_flag.load(Ordering::Acquire) || cancel.is_cancelled() {
        return Err("extension callback cancelled".to_string());
    }
    let at = Instant::now() + *callback_timeout;
    let (slot, shutdown) = {
        let st = state.borrow();
        (Arc::clone(&st.active_call_cancel), Arc::clone(&st.shutdown))
    };
    let _slot_guard = ActiveCancelSlotGuard::enter(&slot, &shutdown, cancel.clone());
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

#[cfg(test)]
mod tests {
    use super::*;
    use loom_ext::abi::{CapabilityGrant, ServiceCall, ServiceError};
    use std::sync::atomic::AtomicUsize;

    struct GateRouter {
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
        calls: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl HostServiceRouter for GateRouter {
        async fn invoke(&self, _call: ServiceCall) -> Result<JsonValue, ServiceError> {
            if self.calls.fetch_add(1, Ordering::AcqRel) == 0 {
                self.entered.notify_one();
                self.release.notified().await;
            }
            Ok(serde_json::json!({ "ok": true }))
        }

        fn supports_service(&self, _service: &str) -> bool {
            true
        }

        fn service_names(&self) -> Vec<String> {
            vec!["gate".to_string()]
        }
    }

    #[test]
    fn active_cancel_slot_guard_observes_shutdown_set_before_enter() {
        let slot = Arc::new(Mutex::new(None));
        let shutdown = AtomicBool::new(true);
        let token = CancellationToken::new();
        let _guard = ActiveCancelSlotGuard::enter(&slot, &shutdown, token.clone());
        assert!(token.is_cancelled());
    }

    #[tokio::test]
    async fn router_pump_defers_execute_script_until_outer_loop_drains() {
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let router = Arc::new(GateRouter {
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
            calls: AtomicUsize::new(0),
        });
        let grant = CapabilityGrant::from_requirements(
            [loom_ext::abi::TOOL_REGISTER],
            &loom_ext::abi::HostCapabilities::new()
                .with_capabilities([loom_ext::abi::TOOL_REGISTER]),
        )
        .unwrap();
        let handle = tokio::runtime::Handle::current();
        let vm = super::super::IsolatedVm::spawn(
            IsolatedVmConfig {
                extension_id: "reentrant-test".to_string(),
                generation: 1,
                root_dir: None,
                config: JsonValue::Null,
                grant,
                model_catalog: None,
                callback_timeout: Duration::from_secs(10),
            },
            router,
            Some(handle),
        )
        .unwrap();
        let initial = vm
            .execute_script(
                "init.lua".to_string(),
                r#"
loom.register_tool({
  name = "park",
  description = "parks in router_pump",
  parameters = { type = "object", properties = {} },
  execute = function(_, ctx)
    ctx.invoke("gate", "wait", {})
    return "ok"
  end
})
"#
                .to_string(),
                AbiExecutionScope::root("s1"),
                None,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(initial.error.is_none(), "{:?}", initial.error);
        let callback_key = match &initial.registrations[0] {
            crate::isolated::lua_api::IsolatedRegistration::Tool(spec) => spec.callback_key.clone(),
            other => panic!("unexpected registration: {other:?}"),
        };

        let vm_call = vm.clone();
        let tool_task = tokio::spawn(async move {
            vm_call
                .call_tool(super::super::ToolCallRequest {
                    callback_key,
                    args: serde_json::json!({}),
                    call_id: "c1".to_string(),
                    tool_name: "park".to_string(),
                    resume: None,
                    scope: AbiExecutionScope::root("s1"),
                    call_lease: None,
                    cancel: CancellationToken::new(),
                    updates: None,
                })
                .await
        });

        tokio::time::timeout(Duration::from_secs(2), entered.notified())
            .await
            .expect("tool should enter router_pump");

        // Enqueue a non-reentrant ExecuteScript while the VM is parked inside router_pump.
        let vm_load = vm.clone();
        let load_task = tokio::spawn(async move {
            vm_load
                .execute_script(
                    "second.lua".to_string(),
                    r#"
loom.register_tool({
  name = "after_park",
  description = "loaded after router_pump exits",
  parameters = { type = "object", properties = {} },
  execute = function(_, _ctx) return "ok" end
})
"#
                    .to_string(),
                    AbiExecutionScope::root("s1"),
                    None,
                    CancellationToken::new(),
                )
                .await
        });

        // Give router_pump time to receive ExecuteScript and buffer it.
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(
            !load_task.is_finished(),
            "ExecuteScript must be deferred until the active tool call finishes"
        );

        release.notify_one();
        let tool_res = tokio::time::timeout(Duration::from_secs(2), tool_task)
            .await
            .unwrap()
            .unwrap();
        assert!(tool_res.is_ok(), "{tool_res:?}");

        let load_res = tokio::time::timeout(Duration::from_secs(2), load_task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(load_res.error.is_none(), "{:?}", load_res.error);
        assert_eq!(load_res.registrations.len(), 1);
        vm.shutdown(Duration::from_millis(200)).await;
    }

    #[test]
    fn reentrant_safe_allows_middleware_and_custom_point_callbacks() {
        let make_invoke = |key: &str| {
            let (tx, _rx) = tokio::sync::oneshot::channel();
            VmCommand::Invoke {
                callback_key: key.to_string(),
                payload: serde_json::json!({}),
                scope: AbiExecutionScope::root("s"),
                call_lease: None,
                lease_guards: Vec::new(),
                cancel: CancellationToken::new(),
                cancel_flag: Arc::new(AtomicBool::new(false)),
                reply: tx,
            }
        };
        assert!(is_reentrant_safe(&make_invoke("mw:model_call:1")));
        assert!(is_reentrant_safe(&make_invoke("custom_point:lint:1")));
        assert!(is_reentrant_safe(&make_invoke("hook:before_tool_call:1")));
        assert!(is_reentrant_safe(&make_invoke(
            "lifecycle:extension_input_result:1"
        )));
    }

    #[test]
    fn reentrant_depth_guard_enforces_maximum_depth() {
        let depth = Rc::new(Cell::new(0));
        let mut guards = Vec::new();
        for _ in 0..MAX_REENTRANT_DEPTH {
            guards
                .push(ReentrantDepthGuard::enter(&depth).expect("within maximum reentrant depth"));
        }
        assert!(ReentrantDepthGuard::enter(&depth).is_none());
        drop(guards.pop());
        assert!(ReentrantDepthGuard::enter(&depth).is_some());
    }

    #[tokio::test]
    async fn enqueue_invoke_retains_lease_guard_until_callback_completes() {
        struct DropTracker {
            dropped: Arc<AtomicBool>,
        }
        impl Drop for DropTracker {
            fn drop(&mut self) {
                self.dropped.store(true, Ordering::Release);
            }
        }

        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let router = Arc::new(GateRouter {
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
            calls: AtomicUsize::new(0),
        });
        let grant = CapabilityGrant::from_requirements(
            [loom_ext::abi::EVENT_SUBSCRIBE],
            &loom_ext::abi::HostCapabilities::new()
                .with_capabilities([loom_ext::abi::EVENT_SUBSCRIBE]),
        )
        .unwrap();
        let vm = super::super::IsolatedVm::spawn(
            IsolatedVmConfig {
                extension_id: "guard-test".to_string(),
                generation: 1,
                root_dir: None,
                config: JsonValue::Null,
                grant,
                model_catalog: None,
                callback_timeout: Duration::from_secs(10),
            },
            router,
            Some(tokio::runtime::Handle::current()),
        )
        .unwrap();
        let loaded = vm
            .execute_script(
                "init.lua".to_string(),
                r#"
loom.on("extension_input_result", function(_ev, ctx)
  ctx.invoke("gate", "hold", {})
end)
"#
                .to_string(),
                AbiExecutionScope::root("s1"),
                None,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(loaded.error.is_none(), "{:?}", loaded.error);
        let callback_key = match &loaded.registrations[0] {
            crate::isolated::lua_api::IsolatedRegistration::Lifecycle { callback_key, .. } => {
                callback_key.clone()
            }
            other => panic!("unexpected registration: {other:?}"),
        };

        let dropped = Arc::new(AtomicBool::new(false));
        let guard: Arc<dyn std::any::Any + Send + Sync> = Arc::new(DropTracker {
            dropped: Arc::clone(&dropped),
        });
        vm.enqueue_invoke(
            callback_key,
            serde_json::json!({ "request_id": "r1" }),
            AbiExecutionScope::root("s1"),
            None,
            vec![guard],
        )
        .unwrap();

        tokio::time::timeout(Duration::from_secs(2), entered.notified())
            .await
            .expect("callback entered router");
        assert!(
            !dropped.load(Ordering::Acquire),
            "lease guard must stay alive until the queued callback finishes"
        );

        release.notify_one();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !dropped.load(Ordering::Acquire) && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            dropped.load(Ordering::Acquire),
            "lease guard must drop once the queued callback completes"
        );
        vm.shutdown(Duration::from_millis(200)).await;
    }
}
