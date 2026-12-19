//! `loom.jobs` Lua table: auxiliary model job status, listing, and cancel.

use std::cell::RefCell;
use std::rc::Rc;

use loom_ext::JobInfo;
use mlua::{Lua, Result as LuaResult, Table, Value};

use crate::convert::json_to_lua;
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

/// Installs `loom.jobs` with `cancel`, `status`, and `list`.
pub(crate) fn install_jobs(
    lua: &Lua,
    loom: &Table,
    state: &Rc<RefCell<SetupState>>,
) -> LuaResult<()> {
    let jobs = lua.create_table()?;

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
