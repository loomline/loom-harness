//! `loom.jobs` Lua table: auxiliary model job submit, status, listing, and cancel.

use std::cell::RefCell;
use std::rc::Rc;

use loom_ext::JobInfo;
use mlua::{Lua, Result as LuaResult, Table, Value};
use serde_json::Value as JsonValue;

use crate::bridge::parse_model_complete_json;
use crate::convert::{json_to_lua, lua_to_json};
use crate::lua_api::{current_context, reg_err};
use crate::registrations::SetupState;

fn job_id_arg(what: &str, job_id: Value) -> LuaResult<String> {
    match job_id {
        Value::String(job_id) if !job_id.to_string_lossy().is_empty() => {
            Ok(job_id.to_string_lossy())
        }
        Value::String(_) | Value::Nil => Err(reg_err(format!(
            "{what}: `job_id` must be a non-empty job id string"
        ))),
        other => Err(reg_err(format!(
            "{what}: `job_id` must be a job id string, got {}",
            other.type_name()
        ))),
    }
}

fn job_to_lua(lua: &Lua, what: &str, job: &JobInfo) -> LuaResult<Value> {
    let json = serde_json::to_value(job)
        .map_err(|error| reg_err(format!("{what}: failed to serialize job: {error}")))?;
    json_to_lua(lua, &json).map_err(|error| reg_err(format!("{what}: {error}")))
}

fn validate_submit_spec(json: &JsonValue) -> Result<(), String> {
    let Some(map) = json.as_object() else {
        return Ok(());
    };
    for field in ["kind", "type"] {
        if let Some(value) = map.get(field) {
            match value {
                JsonValue::String(kind) if kind == "model_complete" => {}
                JsonValue::String(kind) => {
                    return Err(format!("unsupported job kind `{kind}`"));
                }
                _ => return Err(format!("invalid `{field}`: expected job kind string")),
            }
        }
    }
    Ok(())
}

/// Installs `loom.jobs` with `submit`, `cancel`, `status`, and `list`.
pub(crate) fn install_jobs(
    lua: &Lua,
    loom: &Table,
    state: &Rc<RefCell<SetupState>>,
) -> LuaResult<()> {
    let jobs = lua.create_table()?;

    let state_ref = Rc::clone(state);
    let submit = lua.create_function(move |_, spec: Value| -> LuaResult<String> {
        let json =
            lua_to_json(spec).map_err(|error| reg_err(format!("loom.jobs.submit: {error}")))?;
        validate_submit_spec(&json)
            .map_err(|error| reg_err(format!("loom.jobs.submit: {error}")))?;
        let request = parse_model_complete_json(json)
            .map_err(|error| reg_err(format!("loom.jobs.submit: {error}")))?;
        let context = current_context(&state_ref, "loom.jobs.submit")?;
        context
            .model_complete(request)
            .map_err(|error| reg_err(format!("loom.jobs.submit: {}", error.message)))
    })?;
    jobs.set("submit", submit)?;

    let state_ref = Rc::clone(state);
    let cancel = lua.create_function(move |_, job_id: Value| -> LuaResult<bool> {
        let context = current_context(&state_ref, "loom.jobs.cancel")?;
        let job_id = job_id_arg("loom.jobs.cancel", job_id)?;
        context
            .cancel_model_job(&job_id)
            .map_err(|error| reg_err(format!("loom.jobs.cancel: {}", error.message)))
    })?;
    jobs.set("cancel", cancel)?;

    let state_ref = Rc::clone(state);
    let status = lua.create_function(move |lua, job_id: Value| -> LuaResult<Value> {
        let context = current_context(&state_ref, "loom.jobs.status")?;
        let job_id = job_id_arg("loom.jobs.status", job_id)?;
        let job = context
            .job_status(&job_id)
            .map_err(|error| reg_err(format!("loom.jobs.status: {}", error.message)))?;
        match job {
            Some(job) => job_to_lua(lua, "loom.jobs.status", &job),
            None => Ok(Value::Nil),
        }
    })?;
    jobs.set("status", status)?;

    let state_ref = Rc::clone(state);
    let list = lua.create_function(move |lua, ()| -> LuaResult<Value> {
        let context = current_context(&state_ref, "loom.jobs.list")?;
        let jobs = context
            .list_jobs()
            .map_err(|error| reg_err(format!("loom.jobs.list: {}", error.message)))?;
        let json = serde_json::to_value(&jobs).map_err(|error| {
            reg_err(format!("loom.jobs.list: failed to serialize jobs: {error}"))
        })?;
        json_to_lua(lua, &json).map_err(|error| reg_err(format!("loom.jobs.list: {error}")))
    })?;
    jobs.set("list", list)?;

    loom.set("jobs", jobs)?;
    Ok(())
}

/// Adds `job_status` and `list_jobs` to a callback/tool/command context table.
pub(crate) fn attach_job_context_functions(
    lua: &Lua,
    ctx: &Table,
    context: &loom_ext::ExtensionContext,
) -> LuaResult<()> {
    let status_context = context.clone();
    ctx.set(
        "job_status",
        lua.create_function(move |lua, job_id: Value| -> LuaResult<Value> {
            let job_id = job_id_arg("ctx.job_status", job_id)?;
            let job = status_context
                .job_status(&job_id)
                .map_err(|error| reg_err(format!("ctx.job_status: {}", error.message)))?;
            match job {
                Some(job) => job_to_lua(lua, "ctx.job_status", &job),
                None => Ok(Value::Nil),
            }
        })?,
    )?;
    let list_context = context.clone();
    ctx.set(
        "list_jobs",
        lua.create_function(move |lua, ()| -> LuaResult<Value> {
            let jobs = list_context
                .list_jobs()
                .map_err(|error| reg_err(format!("ctx.list_jobs: {}", error.message)))?;
            let json = serde_json::to_value(&jobs).map_err(|error| {
                reg_err(format!("ctx.list_jobs: failed to serialize jobs: {error}"))
            })?;
            json_to_lua(lua, &json).map_err(|error| reg_err(format!("ctx.list_jobs: {error}")))
        })?,
    )?;
    Ok(())
}
