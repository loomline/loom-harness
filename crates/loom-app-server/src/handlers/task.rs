//! Capability-gated handlers for `task/list`, `task/read_output`, `task/stop`,
//! and `task/send_input`.

use std::sync::Arc;

use loom_protocol::error_codes;
use loom_protocol::jsonrpc::{Request, RpcError};
use loom_protocol::methods;
use loom_protocol::tasks::{
    TaskListParams, TaskListResult, TaskReadOutputParams, TaskSendInputParams, TaskSendInputResult,
    TaskStopParams, TaskStopResult,
};
use serde_json::Value;

use super::{parse_params, to_value};
use crate::error::map_loom_error;
use crate::server::ConnectionState;

fn require_non_empty(field: &str, value: &str) -> Result<(), RpcError> {
    if value.trim().is_empty() {
        return Err(RpcError::invalid_params(format!(
            "{field} must not be empty"
        )));
    }
    Ok(())
}

pub(super) async fn task_list(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: TaskListParams = parse_params(request)?;
    require_non_empty("session_id", &params.session_id)?;
    let runtime = super::session::load_or_get(state, &params.session_id).await?;
    let Some(control) = runtime.shared.task_control() else {
        return Err(RpcError::method_not_found(methods::TASK_LIST));
    };
    let tasks = control.list_tasks();
    to_value(TaskListResult { tasks })
}

pub(super) async fn task_read_output(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: TaskReadOutputParams = parse_params(request)?;
    require_non_empty("session_id", &params.session_id)?;
    require_non_empty("task_id", &params.task_id)?;
    let runtime = super::session::load_or_get(state, &params.session_id).await?;
    let Some(control) = runtime.shared.task_control() else {
        return Err(RpcError::method_not_found(methods::TASK_READ_OUTPUT));
    };
    let result = control
        .read_task_output(&params.task_id, params.offset, params.max_bytes)
        .await
        .map_err(|err| map_loom_error(err, error_codes::INTERNAL_ERROR))?;
    to_value(result)
}

pub(super) async fn task_stop(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: TaskStopParams = parse_params(request)?;
    require_non_empty("session_id", &params.session_id)?;
    require_non_empty("task_id", &params.task_id)?;
    if let Some(runtime) = super::session::get_registered(state, &params.session_id).await {
        super::subsession::ensure_mutable(&runtime)?;
    } else {
        super::subsession::ensure_cold_mutable(state, &params.session_id).await?;
    }
    let runtime = super::session::load_or_get(state, &params.session_id).await?;
    super::subsession::ensure_mutable(&runtime)?;
    let Some(control) = runtime.shared.task_control() else {
        return Err(RpcError::method_not_found(methods::TASK_STOP));
    };
    let before_rev = runtime.shared.task_event_rev(&params.task_id);
    let task = control
        .stop_task(&params.task_id, params.reason)
        .await
        .map_err(|err| map_loom_error(err, error_codes::INTERNAL_ERROR))?;
    if let Some(ref descriptor) = task
        && runtime.shared.task_event_rev(&descriptor.id) == before_rev
    {
        runtime.shared.emit_task_updated_sync(descriptor.clone());
    }
    to_value(TaskStopResult { task })
}

pub(super) async fn task_send_input(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: TaskSendInputParams = parse_params(request)?;
    require_non_empty("session_id", &params.session_id)?;
    require_non_empty("task_id", &params.task_id)?;
    if let Some(runtime) = super::session::get_registered(state, &params.session_id).await {
        super::subsession::ensure_mutable(&runtime)?;
    } else {
        super::subsession::ensure_cold_mutable(state, &params.session_id).await?;
    }
    let runtime = super::session::load_or_get(state, &params.session_id).await?;
    super::subsession::ensure_mutable(&runtime)?;
    let Some(control) = runtime.shared.task_control() else {
        return Err(RpcError::method_not_found(methods::TASK_SEND_INPUT));
    };
    let accepted = control
        .send_task_input(&params.task_id, &params.input)
        .map_err(|err| map_loom_error(err, error_codes::INTERNAL_ERROR))?;
    to_value(TaskSendInputResult { accepted })
}
