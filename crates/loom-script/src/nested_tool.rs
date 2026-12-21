//! `ctx.execute_tool(name, args, options)` bridge.
//!
//! The host call runs on a helper OS thread while the Lua actor thread waits
//! and services reentrant hook/tool callbacks on its own Lua state. Without the
//! reentrant loop, a nested tool that triggers a Lua hook on the same
//! generation actor would deadlock waiting behind the blocked callback.

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;
use std::sync::mpsc::{self, RecvTimeoutError, TryRecvError};
use std::time::{Duration, Instant};

use loom_core::{ErrorKind, LoomError, ToolResult};
use loom_ext::{ExtensionContext, NestedToolOptions};
use mlua::{Lua, Result as LuaResult, Table, Value};

use crate::actor::handle_reentrant_request;
use crate::convert::lua_to_json;
use crate::reentrant::{ReentrantRequest, ReentrantStack};
use crate::registrations::SetupState;
use crate::tool::tool_result_to_lua;

struct StackGuard(ReentrantStack);

impl Drop for StackGuard {
    fn drop(&mut self) {
        self.0.pop();
    }
}

fn lua_error(message: impl std::fmt::Display) -> mlua::Error {
    mlua::Error::RuntimeError(format!("ctx.execute_tool: {message}"))
}

fn parse_tool_name(value: Value) -> LuaResult<String> {
    match value {
        Value::String(name) => {
            let name = name.to_string_lossy();
            if name.trim().is_empty() {
                return Err(lua_error("`tool_name` must not be empty"));
            }
            Ok(name)
        }
        other => Err(lua_error(format!(
            "`tool_name` must be a string, got {}",
            other.type_name()
        ))),
    }
}

fn parse_options(value: Value) -> LuaResult<Option<NestedToolOptions>> {
    match value {
        Value::Nil => Ok(None),
        Value::Table(table) => {
            let mut parent = None;
            for pair in table.pairs::<Value, Value>() {
                let (key, value) =
                    pair.map_err(|error| lua_error(format!("invalid options: {error}")))?;
                let key = match key {
                    Value::String(key) => key.to_string_lossy(),
                    other => {
                        return Err(lua_error(format!(
                            "option keys must be strings, got {}",
                            other.type_name()
                        )));
                    }
                };
                match key.as_str() {
                    "parent" => match value {
                        Value::Nil => {}
                        Value::String(parent_value) => {
                            parent = Some(parent_value.to_string_lossy());
                        }
                        other => {
                            return Err(lua_error(format!(
                                "option `parent` must be a string, got {}",
                                other.type_name()
                            )));
                        }
                    },
                    other => {
                        return Err(lua_error(format!("unknown option `{other}`")));
                    }
                }
            }
            Ok(Some(NestedToolOptions { parent }))
        }
        other => Err(lua_error(format!(
            "options must be a table, got {}",
            other.type_name()
        ))),
    }
}

pub(crate) fn attach_execute_tool(
    lua: &Lua,
    ctx: &Table,
    context: &ExtensionContext,
    state: &Rc<RefCell<SetupState>>,
    workspace: &Path,
    config_dir: Option<&Path>,
) -> LuaResult<()> {
    let context = context.clone();
    let state = Rc::clone(state);
    let workspace = workspace.to_path_buf();
    let config_dir = config_dir.map(Path::to_path_buf);
    let execute = lua.create_function(
        move |lua: &Lua,
              (name, args, options): (Value, Value, Option<Value>)|
              -> LuaResult<Value> {
            let tool_name = parse_tool_name(name)?;
            let arguments = match lua_to_json(args).map_err(lua_error)? {
                serde_json::Value::Null => serde_json::json!({}),
                other => other,
            };
            let options = match options {
                Some(options) => parse_options(options)?,
                None => None,
            };
            let stack = state.borrow().reentrant.clone();
            let (result_tx, result_rx) = mpsc::channel::<Result<ToolResult, LoomError>>();
            let (reentrant_tx, reentrant_rx) = mpsc::channel::<ReentrantRequest>();
            stack.push(reentrant_tx);
            let _guard = StackGuard(stack);
            let child_cancel = match context.active_tool_call() {
                Some(active) => active.cancel.child_token(),
                None => context
                    .cancel_token()
                    .map(loom_core::CancellationToken::child_token)
                    .unwrap_or_default(),
            };
            let host_context = if let Some(active) = context.active_tool_call() {
                context.clone().with_active_tool_call(
                    active.call_id.clone(),
                    active.depth,
                    child_cancel.clone(),
                )
            } else {
                context.clone().with_cancel_token(child_cancel.clone())
            };
            let spawn_tool_name = tool_name.clone();
            let spawned = std::thread::Builder::new()
                .name("loom-nested-tool".to_string())
                .spawn(move || {
                    let outcome = match tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    {
                        Ok(runtime) => runtime.block_on(host_context.execute_tool(
                            &spawn_tool_name,
                            arguments,
                            options,
                        )),
                        Err(error) => Err(LoomError::new(
                            ErrorKind::Internal,
                            format!("failed to start nested tool bridge runtime: {error}"),
                        )),
                    };
                    let _ = result_tx.send(outcome);
                });
            if let Err(error) = spawned {
                return Err(lua_error(format!("failed to spawn helper thread: {error}")));
            }
            let (deadline, callback_timeout) = {
                let state = state.borrow();
                (Rc::clone(&state.deadline), state.callback_timeout)
            };
            let timeout_error = || {
                LoomError::new(
                    ErrorKind::Timeout,
                    format!(
                        "extension callback timed out after {} ms",
                        callback_timeout.as_millis()
                    ),
                )
            };
            let mut reentrant_open = true;
            let outcome = loop {
                // A completed nested tool wins even if the callback deadline
                // just elapsed so its real result is reported.
                match result_rx.try_recv() {
                    Ok(outcome) => break outcome,
                    Err(TryRecvError::Disconnected) => {
                        break Err(LoomError::new(
                            ErrorKind::Internal,
                            "nested tool bridge stopped before replying",
                        ));
                    }
                    Err(TryRecvError::Empty) => {}
                }
                if deadline.get().is_some_and(|at| Instant::now() >= at) {
                    child_cancel.cancel();
                    break Err(timeout_error());
                }
                if reentrant_open {
                    match reentrant_rx.try_recv() {
                        Ok(request) => {
                            handle_reentrant_request(
                                lua,
                                &state,
                                &workspace,
                                config_dir.as_deref(),
                                request,
                            );
                            continue;
                        }
                        Err(TryRecvError::Empty) => {}
                        Err(TryRecvError::Disconnected) => {
                            reentrant_open = false;
                        }
                    }
                }
                // Poll in short slices instead of waiting forever so an outer
                // callback deadline bounds a stuck nested tool and lets the
                // actor drain queued reload/shutdown commands.
                let wait = match deadline.get() {
                    Some(at) => {
                        let now = Instant::now();
                        if now >= at {
                            child_cancel.cancel();
                            break Err(timeout_error());
                        }
                        (at - now).min(Duration::from_millis(2))
                    }
                    None => Duration::from_millis(2),
                };
                if reentrant_open {
                    match reentrant_rx.recv_timeout(wait) {
                        Ok(request) => {
                            handle_reentrant_request(
                                lua,
                                &state,
                                &workspace,
                                config_dir.as_deref(),
                                request,
                            );
                        }
                        Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => {
                            reentrant_open = false;
                        }
                    }
                } else {
                    match result_rx.recv_timeout(wait) {
                        Ok(outcome) => break outcome,
                        Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => {
                            break Err(LoomError::new(
                                ErrorKind::Internal,
                                "nested tool bridge stopped before replying",
                            ));
                        }
                    }
                }
            };
            match outcome {
                Ok(result) => tool_result_to_lua(lua, &result),
                Err(error) => Err(lua_error(error.message)),
            }
        },
    )?;
    ctx.set("execute_tool", execute)?;
    Ok(())
}
