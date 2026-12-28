mod board;
mod commands;
mod control;
mod files;
mod registry;
mod session;
#[cfg(test)]
mod session_tests;
mod subsession;
mod task;

use std::sync::Arc;

use loom_core::{ErrorKind, LoomError};
use loom_protocol::error_codes;
use loom_protocol::jsonrpc::{Request, RpcError};
use loom_protocol::params::{
    InitializeParams, InitializeResult, PROTOCOL_VERSION, ServerCapabilities, ServerInfo,
    StreamingCapabilities,
};
use loom_protocol::ui_descriptors::UiCapabilitySlot;
use serde::de::DeserializeOwned;
use serde_json::Value;

pub(crate) use registry::build_registry;
pub use registry::{MethodHandler, MethodOutcome};

use crate::server::ConnectionState;

pub(super) fn parse_params<T: DeserializeOwned>(request: &Request) -> Result<T, RpcError> {
    let value = request.params.clone().unwrap_or(Value::Null);
    serde_json::from_value(value)
        .map_err(|error| RpcError::invalid_params(format!("invalid params: {error}")))
}

pub(super) fn parse_params_or_default<T: DeserializeOwned + Default>(
    request: &Request,
) -> Result<T, RpcError> {
    match &request.params {
        None => Ok(T::default()),
        Some(value) => serde_json::from_value(value.clone())
            .map_err(|error| RpcError::invalid_params(format!("invalid params: {error}"))),
    }
}

pub(super) fn to_value<T: serde::Serialize>(value: T) -> Result<Value, RpcError> {
    serde_json::to_value(value)
        .map_err(|error| RpcError::internal_error(format!("failed to serialize result: {error}")))
}

/// Handles the `initialize` handshake: must be the first request, only once,
/// and with a supported protocol version.
pub async fn initialize(state: &ConnectionState, request: &Request) -> Result<Value, RpcError> {
    if state.is_initialized() {
        return Err(RpcError::invalid_state("already initialized"));
    }
    let params: InitializeParams = parse_params(request)?;
    if params.protocol_version != PROTOCOL_VERSION {
        let error = LoomError::new(
            ErrorKind::InvalidRequest,
            format!(
                "unsupported protocol_version {}; supported: [{PROTOCOL_VERSION}]",
                params.protocol_version
            ),
        )
        .with_details(serde_json::json!({
            "supported_protocol_versions": [PROTOCOL_VERSION]
        }));
        return Err(RpcError::with_error_info(
            error_codes::INVALID_REQUEST,
            error,
        ));
    }
    let caps = &state.config.capabilities;
    let ui_capabilities =
        loom_protocol::ui_descriptors::parse_client_ui_capabilities(params.capabilities.as_ref())
            .map_err(|error| RpcError::with_error_info(error_codes::INVALID_REQUEST, error))?;
    let ui_capabilities = if caps.extension_ui_enabled() {
        ui_capabilities.intersect(
            caps.ui_descriptors,
            caps.ui_rich_documents,
            caps.ui_resources,
        )
    } else {
        loom_protocol::ui_descriptors::ClientUiCapabilities::none()
    };
    state.extension_ui.set_capabilities(ui_capabilities);
    state.mark_initialized();
    let capabilities = &state.config.capabilities;
    let steering = if capabilities.steering {
        vec!["steer".to_string(), "follow_up".to_string()]
    } else {
        Vec::new()
    };
    let ui_descriptors = if capabilities.ui_descriptors {
        UiCapabilitySlot::ALL
            .iter()
            .map(|slot| slot.as_str().to_string())
            .collect()
    } else {
        Vec::new()
    };
    let result = InitializeResult {
        server_info: ServerInfo {
            name: state.config.server_name.clone(),
            version: state.config.server_version.clone(),
        },
        protocol_version: PROTOCOL_VERSION,
        api_version: if capabilities.extensions {
            capabilities.api_version
        } else {
            0
        },
        capabilities: ServerCapabilities {
            attachments: capabilities.attachments,
            streaming: StreamingCapabilities {
                text: capabilities.streaming,
                thinking: capabilities.streaming,
                tool_input: capabilities.streaming,
                tool_output: capabilities.streaming,
            },
            media: capabilities.media.clone(),
            steering,
            compaction_events: capabilities.compaction_events,
            retry_events: capabilities.retry_events,
            methods: state.advertised_methods(),
            durable_journal: capabilities.durable_journal && state.config.journal_dir.is_some(),
            ui_descriptors,
            ui_rich_documents: capabilities.ui_descriptors && capabilities.ui_rich_documents,
            ui_resources: capabilities.ui_descriptors && capabilities.ui_resources,
            permission_modes: capabilities.permission_modes.clone(),
            permission_mode_descriptors: capabilities.permission_mode_descriptors.clone(),
            approval_recorder: capabilities.approval_recorder,
            input_queue: capabilities.input_queue,
            tasks: capabilities.tasks,
        },
        workspace: state.config.workspace.clone(),
    };
    to_value(result)
}

/// Routes a request through the connection's method registry. Handlers that
/// need custom response ordering send their own response and return
/// [`MethodOutcome::Responded`].
pub async fn dispatch(state: Arc<ConnectionState>, request: Request) {
    let id = request.id.clone();
    let method = request.method.clone();
    if !state.supports_method(&method) {
        state
            .send_error(id, RpcError::method_not_found(&method))
            .await;
        return;
    }
    let Some(handler) = state.method_handler(&method) else {
        if method.starts_with("ext/") {
            match registry::dispatch_extension_rpc(&state, &request).await {
                Ok(value) => state.send_result(id, value).await,
                Err(error) => state.send_error(id, error).await,
            }
            return;
        }
        state
            .send_error(id, RpcError::method_not_found(&method))
            .await;
        return;
    };
    match handler.call(state.clone(), request).await {
        Ok(MethodOutcome::Result(value)) => state.send_result(id, value).await,
        Ok(MethodOutcome::Responded) => {}
        Err(error) => state.send_error(id, error).await,
    }
}
