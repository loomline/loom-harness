//! Inter-extension event bus Lua bridge: load-time subscriptions and
//! capability-gated publishing through the host `BusSink`.

use std::cell::RefCell;
use std::rc::Rc;

use async_trait::async_trait;
use loom_core::{ErrorKind, ErrorPhase, LoomError};
use loom_ext::{BusHandler, EVENT_SUBSCRIBE, ExecutionScope, ExtensionContext, validate_bus_topic};
use mlua::{Lua, Result as LuaResult, Table, Value};
use serde_json::{Map, Value as JsonValue};

use crate::actor::ActorHandle;
use crate::convert::lua_to_json;
use crate::event_payload::apply_scope_payload;
use crate::lua_api::{begin_registration, current_context, next_key, reg_err, store_callback};
use crate::registrations::{RegistrationDescriptor, SetupState};
use crate::thread_bridge::block_on_context;

pub(crate) struct LuaBusHandler {
    pub(crate) actor: ActorHandle,
    pub(crate) topic: String,
    pub(crate) callback_key: String,
}

impl LuaBusHandler {
    fn fail(&self, message: impl Into<String>) -> LoomError {
        let message = message.into();
        self.actor
            .record_error(format!("hook:bus:{}", self.topic), message.clone());
        LoomError::new(
            ErrorKind::Internal,
            format!("extension bus handler `{}` failed: {message}", self.topic),
        )
        .with_phase(ErrorPhase::Hook)
    }
}

#[async_trait]
impl BusHandler for LuaBusHandler {
    async fn handle(
        &self,
        topic: &str,
        payload: &JsonValue,
        scope: Option<&ExecutionScope>,
        ctx: &ExtensionContext,
    ) -> Result<(), LoomError> {
        let mut event = Map::new();
        if let Some(scope) = scope {
            apply_scope_payload(&mut event, scope);
        }
        event.insert("type".to_string(), JsonValue::String("bus".to_string()));
        event.insert("topic".to_string(), JsonValue::String(topic.to_string()));
        event.insert("payload".to_string(), payload.clone());
        let callback_ctx = match scope {
            Some(scope) => ctx.scoped(scope.clone()),
            None => ctx.clone(),
        };
        let result = self
            .actor
            .invoke(
                self.callback_key.clone(),
                JsonValue::Object(event),
                callback_ctx.clone(),
            )
            .await;
        callback_ctx.flush_runtime_inputs();
        result.map(|_| ()).map_err(|message| self.fail(message))
    }
}

fn topic_arg(what: &str, value: Value) -> LuaResult<String> {
    let topic = match value {
        Value::String(topic) => topic.to_string_lossy(),
        other => {
            return Err(reg_err(format!(
                "{what}: topic must be a string, got {}",
                other.type_name()
            )));
        }
    };
    validate_bus_topic(&topic).map_err(|error| reg_err(format!("{what}: {}", error.message)))?;
    Ok(topic)
}

/// Installs `loom.bus` with load-time `subscribe(topic, fn)` and runtime
/// `publish(topic, payload)`.
pub(crate) fn install_bus(
    lua: &Lua,
    loom: &Table,
    state: &Rc<RefCell<SetupState>>,
) -> LuaResult<()> {
    let bus = lua.create_table()?;

    let state_ref = Rc::clone(state);
    let subscribe = lua.create_function(
        move |lua: &Lua, (topic, callback): (Value, Value)| -> LuaResult<bool> {
            let topic = topic_arg("loom.bus.subscribe", topic)?;
            begin_registration(&state_ref, "loom.bus.subscribe", EVENT_SUBSCRIBE)?;
            let callback = match callback {
                Value::Function(func) => func,
                other => {
                    return Err(reg_err(format!(
                        "loom.bus.subscribe `{topic}`: callback must be a function, got {}",
                        other.type_name()
                    )));
                }
            };
            let callback_key = next_key(&state_ref, "bus", &topic);
            store_callback(lua, &callback_key, callback)?;
            state_ref
                .borrow_mut()
                .registrations
                .push(RegistrationDescriptor::Bus {
                    topic,
                    callback_key,
                });
            Ok(true)
        },
    )?;
    bus.set("subscribe", subscribe)?;

    let state_ref = Rc::clone(state);
    let publish = lua.create_function(
        move |_, (topic, payload): (Value, Value)| -> LuaResult<bool> {
            let context = current_context(&state_ref, "loom.bus.publish")?;
            let topic = topic_arg("loom.bus.publish", topic)?;
            let payload = lua_to_json(payload)
                .map_err(|error| reg_err(format!("loom.bus.publish: invalid payload: {error}")))?;
            // Publishing from a Lua callback must not block its own actor runtime;
            // drive the async context call on a helper thread with its own runtime.
            block_on_context("loom.bus.publish", async move {
                context.publish_event(&topic, payload, None).await
            })?;
            Ok(true)
        },
    )?;
    bus.set("publish", publish)?;

    loom.set("bus", bus)?;
    Ok(())
}
