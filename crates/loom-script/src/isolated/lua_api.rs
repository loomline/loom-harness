//! Registration API surface installed inside each isolated per-extension VM.
//!
//! Host-service bridge methods live in [`super::bridge`] and
//! [`super::bridge_ctx`].

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use loom_core::{ExecutionMode, HookRegistration, MiddlewarePoint, ToolAnnotations, ToolScope};
use loom_ext::abi::{
    COMMAND_REGISTER, CapabilityGrant, CommandOutputMode, EVENT_SUBSCRIBE, HOOK_REGISTER,
    HostServiceRouter, MIDDLEWARE_REGISTER, PROVIDER_REGISTER, ResourceKind, RichCommandSpec,
    TOOL_REGISTER, required_middleware_capability,
};
use mlua::{Function, Lua, Result as LuaResult, Table, Value};
use serde_json::{Value as JsonValue, json};

use crate::convert::{field, json_to_lua, lua_to_json};
use crate::isolated::bridge::{
    install_bus, install_cache, install_ephemeral, install_jobs, install_model_complete,
    install_session_helpers, install_ui,
};
use crate::isolated::lua_resources::{
    install_slot_and_resources, parse_hook_options, parse_keybinding_hint,
};
use crate::isolated::vm::ActiveVmCall;
use crate::json_api::install_json;
use crate::tool_meta::{
    normalize_json_schema_arrays, parse_annotations_with_read_only, parse_default_active,
    parse_exposure, parse_namespace, validate_tool_schema,
};

pub(crate) const CALLBACKS_KEY: &str = "__loom_callbacks";
pub(crate) const APPEND_ENTRY_KEY: &str = "__loom_append_entry";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IsolatedHookKind {
    TransformInput,
    ClaimInput,
    TransformContext,
    ConvertToLlm,
    BeforeProviderRequest,
    AfterProviderResponse,
    BeforeToolCall,
    AfterToolCall,
    OnTurnEnd,
    BeforeSettle,
    CompactBefore,
    CompactSummary,
    OnSystemPrompt,
    RequestContext,
    ToolLoadout,
    ModelSelect,
    ThinkingSelect,
    ProviderHeaders,
    OnEvent,
}

impl IsolatedHookKind {
    fn parse(name: &str) -> Option<Self> {
        match name {
            "transform_input" => Some(Self::TransformInput),
            "claim_input" => Some(Self::ClaimInput),
            "transform_context" | "context" => Some(Self::TransformContext),
            "convert_to_llm" => Some(Self::ConvertToLlm),
            "before_provider_request" | "before_model_call" => Some(Self::BeforeProviderRequest),
            "after_provider_response" | "after_model_call" => Some(Self::AfterProviderResponse),
            "before_tool_call" => Some(Self::BeforeToolCall),
            "after_tool_call" => Some(Self::AfterToolCall),
            "on_turn_end" => Some(Self::OnTurnEnd),
            "before_settle" => Some(Self::BeforeSettle),
            "compact_before" => Some(Self::CompactBefore),
            "compact_summary" => Some(Self::CompactSummary),
            "on_system_prompt" => Some(Self::OnSystemPrompt),
            "request_context" => Some(Self::RequestContext),
            "tool_loadout" => Some(Self::ToolLoadout),
            "model_select" => Some(Self::ModelSelect),
            "thinking_select" => Some(Self::ThinkingSelect),
            "provider_headers" => Some(Self::ProviderHeaders),
            "on_event" => Some(Self::OnEvent),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IsolatedSessionMutationKind {
    Switch,
    Fork,
    Tree,
}

impl IsolatedSessionMutationKind {
    fn parse(name: &str) -> Option<Self> {
        match name {
            "session_before_switch" => Some(Self::Switch),
            "session_before_fork" => Some(Self::Fork),
            "session_before_tree" => Some(Self::Tree),
            _ => None,
        }
    }

    pub(crate) fn matches(self, mutation: &loom_ext::abi::SessionMutation) -> bool {
        matches!(
            (self, mutation),
            (Self::Switch, loom_ext::abi::SessionMutation::Switch { .. })
                | (Self::Fork, loom_ext::abi::SessionMutation::Fork { .. })
                | (Self::Tree, loom_ext::abi::SessionMutation::Tree { .. })
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IsolatedLifecycleKind {
    SessionStart,
    SessionShutdown,
    SessionForked,
    SessionTreeNavigated,
    AgentStart,
    AgentEnd,
    TurnStart,
    TurnEnd,
    ModelCallStart,
    ModelCallEnd,
    ToolCallStart,
    ToolCallEnd,
    SystemPromptAssembled,
    AgentSettled,
    ExtensionInputResult,
    ModelComplete,
    SubagentSpawned,
    SubagentProgress,
    SubagentEnded,
    BoardPosted,
    TimerFired,
    TaskSpawned,
    TaskProgress,
    TaskEnded,
    Custom,
}

impl IsolatedLifecycleKind {
    fn parse(name: &str) -> Option<Self> {
        match name {
            "session_start" => Some(Self::SessionStart),
            "session_shutdown" => Some(Self::SessionShutdown),
            "session_forked" => Some(Self::SessionForked),
            "session_tree_navigated" => Some(Self::SessionTreeNavigated),
            "agent_start" => Some(Self::AgentStart),
            "agent_end" => Some(Self::AgentEnd),
            "turn_start" => Some(Self::TurnStart),
            "turn_end" => Some(Self::TurnEnd),
            "model_call_start" => Some(Self::ModelCallStart),
            "model_call_end" => Some(Self::ModelCallEnd),
            "tool_call_start" => Some(Self::ToolCallStart),
            "tool_call_end" => Some(Self::ToolCallEnd),
            "system_prompt_assembled" | "system_prompt" => Some(Self::SystemPromptAssembled),
            "agent_settled" => Some(Self::AgentSettled),
            "extension_input_result" => Some(Self::ExtensionInputResult),
            "model_complete" => Some(Self::ModelComplete),
            "subagent_spawned" => Some(Self::SubagentSpawned),
            "subagent_progress" => Some(Self::SubagentProgress),
            "subagent_ended" => Some(Self::SubagentEnded),
            "board_posted" => Some(Self::BoardPosted),
            "timer_fired" => Some(Self::TimerFired),
            "task_spawned" => Some(Self::TaskSpawned),
            "task_progress" => Some(Self::TaskProgress),
            "task_ended" => Some(Self::TaskEnded),
            "custom" => Some(Self::Custom),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IsolatedMiddlewarePoint {
    ModelCall,
    ToolCall,
}

impl IsolatedMiddlewarePoint {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::ModelCall => "model_call",
            Self::ToolCall => "tool_call",
        }
    }

    pub(crate) fn to_core(self) -> MiddlewarePoint {
        match self {
            Self::ModelCall => MiddlewarePoint::ModelCall,
            Self::ToolCall => MiddlewarePoint::ToolCall,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct IsolatedToolSpec {
    pub(crate) name: String,
    pub(crate) description: String,
    pub(crate) parameters: JsonValue,
    pub(crate) callback_key: String,
    pub(crate) execution_mode: ExecutionMode,
    pub(crate) timeout: Option<Duration>,
    pub(crate) read_only: bool,
    pub(crate) scope: ToolScope,
    pub(crate) exposure: loom_core::ToolExposure,
    pub(crate) namespace: Option<String>,
    pub(crate) default_active: bool,
    pub(crate) annotations: ToolAnnotations,
}

#[derive(Debug, Clone)]
pub(crate) enum IsolatedRegistration {
    Tool(IsolatedToolSpec),
    Hook {
        kind: IsolatedHookKind,
        event_name: String,
        callback_key: String,
        registration: HookRegistration,
    },
    SessionMutation {
        kind: IsolatedSessionMutationKind,
        event_name: String,
        callback_key: String,
    },
    ResourceDiscovery {
        event_name: String,
        callback_key: String,
    },
    Lifecycle {
        kind: IsolatedLifecycleKind,
        event_name: String,
        callback_key: String,
    },
    Bus {
        topic: String,
        callback_key: String,
    },
    Middleware {
        id: String,
        callbacks: Vec<(IsolatedMiddlewarePoint, String)>,
    },
    Command {
        spec: RichCommandSpec,
        callback_key: String,
        complete_callback_key: Option<String>,
    },
    Provider {
        name: String,
        callback_key: String,
        catalog_models: Vec<JsonValue>,
    },
    Resource {
        kind: ResourceKind,
        name: String,
        content: String,
        metadata: JsonValue,
    },
    Subagent(JsonValue),
    ToolGroup(loom_ext::abi::ToolGroupContribution),
    PromptSection(loom_ext::abi::PromptSectionContribution),
    McpServer(loom_ext::abi::McpServerContribution),
    RpcMethod {
        method: String,
        required_capability: Option<String>,
        callback_key: String,
    },
    CustomSlot {
        slot: String,
        value: JsonValue,
    },
    CustomPoint {
        point: String,
        callback_key: String,
        registration: HookRegistration,
    },
}

pub(crate) type RouterPumpFn = Rc<
    dyn Fn(
        &str,
        loom_ext::abi::ServiceCall,
        std::sync::Arc<dyn HostServiceRouter>,
        Duration,
        Duration,
        loom_core::CancellationToken,
    ) -> LuaResult<JsonValue>,
>;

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
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        extension_id: String,
        generation: u64,
        root_dir: Option<PathBuf>,
        config: JsonValue,
        grant: CapabilityGrant,
        model_catalog: Option<JsonValue>,
        callback_timeout: Duration,
        router: Arc<dyn HostServiceRouter>,
    ) -> Self {
        Self {
            extension_id,
            generation,
            root_dir,
            config,
            grant,
            model_catalog,
            ephemeral: BTreeMap::new(),
            callback_timeout,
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

fn optional_bool(table: &Table, key: &str, context: &str) -> LuaResult<bool> {
    match field(table, key) {
        Value::Nil => Ok(false),
        Value::Boolean(b) => Ok(b),
        other => Err(reg_err(format!(
            "{context}: `{key}` must be a boolean, got {}",
            other.type_name()
        ))),
    }
}

fn optional_unsigned(table: &Table, key: &str, context: &str) -> LuaResult<Option<u64>> {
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

fn required_function(table: &Table, key: &str, context: &str) -> LuaResult<Function> {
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

fn optional_function(table: &Table, key: &str, context: &str) -> LuaResult<Option<Function>> {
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

fn parse_output_mode(table: &Table, context: &str) -> LuaResult<CommandOutputMode> {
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

fn install_models(
    lua: &Lua,
    loom: &Table,
    state: &Rc<RefCell<IsolatedSetupState>>,
) -> LuaResult<()> {
    let entries = match state.borrow().model_catalog.clone() {
        Some(JsonValue::Array(entries)) => entries,
        _ => Vec::new(),
    };
    let models = lua.create_table()?;
    let list_entries = entries.clone();
    models.set(
        "list",
        lua.create_function(move |lua, ()| {
            json_to_lua(lua, &JsonValue::Array(list_entries.clone()))
        })?,
    )?;
    let get_entries = entries.clone();
    models.set(
        "get",
        lua.create_function(move |lua, id: Value| {
            let id = match id {
                Value::String(id) => id.to_string_lossy(),
                other => {
                    return Err(reg_err(format!(
                        "loom.models.get: model id must be a string, got {}",
                        other.type_name()
                    )));
                }
            };
            let found = get_entries
                .iter()
                .find(|entry| entry.get("id").and_then(JsonValue::as_str) == Some(id.as_ref()));
            match found {
                Some(entry) => json_to_lua(lua, entry),
                None => Ok(Value::Nil),
            }
        })?,
    )?;
    let mut providers: Vec<String> = entries
        .iter()
        .filter_map(|entry| {
            entry
                .get("provider")
                .and_then(JsonValue::as_str)
                .map(str::to_string)
        })
        .collect();
    providers.sort();
    providers.dedup();
    let providers_json = JsonValue::Array(providers.into_iter().map(JsonValue::String).collect());
    models.set(
        "providers",
        lua.create_function(move |lua, ()| json_to_lua(lua, &providers_json))?,
    )?;
    loom.set("models", models)?;
    Ok(())
}

fn install_tool_registration(
    lua: &Lua,
    loom: &Table,
    state: &Rc<RefCell<IsolatedSetupState>>,
) -> LuaResult<()> {
    let st = Rc::clone(state);
    loom.set(
        "register_tool",
        lua.create_function(move |lua, arg: Value| -> LuaResult<()> {
            st.borrow()
                .begin_registration("loom.register_tool", TOOL_REGISTER)?;
            let spec = expect_table(arg, "loom.register_tool")?;
            let name = required_string(&spec, "name", "loom.register_tool")?;
            if name.trim().is_empty() {
                return Err(reg_err("loom.register_tool: `name` must not be empty"));
            }
            let context = format!("loom.register_tool `{name}`");
            let description = optional_string(&spec, "description", &context)?.unwrap_or_default();
            let mut schema_val = field(&spec, "schema");
            if matches!(schema_val, Value::Nil) {
                schema_val = field(&spec, "parameters");
            }
            let mut parameters = match schema_val {
                Value::Nil => json!({ "type": "object", "properties": {} }),
                value @ Value::Table(_) => lua_to_json(value)
                    .map_err(|e| reg_err(format!("{context}: invalid `schema`: {e}")))?,
                other => {
                    return Err(reg_err(format!(
                        "{context}: `schema` must be a table, got {}",
                        other.type_name()
                    )));
                }
            };
            normalize_json_schema_arrays(&mut parameters);
            validate_tool_schema(&name, &parameters)
                .map_err(|e| reg_err(format!("{context}: {e}")))?;

            let execution_mode = match field(&spec, "execution_mode") {
                Value::Nil => ExecutionMode::Parallel,
                Value::String(mode) => match mode.to_string_lossy().as_str() {
                    "parallel" => ExecutionMode::Parallel,
                    "sequential" => ExecutionMode::Sequential,
                    other => {
                        return Err(reg_err(format!(
                            "{context}: `execution_mode` must be 'parallel' or 'sequential', got `{other}`"
                        )));
                    }
                },
                other => {
                    return Err(reg_err(format!(
                        "{context}: `execution_mode` must be a string, got {}",
                        other.type_name()
                    )));
                }
            };
            let timeout = match optional_unsigned(&spec, "timeout_ms", &context)? {
                None => None,
                Some(0) => {
                    return Err(reg_err(format!(
                        "{context}: `timeout_ms` must be greater than 0"
                    )));
                }
                Some(ms) => Some(Duration::from_millis(ms)),
            };
            let explicit_read_only = match field(&spec, "read_only") {
                Value::Nil => None,
                Value::Boolean(value) => Some(value),
                other => {
                    return Err(reg_err(format!(
                        "{context}: `read_only` must be a boolean, got {}",
                        other.type_name()
                    )));
                }
            };
            let scope = match field(&spec, "scope") {
                Value::Nil => ToolScope::All,
                Value::String(s) => match s.to_string_lossy().as_str() {
                    "all" => ToolScope::All,
                    "main" => ToolScope::Main,
                    other => {
                        return Err(reg_err(format!(
                            "{context}: `scope` must be 'all' or 'main', got `{other}`"
                        )));
                    }
                },
                other => {
                    return Err(reg_err(format!(
                        "{context}: `scope` must be a string, got {}",
                        other.type_name()
                    )));
                }
            };
            let exposure = parse_exposure(&spec, &context)?;
            let namespace = parse_namespace(&spec, &context)?;
            let default_active = parse_default_active(&spec, &context, exposure)?;
            let (read_only, annotations) =
                parse_annotations_with_read_only(&spec, &context, explicit_read_only)?;
            let execute = required_function(&spec, "execute", &context)?;
            let callback_key = st.borrow_mut().next_key("tool", &name);
            store_callback(lua, &callback_key, execute)?;
            st.borrow_mut()
                .registrations
                .push(IsolatedRegistration::Tool(IsolatedToolSpec {
                    name,
                    description,
                    parameters,
                    callback_key,
                    execution_mode,
                    timeout,
                    read_only,
                    scope,
                    exposure,
                    namespace,
                    default_active,
                    annotations,
                }));
            Ok(())
        })?,
    )?;
    Ok(())
}

fn install_hook_registration(
    lua: &Lua,
    loom: &Table,
    state: &Rc<RefCell<IsolatedSetupState>>,
) -> LuaResult<()> {
    let st = Rc::clone(state);
    loom.set(
        "on",
        lua.create_function(
            move |lua, (event_name, callback, opts): (Value, Value, Option<Value>)| {
                let event_name = match event_name {
                    Value::String(s) => s.to_string_lossy(),
                    other => {
                        return Err(reg_err(format!(
                            "loom.on: event name must be a string, got {}",
                            other.type_name()
                        )));
                    }
                };
                let is_notification = IsolatedLifecycleKind::parse(&event_name).is_some();
                let is_hook = IsolatedHookKind::parse(&event_name).is_some()
                    || IsolatedSessionMutationKind::parse(&event_name).is_some()
                    || event_name == "resource_discovery";
                if !is_notification && !is_hook {
                    return Err(reg_err(format!(
                        "loom.on: unknown hook event `{event_name}` (expected a hook point, life cycle event, or on_system_prompt)"
                    )));
                }
                let capability = if is_notification {
                    EVENT_SUBSCRIBE
                } else {
                    HOOK_REGISTER
                };
                st.borrow().begin_registration("loom.on", capability)?;
                let func = match callback {
                    Value::Function(f) => f,
                    other => {
                        return Err(reg_err(format!(
                            "loom.on `{event_name}`: callback must be a function, got {}",
                            other.type_name()
                        )));
                    }
                };
                if let Some(kind) = IsolatedHookKind::parse(&event_name) {
                    let key = st.borrow_mut().next_key("hook", &event_name);
                    let registration = parse_hook_options(&event_name, key.clone(), opts)?;
                    store_callback(lua, &key, func)?;
                    st.borrow_mut()
                        .registrations
                        .push(IsolatedRegistration::Hook {
                            kind,
                            event_name,
                            callback_key: key,
                            registration,
                        });
                    return Ok(());
                }
                if let Some(kind) = IsolatedSessionMutationKind::parse(&event_name) {
                    let key = st.borrow_mut().next_key("session_mutation", &event_name);
                    store_callback(lua, &key, func)?;
                    st.borrow_mut()
                        .registrations
                        .push(IsolatedRegistration::SessionMutation {
                            kind,
                            event_name,
                            callback_key: key,
                        });
                    return Ok(());
                }
                if event_name == "resource_discovery" {
                    let key = st.borrow_mut().next_key("hook", &event_name);
                    store_callback(lua, &key, func)?;
                    st.borrow_mut()
                        .registrations
                        .push(IsolatedRegistration::ResourceDiscovery {
                            event_name,
                            callback_key: key,
                        });
                    return Ok(());
                }
                if let Some(kind) = IsolatedLifecycleKind::parse(&event_name) {
                    let key = st.borrow_mut().next_key("lifecycle", &event_name);
                    store_callback(lua, &key, func)?;
                    st.borrow_mut()
                        .registrations
                        .push(IsolatedRegistration::Lifecycle {
                            kind,
                            event_name,
                            callback_key: key,
                        });
                    return Ok(());
                }
                unreachable!()
            },
        )?,
    )?;
    let st = Rc::clone(state);
    loom.set(
        "on_custom",
        lua.create_function(
            move |lua, (point, callback, opts): (Value, Value, Option<Value>)| {
                let point = match point {
                    Value::String(s) => s.to_string_lossy(),
                    other => {
                        return Err(reg_err(format!(
                            "loom.on_custom: point name must be a string, got {}",
                            other.type_name()
                        )));
                    }
                };
                if point.trim().is_empty() || point.trim() != point {
                    return Err(reg_err(
                        "loom.on_custom: point name must be non-empty without surrounding whitespace",
                    ));
                }
                if loom_ext::abi::is_reserved_point_name(&point)
                    || IsolatedHookKind::parse(&point).is_some()
                    || IsolatedSessionMutationKind::parse(&point).is_some()
                    || IsolatedLifecycleKind::parse(&point).is_some()
                {
                    return Err(reg_err(format!(
                        "loom.on_custom: `{point}` collides with a reserved built-in hook or lifecycle event"
                    )));
                }
                st.borrow().begin_registration("loom.on_custom", HOOK_REGISTER)?;
                let func = match callback {
                    Value::Function(f) => f,
                    other => {
                        return Err(reg_err(format!(
                            "loom.on_custom `{point}`: callback must be a function, got {}",
                            other.type_name()
                        )));
                    }
                };
                let key = st.borrow_mut().next_key("custom_point", &point);
                let registration = parse_hook_options(&point, key.clone(), opts)?;
                store_callback(lua, &key, func)?;
                st.borrow_mut()
                    .registrations
                    .push(IsolatedRegistration::CustomPoint {
                        point,
                        callback_key: key,
                        registration,
                    });
                Ok(())
            },
        )?,
    )?;
    Ok(())
}

fn install_command_registration(
    lua: &Lua,
    loom: &Table,
    state: &Rc<RefCell<IsolatedSetupState>>,
) -> LuaResult<()> {
    let st = Rc::clone(state);
    loom.set(
        "register_command",
        lua.create_function(move |lua, arg: Value| {
            st.borrow()
                .begin_registration("loom.register_command", COMMAND_REGISTER)?;
            let table = expect_table(arg, "loom.register_command")?;
            let name = required_string(&table, "name", "loom.register_command")?;
            if name.trim().is_empty() || name.starts_with('/') {
                return Err(reg_err(format!(
                    "loom.register_command `{name}`: invalid command name"
                )));
            }
            let context = format!("loom.register_command `{name}`");
            let complete = optional_function(&table, "complete", &context)?;
            let has_completions = complete.is_some();
            let spec = RichCommandSpec {
                name: name.clone(),
                description: optional_string(&table, "description", &context)?,
                argument_hint: optional_string(&table, "argument_hint", &context)?,
                output_mode: parse_output_mode(&table, &context)?,
                action: optional_string(&table, "action", &context)?,
                hidden: optional_bool(&table, "hidden", &context)?,
                overrides_local: optional_bool(&table, "overrides_local", &context)?,
                has_completions,
                keybinding_hint: parse_keybinding_hint(&table, &context)?,
            };
            let execute = required_function(&table, "execute", &context)?;
            let callback_key = st.borrow_mut().next_key("command", &name);
            store_callback(lua, &callback_key, execute)?;
            let complete_callback_key = match complete {
                Some(func) => {
                    let key = st.borrow_mut().next_key("command_complete", &name);
                    store_callback(lua, &key, func)?;
                    Some(key)
                }
                None => None,
            };
            st.borrow_mut()
                .registrations
                .push(IsolatedRegistration::Command {
                    spec,
                    callback_key,
                    complete_callback_key,
                });
            Ok(())
        })?,
    )?;
    Ok(())
}

fn install_provider_registration(
    lua: &Lua,
    loom: &Table,
    state: &Rc<RefCell<IsolatedSetupState>>,
) -> LuaResult<()> {
    let st = Rc::clone(state);
    loom.set(
        "register_provider",
        lua.create_function(move |lua, arg: Value| {
            st.borrow()
                .begin_registration("loom.register_provider", PROVIDER_REGISTER)?;
            let spec = expect_table(arg, "loom.register_provider")?;
            let name = required_string(&spec, "name", "loom.register_provider")?;
            if name.trim().is_empty() {
                return Err(reg_err("loom.register_provider: `name` must not be empty"));
            }
            let context = format!("loom.register_provider `{name}`");
            let stream = required_function(&spec, "stream", &context)?;
            let catalog_models = match field(&spec, "models") {
                Value::Nil => Vec::new(),
                value @ Value::Table(_) => match lua_to_json(value)
                    .map_err(|e| reg_err(format!("{context}: invalid `models`: {e}")))?
                {
                    JsonValue::Array(items) => items,
                    JsonValue::Object(map) if map.is_empty() => Vec::new(),
                    _ => {
                        return Err(reg_err(format!(
                            "{context}: `models` must be an array table"
                        )));
                    }
                },
                other => {
                    return Err(reg_err(format!(
                        "{context}: `models` must be a table, got {}",
                        other.type_name()
                    )));
                }
            };
            let callback_key = st.borrow_mut().next_key("provider", &name);
            store_callback(lua, &callback_key, stream)?;
            st.borrow_mut()
                .registrations
                .push(IsolatedRegistration::Provider {
                    name,
                    callback_key,
                    catalog_models,
                });
            Ok(())
        })?,
    )?;
    Ok(())
}

fn install_middleware_registration(
    lua: &Lua,
    loom: &Table,
    state: &Rc<RefCell<IsolatedSetupState>>,
) -> LuaResult<()> {
    let st = Rc::clone(state);
    loom.set(
        "register_middleware",
        lua.create_function(move |lua, arg: Value| {
            st.borrow()
                .begin_registration("loom.register_middleware", MIDDLEWARE_REGISTER)?;
            let spec = expect_table(arg, "loom.register_middleware")?;
            let explicit_name = optional_string(&spec, "name", "loom.register_middleware")?;
            let mut callbacks = Vec::new();
            for host_only in ["compaction", "system_prompt"] {
                if !matches!(field(&spec, host_only), Value::Nil) {
                    return Err(reg_err(format!(
                        "loom.register_middleware: `{host_only}` middleware is host-only (in-process Rust); Lua extensions support only `model_call` and `tool_call`"
                    )));
                }
            }
            for point in [
                IsolatedMiddlewarePoint::ModelCall,
                IsolatedMiddlewarePoint::ToolCall,
            ] {
                match field(&spec, point.as_str()) {
                    Value::Nil => {}
                    Value::Function(func) => {
                        let required = required_middleware_capability(point.to_core());
                        st.borrow()
                            .begin_registration("loom.register_middleware", required)?;
                        let key = st.borrow_mut().next_key("mw", point.as_str());
                        store_callback(lua, &key, func)?;
                        callbacks.push((point, key));
                    }
                    other => {
                        return Err(reg_err(format!(
                            "loom.register_middleware: `{}` must be a function, got {}",
                            point.as_str(),
                            other.type_name()
                        )));
                    }
                }
            }
            if callbacks.is_empty() {
                return Err(reg_err(
                    "loom.register_middleware: at least one middleware callback is required",
                ));
            }
            let id = match explicit_name {
                Some(name) if !name.trim().is_empty() => name,
                _ => {
                    let mut st_mut = st.borrow_mut();
                    st_mut.next_seq += 1;
                    format!("{}:middleware:{}", st_mut.extension_id, st_mut.next_seq)
                }
            };
            st.borrow_mut()
                .registrations
                .push(IsolatedRegistration::Middleware { id, callbacks });
            Ok(())
        })?,
    )?;
    Ok(())
}
