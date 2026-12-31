//! Registration API surface installed inside each isolated per-extension VM.
//!
//! Host-service bridge methods live in [`super::bridge`] and
//! [`super::bridge_ctx`].

mod registration;
mod types;

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use loom_ext::abi::{CapabilityGrant, CommandOutputMode, HostServiceRouter};
use mlua::{Function, Lua, Result as LuaResult, Table, Value};
use serde_json::Value as JsonValue;

use crate::convert::field;
use crate::isolated::bridge::{
    install_bus, install_cache, install_ephemeral, install_jobs, install_model_complete,
    install_session_helpers, install_ui,
};
use crate::isolated::lua_resources::install_slot_and_resources;
use crate::isolated::vm::ActiveVmCall;
use crate::json_api::install_json;

use registration::{
    install_command_registration, install_hook_registration, install_middleware_registration,
    install_models, install_provider_registration, install_tool_registration,
};

pub(crate) use types::{
    IsolatedHookKind, IsolatedLifecycleKind, IsolatedMiddlewarePoint, IsolatedRegistration,
    IsolatedSessionMutationKind, IsolatedToolSpec,
};

pub(crate) const CALLBACKS_KEY: &str = "__loom_callbacks";
pub(crate) const APPEND_ENTRY_KEY: &str = "__loom_append_entry";

pub(crate) type RouterPumpFn = Rc<
    dyn Fn(
        &str,
        loom_ext::abi::ServiceCall,
        Arc<dyn HostServiceRouter>,
        Duration,
        Duration,
        loom_core::CancellationToken,
    ) -> LuaResult<JsonValue>,
>;

/// Static configuration passed when initializing an isolated Lua VM actor.
pub(crate) struct IsolatedVmConfig {
    pub(crate) extension_id: String,
    pub(crate) generation: u64,
    pub(crate) root_dir: Option<PathBuf>,
    pub(crate) config: JsonValue,
    pub(crate) grant: CapabilityGrant,
    pub(crate) model_catalog: Option<JsonValue>,
    pub(crate) callback_timeout: Duration,
}

pub(crate) struct IsolatedSetupState {
    pub(crate) extension_id: String,
    pub(crate) generation: u64,
    pub(crate) root_dir: Option<PathBuf>,
    pub(crate) config: JsonValue,
    pub(crate) grant: CapabilityGrant,
    pub(crate) model_catalog: Option<JsonValue>,
    pub(crate) ephemeral: BTreeMap<String, JsonValue>,
    pub(crate) callback_timeout: Duration,
    pub(crate) router: Arc<dyn HostServiceRouter>,
    pub(crate) bridge_handle: Option<tokio::runtime::Handle>,
    pub(crate) shutdown: Arc<std::sync::atomic::AtomicBool>,
    pub(crate) vm_cancel: loom_core::CancellationToken,
    pub(crate) active_call_cancel: Arc<std::sync::Mutex<Option<loom_core::CancellationToken>>>,
    pub(crate) router_pump: Option<RouterPumpFn>,
    pub(crate) active_call: Option<ActiveVmCall>,
    pub(crate) accepting: bool,
    pub(crate) next_seq: u64,
    pub(crate) registrations: Vec<IsolatedRegistration>,
}

impl IsolatedSetupState {
    pub(crate) fn new(config: IsolatedVmConfig, router: Arc<dyn HostServiceRouter>) -> Self {
        Self {
            extension_id: config.extension_id,
            generation: config.generation,
            root_dir: config.root_dir,
            config: config.config,
            grant: config.grant,
            model_catalog: config.model_catalog,
            ephemeral: BTreeMap::new(),
            callback_timeout: config.callback_timeout,
            router,
            bridge_handle: None,
            shutdown: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            vm_cancel: loom_core::CancellationToken::new(),
            active_call_cancel: Arc::new(std::sync::Mutex::new(None)),
            router_pump: None,
            active_call: None,
            accepting: false,
            next_seq: 0,
            registrations: Vec::new(),
        }
    }

    pub(crate) fn next_key(&mut self, prefix: &str, name: &str) -> String {
        self.next_seq += 1;
        format!("{prefix}:{name}:{}", self.next_seq)
    }

    pub(crate) fn active_call(&self, what: &str) -> LuaResult<ActiveVmCall> {
        self.active_call
            .clone()
            .ok_or_else(|| reg_err(format!("{what}: no active execution context")))
    }

    pub(crate) fn ensure_accepting(&self, what: &str) -> LuaResult<()> {
        if self.accepting {
            Ok(())
        } else {
            Err(reg_err(format!(
                "{what} can only be called while extension scripts are loading"
            )))
        }
    }

    pub(crate) fn begin_registration(&self, what: &str, capability: &str) -> LuaResult<()> {
        self.ensure_accepting(what)?;
        self.grant
            .require(capability)
            .map_err(|error| reg_err(format!("{what}: {}", error.message)))
    }

    pub(crate) fn begin_registration_any(
        &self,
        what: &str,
        capabilities: &[&str],
    ) -> LuaResult<()> {
        self.ensure_accepting(what)?;
        if capabilities.iter().any(|cap| self.grant.contains(cap)) {
            Ok(())
        } else {
            Err(reg_err(format!(
                "{what}: missing capability: {}",
                capabilities.join(" or ")
            )))
        }
    }
}

pub(crate) fn reg_err(message: impl Into<String>) -> mlua::Error {
    mlua::Error::RuntimeError(message.into())
}

pub(crate) fn expect_table(value: Value, context: &str) -> LuaResult<Table> {
    match value {
        Value::Table(table) => Ok(table),
        other => Err(reg_err(format!(
            "{context}: expected a table argument, got {}",
            other.type_name()
        ))),
    }
}

pub(crate) fn required_string(table: &Table, key: &str, context: &str) -> LuaResult<String> {
    match field(table, key) {
        Value::String(s) => Ok(s.to_string_lossy()),
        Value::Nil => Err(reg_err(format!(
            "{context}: `{key}` is required and must be a string"
        ))),
        other => Err(reg_err(format!(
            "{context}: `{key}` must be a string, got {}",
            other.type_name()
        ))),
    }
}

pub(crate) fn optional_string(
    table: &Table,
    key: &str,
    context: &str,
) -> LuaResult<Option<String>> {
    match field(table, key) {
        Value::Nil => Ok(None),
        Value::String(s) => Ok(Some(s.to_string_lossy())),
        other => Err(reg_err(format!(
            "{context}: `{key}` must be a string, got {}",
            other.type_name()
        ))),
    }
}

pub(super) fn optional_bool(table: &Table, key: &str, context: &str) -> LuaResult<bool> {
    match field(table, key) {
        Value::Nil => Ok(false),
        Value::Boolean(b) => Ok(b),
        other => Err(reg_err(format!(
            "{context}: `{key}` must be a boolean, got {}",
            other.type_name()
        ))),
    }
}

pub(super) fn optional_unsigned(table: &Table, key: &str, context: &str) -> LuaResult<Option<u64>> {
    match field(table, key) {
        Value::Nil => Ok(None),
        Value::Integer(value) if value >= 0 => Ok(Some(value as u64)),
        Value::Number(value) if value >= 0.0 && value.fract() == 0.0 => Ok(Some(value as u64)),
        Value::Integer(_) | Value::Number(_) => Err(reg_err(format!(
            "{context}: `{key}` must be a non-negative integer"
        ))),
        other => Err(reg_err(format!(
            "{context}: `{key}` must be a number, got {}",
            other.type_name()
        ))),
    }
}

pub(super) fn required_function(table: &Table, key: &str, context: &str) -> LuaResult<Function> {
    match field(table, key) {
        Value::Function(func) => Ok(func),
        Value::Nil => Err(reg_err(format!(
            "{context}: `{key}` is required and must be a function"
        ))),
        other => Err(reg_err(format!(
            "{context}: `{key}` must be a function, got {}",
            other.type_name()
        ))),
    }
}

pub(super) fn optional_function(
    table: &Table,
    key: &str,
    context: &str,
) -> LuaResult<Option<Function>> {
    match field(table, key) {
        Value::Function(func) => Ok(Some(func)),
        Value::Nil => Ok(None),
        other => Err(reg_err(format!(
            "{context}: `{key}` must be a function, got {}",
            other.type_name()
        ))),
    }
}

pub(crate) fn store_callback(lua: &Lua, key: &str, callback: Function) -> LuaResult<()> {
    let callbacks: Table = lua.named_registry_value(CALLBACKS_KEY)?;
    callbacks.set(key, callback)
}

pub(super) fn parse_output_mode(table: &Table, context: &str) -> LuaResult<CommandOutputMode> {
    match field(table, "output_mode") {
        Value::Nil => Ok(CommandOutputMode::Display),
        Value::String(s) => match s.to_string_lossy().as_str() {
            "display" => Ok(CommandOutputMode::Display),
            "submit_to_model" => Ok(CommandOutputMode::SubmitToModel),
            "silent" => Ok(CommandOutputMode::Silent),
            other => Err(reg_err(format!(
                "{context}: `output_mode` must be 'display', 'submit_to_model', or 'silent', got `{other}`"
            ))),
        },
        other => Err(reg_err(format!(
            "{context}: `output_mode` must be a string, got {}",
            other.type_name()
        ))),
    }
}

/// Installs a fresh per-extension `loom` global table and internal registry
/// entries inside the isolated VM.
pub(crate) fn setup_isolated_lua(
    lua: &Lua,
    state: &Rc<RefCell<IsolatedSetupState>>,
) -> LuaResult<()> {
    let callbacks = lua.create_table()?;
    lua.set_named_registry_value(CALLBACKS_KEY, callbacks)?;

    let loom = lua.create_table()?;
    install_json(lua, &loom)?;
    install_tool_registration(lua, &loom, state)?;
    install_hook_registration(lua, &loom, state)?;
    install_command_registration(lua, &loom, state)?;
    install_provider_registration(lua, &loom, state)?;
    install_middleware_registration(lua, &loom, state)?;
    install_slot_and_resources(lua, &loom, state)?;
    install_models(lua, &loom, state)?;
    install_model_complete(lua, &loom, state)?;
    install_jobs(lua, &loom, state)?;
    install_ephemeral(lua, &loom, state)?;
    install_bus(lua, &loom, state)?;
    install_cache(lua, &loom, state)?;
    install_ui(lua, &loom, state)?;
    install_session_helpers(lua, &loom, state)?;

    lua.globals().set("loom", loom)?;
    Ok(())
}
