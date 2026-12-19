//! Blocking bridge from synchronous Lua callbacks to the async extension UI
//! broker on `loom_ext::ExtensionContext`.
//!
//! The Lua actor owns a current-thread Tokio runtime and `LocalSet`; callbacks
//! run synchronously on that thread inside `LocalSet::block_on`. Calling
//! `block_on` on that same runtime from a callback would deadlock or panic, so
//! each UI call runs the async `ExtensionContext` method on a scoped helper OS
//! thread with its own current-thread runtime and joins it. The actor thread is
//! blocked while the broker call is in flight (expected for interactive UI);
//! broker wait timeouts bound that block, and the Lua instruction timeout hook
//! cannot preempt a callback that is blocked inside a Rust UI call.

use std::cell::RefCell;
use std::future::Future;
use std::rc::Rc;

use loom_core::{ErrorKind, LoomError};
use loom_ext::{
    ExtensionContext, ExtensionUiHandle, ExtensionUiResponse, UiCspPolicy, UiDescriptor,
    UiDescriptorLevel, UiDescriptorProgress, UiDocument, UiRenderDescriptor, UiRenderKind,
    UiResourceDeclaration, UiResourcePermission, UiSlot,
};
use mlua::{Lua, Result as LuaResult, Table, Value};
use serde::Deserialize;

use crate::convert::{json_to_lua, lua_to_json};
use crate::lua_api::current_context;
use crate::registrations::SetupState;
use crate::thread_bridge::block_on_context;

fn ui_error(what: &str, message: impl std::fmt::Display) -> mlua::Error {
    mlua::Error::RuntimeError(format!("{what}: {message}"))
}

/// Lua has one empty table for both `{}` and `[]`; the converter maps it to a
/// JSON object, so normalize empty tables in document list positions to arrays
/// before deserializing into `UiDocument`.
fn normalize_document_json(json: &mut serde_json::Value) {
    fn empty_table_to_array(value: &mut serde_json::Value) {
        if matches!(value, serde_json::Value::Object(map) if map.is_empty()) {
            *value = serde_json::Value::Array(Vec::new());
        }
    }

    fn normalize_node(value: &mut serde_json::Value) {
        let Some(map) = value.as_object_mut() else {
            return;
        };
        match map.get("type").and_then(serde_json::Value::as_str) {
            Some("row") => {
                if let Some(children) = map.get_mut("children") {
                    empty_table_to_array(children);
                    if let Some(items) = children.as_array_mut() {
                        for item in items {
                            normalize_node(item);
                        }
                    }
                }
            }
            Some("select") => {
                if let Some(options) = map.get_mut("options") {
                    empty_table_to_array(options);
                }
            }
            Some("form") => {
                if let Some(fields) = map.get_mut("fields") {
                    empty_table_to_array(fields);
                    if let Some(items) = fields.as_array_mut() {
                        for item in items {
                            normalize_node(item);
                        }
                    }
                }
            }
            Some("list") => {
                if let Some(items) = map.get_mut("items") {
                    empty_table_to_array(items);
                }
            }
            _ => {}
        }
    }

    let Some(map) = json.as_object_mut() else {
        return;
    };
    if let Some(body) = map.get_mut("body") {
        empty_table_to_array(body);
        if let Some(items) = body.as_array_mut() {
            for item in items {
                normalize_node(item);
            }
        }
    }
}

fn parse_document(what: &str, value: Value) -> LuaResult<UiDocument> {
    let mut json = lua_to_json(value)
        .map_err(|error| ui_error(what, format!("invalid UI document: {error}")))?;
    normalize_document_json(&mut json);
    serde_json::from_value(json)
        .map_err(|error| ui_error(what, format!("invalid UI document: {error}")))
}

fn parse_handle(what: &str, value: Value) -> LuaResult<ExtensionUiHandle> {
    let json = lua_to_json(value)
        .map_err(|error| ui_error(what, format!("invalid UI handle: {error}")))?;
    serde_json::from_value(json)
        .map_err(|error| ui_error(what, format!("invalid UI handle: {error}")))
}

fn serialize_handle(lua: &Lua, what: &str, handle: &ExtensionUiHandle) -> LuaResult<Value> {
    let json = serde_json::to_value(handle).map_err(|error| ui_error(what, error))?;
    json_to_lua(lua, &json).map_err(|error| ui_error(what, error))
}

fn serialize_response(lua: &Lua, what: &str, response: &ExtensionUiResponse) -> LuaResult<Value> {
    let json = serde_json::to_value(response).map_err(|error| ui_error(what, error))?;
    json_to_lua(lua, &json).map_err(|error| ui_error(what, error))
}

/// Runs one broker future on a scoped helper thread with its own Tokio
/// runtime, so blocking the actor thread on `join` never re-enters the actor's
/// current-thread runtime.
fn block_on_broker<T, F>(what: &str, future: F) -> LuaResult<T>
where
    T: Send,
    F: Future<Output = Result<T, LoomError>> + Send,
{
    let joined = std::thread::scope(|scope| {
        scope
            .spawn(move || -> Result<T, LoomError> {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|error| {
                        LoomError::new(
                            ErrorKind::Internal,
                            format!("failed to start extension UI bridge runtime: {error}"),
                        )
                    })?;
                runtime.block_on(future)
            })
            .join()
    });
    match joined {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => Err(ui_error(what, error)),
        Err(_) => Err(ui_error(what, "extension UI bridge thread panicked")),
    }
}

/// Adds `show_ui`, `update_ui`, `close_ui`, `wait_ui`, and `request_ui` to a
/// Lua context table. Table shapes follow the `UiDocument` JSON schema; handles
/// and responses round-trip as Lua tables.
pub(crate) fn attach_ui_functions(
    lua: &Lua,
    ctx: &Table,
    context: &ExtensionContext,
) -> LuaResult<()> {
    let show_context = context.clone();
    ctx.set(
        "show_ui",
        lua.create_function(move |lua, document: Value| -> LuaResult<Value> {
            let document = parse_document("show_ui", document)?;
            let context = show_context.clone();
            let handle =
                block_on_broker("show_ui", async move { context.show_ui(document).await })?;
            serialize_handle(lua, "show_ui", &handle)
        })?,
    )?;

    let update_context = context.clone();
    ctx.set(
        "update_ui",
        lua.create_function(
            move |_, (handle, document): (Value, Value)| -> LuaResult<()> {
                let handle = parse_handle("update_ui", handle)?;
                let document = parse_document("update_ui", document)?;
                let context = update_context.clone();
                block_on_broker("update_ui", async move {
                    context.update_ui(&handle, document).await
                })?;
                Ok(())
            },
        )?,
    )?;

    let close_context = context.clone();
    ctx.set(
        "close_ui",
        lua.create_function(
            move |_, (handle, reason): (Value, Option<Value>)| -> LuaResult<()> {
                let handle = parse_handle("close_ui", handle)?;
                let reason = match reason {
                    None | Some(Value::Nil) => None,
                    Some(Value::String(reason)) => Some(reason.to_string_lossy()),
                    Some(other) => {
                        return Err(ui_error(
                            "close_ui",
                            format!("reason must be a string or nil, got {}", other.type_name()),
                        ));
                    }
                };
                let context = close_context.clone();
                block_on_broker("close_ui", async move {
                    context.close_ui(&handle, reason).await
                })?;
                Ok(())
            },
        )?,
    )?;

    let wait_context = context.clone();
    ctx.set(
        "wait_ui",
        lua.create_function(move |lua, handle: Value| -> LuaResult<Value> {
            let handle = parse_handle("wait_ui", handle)?;
            let context = wait_context.clone();
            let response =
                block_on_broker("wait_ui", async move { context.wait_ui(&handle).await })?;
            serialize_response(lua, "wait_ui", &response)
        })?,
    )?;

    let request_context = context.clone();
    ctx.set(
        "request_ui",
        lua.create_function(move |lua, document: Value| -> LuaResult<Value> {
            let document = parse_document("request_ui", document)?;
            let context = request_context.clone();
            let response =
                block_on_broker(
                    "request_ui",
                    async move { context.request_ui(document).await },
                )?;
            serialize_response(lua, "request_ui", &response)
        })?,
    )?;

    Ok(())
}

/// Descriptor payload accepted from `loom.ui.descriptor`. The extension field is
/// omitted so scripts cannot spoof another extension and unknown fields fail.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DescriptorInput {
    id: String,
    slot: UiSlot,
    text: String,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    detail: Option<String>,
    #[serde(default)]
    level: Option<UiDescriptorLevel>,
    #[serde(default)]
    progress: Option<UiDescriptorProgress>,
    #[serde(default)]
    custom_type: Option<String>,
    #[serde(default)]
    ephemeral: bool,
}

/// Render descriptor payload accepted from `loom.ui.render_descriptor`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RenderDescriptorInput {
    kind: UiRenderKind,
    custom_type: String,
    fallback_text: String,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    accent: Option<String>,
    #[serde(default)]
    structured_content: Option<serde_json::Value>,
}

/// Resource declaration payload accepted from `loom.ui.declare_resource`. The
/// extension field is optional: omitted means the active extension, and a
/// mismatched value is rejected by the context capability check.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ResourceDeclarationInput {
    uri: String,
    #[serde(default)]
    extension: Option<String>,
    #[serde(default)]
    title: Option<String>,
    fallback_text: String,
    #[serde(default)]
    structured_content: Option<serde_json::Value>,
    #[serde(default)]
    csp: UiCspPolicy,
    #[serde(default)]
    permissions: Vec<UiResourcePermission>,
}

fn parse_ui_table(what: &str, value: Value) -> LuaResult<serde_json::Value> {
    let table = match value {
        Value::Table(table) => table,
        other => {
            return Err(ui_error(
                what,
                format!("expected a table argument, got {}", other.type_name()),
            ));
        }
    };
    let json = lua_to_json(Value::Table(table)).map_err(|error| ui_error(what, error))?;
    if !json.is_object() {
        return Err(ui_error(what, "expected a table with named fields"));
    }
    Ok(json)
}

/// Lua has one empty table for both `{}` and `[]`; normalize empty tables in
/// resource list fields so declarations with omitted CSP entries or permissions
/// deserialize as empty vectors.
fn normalize_resource_json(json: &mut serde_json::Value) {
    let Some(map) = json.as_object_mut() else {
        return;
    };
    if matches!(map.get("permissions"), Some(serde_json::Value::Object(inner)) if inner.is_empty())
    {
        map.insert(
            "permissions".to_string(),
            serde_json::Value::Array(Vec::new()),
        );
    }
    if let Some(serde_json::Value::Object(csp)) = map.get_mut("csp") {
        for key in ["script_src", "connect_src", "style_src", "img_src"] {
            if matches!(csp.get(key), Some(serde_json::Value::Object(inner)) if inner.is_empty()) {
                csp.insert(key.to_string(), serde_json::Value::Array(Vec::new()));
            }
        }
    }
}

fn parse_descriptor_input(what: &str, value: Value) -> LuaResult<UiDescriptor> {
    let json = parse_ui_table(what, value)?;
    let input: DescriptorInput = serde_json::from_value(json)
        .map_err(|error| ui_error(what, format!("invalid UI descriptor: {error}")))?;
    Ok(UiDescriptor {
        // The context stamps the owning extension before validation.
        extension: String::new(),
        id: input.id,
        slot: input.slot,
        text: input.text,
        title: input.title,
        detail: input.detail,
        level: input.level,
        progress: input.progress,
        custom_type: input.custom_type,
        ephemeral: input.ephemeral,
    })
}

fn parse_render_descriptor_input(what: &str, value: Value) -> LuaResult<UiRenderDescriptor> {
    let json = parse_ui_table(what, value)?;
    let input: RenderDescriptorInput = serde_json::from_value(json)
        .map_err(|error| ui_error(what, format!("invalid render descriptor: {error}")))?;
    Ok(UiRenderDescriptor {
        extension: String::new(),
        kind: input.kind,
        custom_type: input.custom_type,
        fallback_text: input.fallback_text,
        title: input.title,
        label: input.label,
        accent: input.accent,
        structured_content: input.structured_content,
    })
}

fn parse_string_argument(what: &str, name: &str, value: Value) -> LuaResult<String> {
    match value {
        Value::String(text) => Ok(text.to_string_lossy()),
        other => Err(ui_error(
            what,
            format!("`{name}` must be a string, got {}", other.type_name()),
        )),
    }
}

fn parse_render_kind_argument(what: &str, value: Value) -> LuaResult<UiRenderKind> {
    let name = parse_string_argument(what, "kind", value)?;
    match name.as_str() {
        "message" => Ok(UiRenderKind::Message),
        "entry" => Ok(UiRenderKind::Entry),
        "tool" => Ok(UiRenderKind::Tool),
        other => Err(ui_error(
            what,
            format!("`kind` must be one of message, entry, or tool, got `{other}`"),
        )),
    }
}

/// Installs the global `loom.ui` table for UI descriptors, render descriptors,
/// and `ui://` resource declarations. All functions operate on the active
/// extension context so capability grants, generation freshness, and sink
/// ownership are enforced by the context.
pub(crate) fn install_ui(
    lua: &Lua,
    loom: &Table,
    state: &Rc<RefCell<SetupState>>,
) -> LuaResult<()> {
    let ui = lua.create_table()?;

    let descriptor_state = Rc::clone(state);
    ui.set(
        "descriptor",
        lua.create_function(move |_, value: Value| -> LuaResult<bool> {
            let what = "loom.ui.descriptor";
            let context = current_context(&descriptor_state, what)?;
            let descriptor = parse_descriptor_input(what, value)?;
            context
                .set_ui_descriptor(descriptor)
                .map_err(|error| ui_error(what, error.message))?;
            Ok(true)
        })?,
    )?;

    let remove_state = Rc::clone(state);
    ui.set(
        "remove_descriptor",
        lua.create_function(move |_, id: Value| -> LuaResult<bool> {
            let what = "loom.ui.remove_descriptor";
            let id = parse_string_argument(what, "id", id)?;
            let context = current_context(&remove_state, what)?;
            context
                .remove_ui_descriptor(&id)
                .map_err(|error| ui_error(what, error.message))
        })?,
    )?;

    let render_state = Rc::clone(state);
    ui.set(
        "render_descriptor",
        lua.create_function(move |_, value: Value| -> LuaResult<bool> {
            let what = "loom.ui.render_descriptor";
            let context = current_context(&render_state, what)?;
            let descriptor = parse_render_descriptor_input(what, value)?;
            context
                .set_ui_render_descriptor(descriptor)
                .map_err(|error| ui_error(what, error.message))?;
            Ok(true)
        })?,
    )?;

    let remove_render_state = Rc::clone(state);
    ui.set(
        "remove_render_descriptor",
        lua.create_function(
            move |_, (kind, custom_type): (Value, Value)| -> LuaResult<bool> {
                let what = "loom.ui.remove_render_descriptor";
                let kind = parse_render_kind_argument(what, kind)?;
                let custom_type = parse_string_argument(what, "custom_type", custom_type)?;
                let context = current_context(&remove_render_state, what)?;
                context
                    .remove_ui_render_descriptor(kind, &custom_type)
                    .map_err(|error| ui_error(what, error.message))
            },
        )?,
    )?;

    let clear_state = Rc::clone(state);
    ui.set(
        "clear_descriptors",
        lua.create_function(move |_, ()| -> LuaResult<bool> {
            let what = "loom.ui.clear_descriptors";
            let context = current_context(&clear_state, what)?;
            context
                .clear_ui_descriptors()
                .map_err(|error| ui_error(what, error.message))?;
            Ok(true)
        })?,
    )?;

    let declare_state = Rc::clone(state);
    ui.set(
        "declare_resource",
        lua.create_function(move |_, value: Value| -> LuaResult<bool> {
            let what = "loom.ui.declare_resource";
            let context = current_context(&declare_state, what)?;
            let mut json = parse_ui_table(what, value)?;
            normalize_resource_json(&mut json);
            let input: ResourceDeclarationInput = serde_json::from_value(json)
                .map_err(|error| ui_error(what, format!("invalid ui resource: {error}")))?;
            let declaration = UiResourceDeclaration {
                uri: input.uri,
                extension: input
                    .extension
                    .unwrap_or_else(|| context.extension_id().as_str().to_string()),
                title: input.title,
                fallback_text: input.fallback_text,
                structured_content: input.structured_content,
                csp: input.csp,
                permissions: input.permissions,
            };
            let target = context.clone();
            block_on_context(what, async move {
                target.declare_ui_resource(declaration).await
            })?;
            Ok(true)
        })?,
    )?;

    let withdraw_state = Rc::clone(state);
    ui.set(
        "withdraw_resource",
        lua.create_function(move |_, uri: Value| -> LuaResult<bool> {
            let what = "loom.ui.withdraw_resource";
            let uri = parse_string_argument(what, "uri", uri)?;
            let context = current_context(&withdraw_state, what)?;
            let target = context.clone();
            block_on_context(what, async move { target.withdraw_ui_resource(&uri).await })?;
            Ok(true)
        })?,
    )?;

    loom.set("ui", ui)?;
    Ok(())
}
