//! Guarded host session control functions attached to every Lua context table.

use loom_core::{ContextTrust, MessageProvenance};
use loom_ext::{ExtensionContentVisibility, ExtensionContext};
use mlua::{Lua, Result as LuaResult, Table, Value, Variadic};
use serde_json::Value as JsonValue;

fn session_error(what: &str, message: impl Into<String>) -> mlua::Error {
    mlua::Error::RuntimeError(format!("ctx.{what}: {}", message.into()))
}

fn optional_timeout_ms(what: &str, value: Option<Value>) -> LuaResult<Option<u64>> {
    match value {
        None | Some(Value::Nil) => Ok(None),
        Some(Value::Integer(millis)) if millis > 0 => Ok(Some(millis as u64)),
        Some(Value::Number(millis))
            if millis.is_finite()
                && millis.fract() == 0.0
                && millis > 0.0
                && millis <= u64::MAX as f64 =>
        {
            Ok(Some(millis as u64))
        }
        Some(Value::Integer(_) | Value::Number(_)) => {
            Err(session_error(what, "timeout_ms must be a positive integer"))
        }
        Some(other) => Err(session_error(
            what,
            format!("timeout_ms must be a number, got {}", other.type_name()),
        )),
    }
}

fn optional_string(what: &str, field: &str, value: Option<Value>) -> LuaResult<Option<String>> {
    match value {
        None | Some(Value::Nil) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.to_string_lossy())),
        Some(other) => Err(session_error(
            what,
            format!("{field} must be a string or nil, got {}", other.type_name()),
        )),
    }
}

fn required_string(what: &str, field: &str, value: Value) -> LuaResult<String> {
    match value {
        Value::String(text) => Ok(text.to_string_lossy()),
        Value::Nil => Err(session_error(
            what,
            format!("{field} is required and must be a string"),
        )),
        other => Err(session_error(
            what,
            format!("{field} must be a string, got {}", other.type_name()),
        )),
    }
}

/// Adds `is_idle`, `wait_for_idle`, `abort`, `compact`, `fork`,
/// `switch_session`, `navigate_tree`, `reload`, and `shutdown` to a ctx table.
pub(crate) fn attach_session_functions(
    lua: &Lua,
    ctx: &Table,
    context: &ExtensionContext,
) -> LuaResult<()> {
    let idle_context = context.clone();
    ctx.set(
        "is_idle",
        lua.create_function(move |_, ()| -> LuaResult<bool> {
            idle_context
                .is_idle()
                .map_err(|error| session_error("is_idle", error.message))
        })?,
    )?;

    let wait_context = context.clone();
    ctx.set(
        "wait_for_idle",
        lua.create_function(move |_, timeout_ms: Option<Value>| -> LuaResult<bool> {
            let timeout_ms = optional_timeout_ms("wait_for_idle", timeout_ms)?;
            wait_context
                .wait_for_idle(timeout_ms)
                .map_err(|error| session_error("wait_for_idle", error.message))
        })?,
    )?;

    let abort_context = context.clone();
    ctx.set(
        "abort",
        lua.create_function(move |_, ()| -> LuaResult<bool> {
            abort_context
                .abort()
                .map_err(|error| session_error("abort", error.message))?;
            Ok(true)
        })?,
    )?;

    let compact_context = context.clone();
    ctx.set(
        "compact",
        lua.create_function(move |_, instructions: Option<Value>| -> LuaResult<bool> {
            let instructions = optional_string("compact", "instructions", instructions)?;
            compact_context
                .compact(instructions.as_deref())
                .map_err(|error| session_error("compact", error.message))?;
            Ok(true)
        })?,
    )?;

    let fork_context = context.clone();
    ctx.set(
        "fork",
        lua.create_function(move |_, entry_id: Option<Value>| -> LuaResult<bool> {
            let entry_id = optional_string("fork", "entry_id", entry_id)?;
            fork_context
                .fork(entry_id.as_deref())
                .map_err(|error| session_error("fork", error.message))?;
            Ok(true)
        })?,
    )?;

    let switch_context = context.clone();
    ctx.set(
        "switch_session",
        lua.create_function(move |_, session_id: Value| -> LuaResult<bool> {
            let session_id = required_string("switch_session", "session_id", session_id)?;
            switch_context
                .switch_session(&session_id)
                .map_err(|error| session_error("switch_session", error.message))?;
            Ok(true)
        })?,
    )?;

    let navigate_context = context.clone();
    ctx.set(
        "navigate_tree",
        lua.create_function(move |_, entry_id: Value| -> LuaResult<bool> {
            let entry_id = required_string("navigate_tree", "entry_id", entry_id)?;
            navigate_context
                .navigate_tree(&entry_id)
                .map_err(|error| session_error("navigate_tree", error.message))?;
            Ok(true)
        })?,
    )?;

    let reload_context = context.clone();
    ctx.set(
        "reload",
        lua.create_function(move |_, ()| -> LuaResult<bool> {
            reload_context
                .reload()
                .map_err(|error| session_error("reload", error.message))?;
            Ok(true)
        })?,
    )?;

    let shutdown_context = context.clone();
    ctx.set(
        "shutdown",
        lua.create_function(move |_, ()| -> LuaResult<bool> {
            shutdown_context
                .shutdown()
                .map_err(|error| session_error("shutdown", error.message))?;
            Ok(true)
        })?,
    )?;

    Ok(())
}

fn set_json_value(lua: &Lua, ctx: &Table, name: &str, value: JsonValue) -> LuaResult<()> {
    let converted = crate::convert::json_to_lua(lua, &value)
        .map_err(|error| session_error(name, format!("failed to convert value: {error}")))?;
    ctx.set(name, converted)
}

pub(crate) fn attach_metadata_functions(
    lua: &Lua,
    ctx: &Table,
    context: &ExtensionContext,
) -> LuaResult<()> {
    let name_context = context.clone();
    ctx.set(
        "session_name",
        lua.create_function(move |_, ()| -> LuaResult<Option<String>> {
            name_context
                .session_name()
                .map_err(|error| session_error("session_name", error.message))
        })?,
    )?;

    let set_name_context = context.clone();
    ctx.set(
        "set_session_name",
        lua.create_function(move |_, name: Value| -> LuaResult<String> {
            let name = required_string("set_session_name", "name", name)?;
            set_name_context
                .set_session_name(&name)
                .map_err(|error| session_error("set_session_name", error.message))
        })?,
    )?;

    let clear_name_context = context.clone();
    ctx.set(
        "clear_session_name",
        lua.create_function(move |_, ()| -> LuaResult<String> {
            clear_name_context
                .clear_session_name()
                .map_err(|error| session_error("clear_session_name", error.message))
        })?,
    )?;

    let labels_context = context.clone();
    ctx.set(
        "labels",
        lua.create_function(move |lua, ()| -> LuaResult<Value> {
            let labels = labels_context
                .session_labels()
                .map_err(|error| session_error("labels", error.message))?;
            let value = serde_json::to_value(labels)
                .map_err(|error| session_error("labels", error.to_string()))?;
            crate::convert::json_to_lua(lua, &value)
        })?,
    )?;

    let add_label_context = context.clone();
    ctx.set(
        "add_label",
        lua.create_function(move |_, label: Value| -> LuaResult<String> {
            let label = required_string("add_label", "label", label)?;
            add_label_context
                .add_session_label(&label)
                .map_err(|error| session_error("add_label", error.message))
        })?,
    )?;

    let remove_label_context = context.clone();
    ctx.set(
        "remove_label",
        lua.create_function(move |_, label: Value| -> LuaResult<String> {
            let label = required_string("remove_label", "label", label)?;
            remove_label_context
                .remove_session_label(&label)
                .map_err(|error| session_error("remove_label", error.message))
        })?,
    )?;

    let bookmarks_context = context.clone();
    ctx.set(
        "bookmarks",
        lua.create_function(move |lua, ()| -> LuaResult<Value> {
            let bookmarks = bookmarks_context
                .session_bookmarks()
                .map_err(|error| session_error("bookmarks", error.message))?;
            let value = serde_json::to_value(bookmarks)
                .map_err(|error| session_error("bookmarks", error.to_string()))?;
            crate::convert::json_to_lua(lua, &value)
        })?,
    )?;

    let set_bookmark_context = context.clone();
    ctx.set(
        "set_bookmark",
        lua.create_function(
            move |_, (entry_id, label): (Value, Option<Value>)| -> LuaResult<String> {
                let entry_id = required_string("set_bookmark", "entry_id", entry_id)?;
                let label = optional_string("set_bookmark", "label", label)?;
                set_bookmark_context
                    .set_session_bookmark(&entry_id, label.as_deref())
                    .map_err(|error| session_error("set_bookmark", error.message))
            },
        )?,
    )?;

    let remove_bookmark_context = context.clone();
    ctx.set(
        "remove_bookmark",
        lua.create_function(move |_, entry_id: Value| -> LuaResult<String> {
            let entry_id = required_string("remove_bookmark", "entry_id", entry_id)?;
            remove_bookmark_context
                .remove_session_bookmark(&entry_id)
                .map_err(|error| session_error("remove_bookmark", error.message))
        })?,
    )?;

    let metadata_context = context.clone();
    ctx.set(
        "session_metadata",
        lua.create_function(move |lua, namespace: Value| -> LuaResult<Value> {
            let namespace = required_string("session_metadata", "namespace", namespace)?;
            let metadata = metadata_context
                .session_metadata(&namespace)
                .map_err(|error| session_error("session_metadata", error.message))?;
            let value = serde_json::to_value(metadata)
                .map_err(|error| session_error("session_metadata", error.to_string()))?;
            crate::convert::json_to_lua(lua, &value)
        })?,
    )?;

    let set_metadata_context = context.clone();
    let set_metadata =
        lua.create_function(move |_, args: Variadic<Value>| -> LuaResult<String> {
            let (namespace, key, value) = match args.as_slice() {
                [Value::Table(table)] => (
                    required_string(
                        "set_session_metadata",
                        "namespace",
                        crate::convert::field(table, "namespace"),
                    )?,
                    required_string(
                        "set_session_metadata",
                        "key",
                        crate::convert::field(table, "key"),
                    )?,
                    crate::convert::field(table, "value"),
                ),
                [namespace, key, value] => (
                    required_string("set_session_metadata", "namespace", namespace.clone())?,
                    required_string("set_session_metadata", "key", key.clone())?,
                    value.clone(),
                ),
                _ => {
                    return Err(session_error(
                        "set_session_metadata",
                        "expected a table argument or namespace, key, value",
                    ));
                }
            };
            let value = crate::convert::lua_to_json(value)
                .map_err(|error| session_error("set_session_metadata", error))?;
            set_metadata_context
                .append_session_metadata(&namespace, &key, value)
                .map_err(|error| session_error("set_session_metadata", error.message))
        })?;
    ctx.set("set_session_metadata", set_metadata.clone())?;
    ctx.set("append_session_metadata", set_metadata)?;

    let remove_metadata_context = context.clone();
    ctx.set(
        "remove_session_metadata",
        lua.create_function(move |_, args: Variadic<Value>| -> LuaResult<String> {
            let (namespace, key) = match args.as_slice() {
                [Value::Table(table)] => (
                    required_string(
                        "remove_session_metadata",
                        "namespace",
                        crate::convert::field(table, "namespace"),
                    )?,
                    required_string(
                        "remove_session_metadata",
                        "key",
                        crate::convert::field(table, "key"),
                    )?,
                ),
                [namespace, key] => (
                    required_string("remove_session_metadata", "namespace", namespace.clone())?,
                    required_string("remove_session_metadata", "key", key.clone())?,
                ),
                _ => {
                    return Err(session_error(
                        "remove_session_metadata",
                        "expected a table argument or namespace, key",
                    ));
                }
            };
            remove_metadata_context
                .remove_session_metadata(&namespace, &key)
                .map_err(|error| session_error("remove_session_metadata", error.message))
        })?,
    )?;

    attach_content_functions(lua, ctx, context)
}

fn parse_content_visibility(value: Option<Value>) -> LuaResult<ExtensionContentVisibility> {
    match value {
        None | Some(Value::Nil) => Ok(ExtensionContentVisibility::Both),
        Some(Value::String(value)) => match value.to_string_lossy().as_str() {
            "model_only" => Ok(ExtensionContentVisibility::ModelOnly),
            "user_only" => Ok(ExtensionContentVisibility::UserOnly),
            "both" => Ok(ExtensionContentVisibility::Both),
            other => Err(session_error(
                "append_content",
                format!(
                    "invalid `visibility` value `{other}`: expected model_only, user_only, or both"
                ),
            )),
        },
        Some(other) => Err(session_error(
            "append_content",
            format!(
                "invalid `visibility`: expected a string, got {}",
                other.type_name()
            ),
        )),
    }
}

fn parse_provenance(
    value: Option<Value>,
    extension_id: &str,
    custom_type: &str,
) -> LuaResult<MessageProvenance> {
    let mut source = format!("extension:{extension_id}");
    let mut trust = ContextTrust::Untrusted;
    let mut kind = custom_type.to_string();
    match value {
        None | Some(Value::Nil) => {}
        Some(Value::Table(table)) => {
            match crate::convert::field(&table, "source") {
                Value::Nil => {}
                Value::String(text) => {
                    let text = text.to_string_lossy();
                    if text.trim().is_empty() {
                        return Err(session_error(
                            "append_content",
                            "`provenance.source` must not be blank",
                        ));
                    }
                    source = text;
                }
                other => {
                    return Err(session_error(
                        "append_content",
                        format!(
                            "invalid `provenance.source`: expected a string, got {}",
                            other.type_name()
                        ),
                    ));
                }
            }
            match crate::convert::field(&table, "trust") {
                Value::Nil => {}
                Value::String(text) => match text.to_string_lossy().as_str() {
                    "trusted" => trust = ContextTrust::Trusted,
                    "untrusted" => trust = ContextTrust::Untrusted,
                    other => {
                        return Err(session_error(
                            "append_content",
                            format!(
                                "invalid `provenance.trust` value `{other}`: expected trusted or untrusted"
                            ),
                        ));
                    }
                },
                other => {
                    return Err(session_error(
                        "append_content",
                        format!(
                            "invalid `provenance.trust`: expected a string, got {}",
                            other.type_name()
                        ),
                    ));
                }
            }
            match crate::convert::field(&table, "kind") {
                Value::Nil => {}
                Value::String(text) => {
                    let text = text.to_string_lossy();
                    if text.trim().is_empty() {
                        return Err(session_error(
                            "append_content",
                            "`provenance.kind` must not be blank",
                        ));
                    }
                    kind = text;
                }
                other => {
                    return Err(session_error(
                        "append_content",
                        format!(
                            "invalid `provenance.kind`: expected a string, got {}",
                            other.type_name()
                        ),
                    ));
                }
            }
        }
        Some(other) => {
            return Err(session_error(
                "append_content",
                format!(
                    "invalid `provenance`: expected a table, got {}",
                    other.type_name()
                ),
            ));
        }
    }
    Ok(MessageProvenance {
        source,
        trust,
        kind,
    })
}

pub(crate) fn parse_append_content(
    value: Value,
    context: &ExtensionContext,
    what: &str,
) -> LuaResult<(
    String,
    ExtensionContentVisibility,
    MessageProvenance,
    Vec<loom_core::ContentBlock>,
)> {
    let table = match value {
        Value::Table(table) => table,
        other => {
            return Err(session_error(
                what,
                format!("expected a table argument, got {}", other.type_name()),
            ));
        }
    };
    let custom_type = match crate::convert::field(&table, "custom_type") {
        Value::String(text) if !text.to_string_lossy().trim().is_empty() => text.to_string_lossy(),
        Value::String(_) | Value::Nil => {
            return Err(session_error(
                what,
                "`custom_type` is required and must be a non-empty string",
            ));
        }
        other => {
            return Err(session_error(
                what,
                format!("`custom_type` must be a string, got {}", other.type_name()),
            ));
        }
    };
    let visibility = parse_content_visibility(Some(crate::convert::field(&table, "visibility")))
        .map_err(|error| match error {
            mlua::Error::RuntimeError(message) => {
                session_error(what, message.replacen("ctx.append_content: ", "", 1))
            }
            other => other,
        })?;
    let content_value = crate::convert::field(&table, "content");
    if matches!(content_value, Value::Nil) {
        return Err(session_error(what, "`content` is required"));
    }
    let content_json = crate::convert::lua_to_json(content_value)
        .map_err(|error| session_error(what, format!("invalid `content`: {error}")))?;
    let content = parse_extension_content_json(content_json)
        .map_err(|error| session_error(what, format!("invalid `content`: {error}")))?;
    if content.is_empty() {
        return Err(session_error(what, "`content` must not be empty"));
    }
    let provenance = parse_provenance(
        Some(crate::convert::field(&table, "provenance")),
        context.extension_id().as_str(),
        &custom_type,
    )
    .map_err(|error| match error {
        mlua::Error::RuntimeError(message) => {
            session_error(what, message.replacen("ctx.append_content: ", "", 1))
        }
        other => other,
    })?;
    Ok((custom_type, visibility, provenance, content))
}

fn parse_extension_content_json(json: JsonValue) -> Result<Vec<loom_core::ContentBlock>, String> {
    match json {
        JsonValue::String(text) => Ok(vec![loom_core::ContentBlock::text(text)]),
        other => crate::bridge::parse_content_blocks_json(other),
    }
}

fn attach_content_functions(lua: &Lua, ctx: &Table, context: &ExtensionContext) -> LuaResult<()> {
    let append_context = context.clone();
    ctx.set(
        "append_content",
        lua.create_function(move |_, value: Value| -> LuaResult<String> {
            let (custom_type, visibility, provenance, content) =
                parse_append_content(value, &append_context, "append_content")?;
            append_context
                .append_extension_content(&custom_type, visibility, provenance, content)
                .map_err(|error| session_error("append_content", error.message))
        })?,
    )?;
    let _ = lua;
    let _ = set_json_value;
    Ok(())
}
