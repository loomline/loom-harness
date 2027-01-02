//! Provider stream callback execution for isolated per-extension Lua VMs.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures::channel::mpsc::UnboundedSender;
use loom_core::{LoomError, ModelEvent};
use mlua::{Lua, Value};
use serde_json::Value as JsonValue;

use crate::convert::{json_to_lua, lua_to_json};
use crate::isolated::lua_api::{CALLBACKS_KEY, IsolatedSetupState};
use crate::isolated::vm::{ActiveVmCall, StreamProviderRequest};

/// Execution handles shared across commands on the isolated VM actor thread.
pub(crate) struct StreamVmContext<'a> {
    pub(crate) lua: &'a Lua,
    pub(crate) state: &'a Rc<RefCell<IsolatedSetupState>>,
    pub(crate) deadline: &'a Rc<Cell<Option<Instant>>>,
    pub(crate) active_cancel: &'a Rc<RefCell<Option<Arc<AtomicBool>>>>,
    pub(crate) callback_timeout: Duration,
    pub(crate) runtime_errors: &'a Arc<Mutex<Vec<String>>>,
}

/// Converts one Lua provider event table into a model event. The legacy
/// `{ type = "error", error = "message" }` shorthand remains accepted.
pub(crate) fn parse_provider_event(item: JsonValue, name: &str) -> Result<ModelEvent, String> {
    if let JsonValue::Object(map) = &item
        && map.get("type").and_then(JsonValue::as_str) == Some("error")
        && let Some(JsonValue::String(message)) = map.get("error")
    {
        return Ok(ModelEvent::Error(LoomError::provider(message.clone())));
    }
    serde_json::from_value::<ModelEvent>(item)
        .map_err(|error| format!("invalid model event from extension provider `{name}`: {error}"))
}

fn fail_stream(
    name: &str,
    message: impl Into<String>,
    events: &UnboundedSender<ModelEvent>,
    runtime_errors: &Arc<Mutex<Vec<String>>>,
) {
    let message = message.into();
    runtime_errors
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(format!("provider:{name}: {message}"));
    let _ = events.unbounded_send(ModelEvent::Error(LoomError::provider(format!(
        "extension provider `{name}` failed: {message}"
    ))));
}

struct StreamCallGuard<'a> {
    state: &'a Rc<RefCell<IsolatedSetupState>>,
    deadline: &'a Rc<Cell<Option<Instant>>>,
    active_cancel: &'a Rc<RefCell<Option<Arc<AtomicBool>>>>,
    previous_call: Option<ActiveVmCall>,
    previous_deadline: Option<Instant>,
    previous_cancel: Option<Arc<AtomicBool>>,
    watcher: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for StreamCallGuard<'_> {
    fn drop(&mut self) {
        if let Some(watcher) = self.watcher.take() {
            watcher.abort();
        }
        self.deadline.set(self.previous_deadline);
        *self.active_cancel.borrow_mut() = self.previous_cancel.take();
        self.state.borrow_mut().active_call = self.previous_call.take();
    }
}

pub(crate) fn handle_stream_provider(ctx: StreamVmContext<'_>, req: StreamProviderRequest) {
    let StreamVmContext {
        lua,
        state,
        deadline,
        active_cancel,
        callback_timeout,
        runtime_errors,
    } = ctx;
    let StreamProviderRequest {
        callback_key,
        name,
        request,
        scope,
        call_lease,
        cancel,
        events,
    } = req;
    let callbacks: mlua::Table = match lua.named_registry_value(CALLBACKS_KEY) {
        Ok(table) => table,
        Err(error) => {
            fail_stream(&name, error.to_string(), &events, runtime_errors);
            return;
        }
    };
    let func = match callbacks.get::<Value>(callback_key.as_str()) {
        Ok(Value::Function(func)) => func,
        Ok(Value::Nil) => {
            fail_stream(
                &name,
                format!("extension provider callback `{callback_key}` is not registered"),
                &events,
                runtime_errors,
            );
            return;
        }
        Ok(other) => {
            fail_stream(
                &name,
                format!(
                    "extension provider callback `{callback_key}` is not a function (got {})",
                    other.type_name()
                ),
                &events,
                runtime_errors,
            );
            return;
        }
        Err(error) => {
            fail_stream(&name, error.to_string(), &events, runtime_errors);
            return;
        }
    };
    let request_value = match json_to_lua(lua, &request) {
        Ok(value) => value,
        Err(error) => {
            fail_stream(
                &name,
                format!("failed to convert request: {error}"),
                &events,
                runtime_errors,
            );
            return;
        }
    };
    let emitted = Rc::new(Cell::new(0usize));
    let emit_counter = Rc::clone(&emitted);
    let emit_events = events.clone();
    let emit_name = name.clone();
    let emit_fn = match lua.create_function(move |_, item: Value| -> mlua::Result<bool> {
        let json = lua_to_json(item).map_err(|error| {
            mlua::Error::RuntimeError(format!(
                "invalid model event from extension provider `{emit_name}`: {error}"
            ))
        })?;
        let event = parse_provider_event(json, &emit_name).map_err(mlua::Error::RuntimeError)?;
        emit_counter.set(emit_counter.get() + 1);
        Ok(emit_events.unbounded_send(event).is_ok())
    }) {
        Ok(func) => func,
        Err(error) => {
            fail_stream(
                &name,
                format!("failed to create emit callback: {error}"),
                &events,
                runtime_errors,
            );
            return;
        }
    };

    if cancel.is_cancelled() {
        fail_stream(
            &name,
            "extension callback cancelled",
            &events,
            runtime_errors,
        );
        events.close_channel();
        return;
    }

    let at = Instant::now() + callback_timeout;
    let (slot, shutdown, bridge_handle) = {
        let st = state.borrow();
        (
            Arc::clone(&st.active_call_cancel),
            Arc::clone(&st.shutdown),
            st.bridge_handle.clone(),
        )
    };
    let _slot_guard =
        crate::thread_bridge::ActiveCancelSlotGuard::enter(&slot, &shutdown, cancel.clone());
    let cancel_flag = Arc::new(AtomicBool::new(cancel.is_cancelled()));
    // Watch async cancellation on the multi-threaded bridge runtime so the
    // instruction hook stays lock-free while Lua executes synchronously on
    // this VM thread.
    let watcher = {
        let handle = crate::thread_bridge::resolve_bridge_handle(bridge_handle.as_ref());
        let watch_cancel = cancel.clone();
        let watch_flag = Arc::clone(&cancel_flag);
        Some(handle.spawn(async move {
            watch_cancel.cancelled().await;
            watch_flag.store(true, Ordering::Release);
        }))
    };
    let previous_call = state.borrow_mut().active_call.replace(ActiveVmCall {
        scope,
        cancel,
        updates: None,
        deadline: Some(at),
        call_id: None,
        call_lease,
        resume: None,
    });
    let previous_cancel = active_cancel.borrow_mut().replace(cancel_flag);
    let previous_deadline = deadline.replace(Some(at));
    let _call_guard = StreamCallGuard {
        state,
        deadline,
        active_cancel,
        previous_call,
        previous_deadline,
        previous_cancel,
        watcher,
    };
    let result = func.call::<Value>((request_value, emit_fn));
    drop(_call_guard);
    drop(_slot_guard);

    match result {
        Ok(value) => {
            if emitted.get() > 0 {
                // Streaming emit takes precedence; ignore a returned array to avoid duplicates.
            } else {
                emit_returned(&name, value, &events, runtime_errors);
            }
        }
        Err(error) => fail_stream(&name, error.to_string(), &events, runtime_errors),
    }
    // Close the channel immediately so stream consumers do not hang waiting for
    // Lua GC to drop the `emit` closure that captured a sender clone.
    events.close_channel();
}

fn emit_returned(
    name: &str,
    value: Value,
    events: &UnboundedSender<ModelEvent>,
    runtime_errors: &Arc<Mutex<Vec<String>>>,
) {
    let json = match value {
        Value::Table(_) => match lua_to_json(value) {
            Ok(json) => json,
            Err(error) => {
                fail_stream(name, error, events, runtime_errors);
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
                runtime_errors,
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
                runtime_errors,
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
                fail_stream(name, message, events, runtime_errors);
                return;
            }
        }
    }
}
