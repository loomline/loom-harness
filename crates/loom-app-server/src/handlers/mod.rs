mod commands;
mod control;
mod files;
mod session;

use std::sync::Arc;

use loom_core::{ErrorKind, LoomError, MediaKind};
use loom_protocol::error_codes;
use loom_protocol::jsonrpc::{Request, RpcError};
use loom_protocol::methods;
use loom_protocol::params::{
    EXTENSION_API_VERSION, InitializeParams, InitializeResult, PROTOCOL_VERSION,
    ServerCapabilities, ServerInfo, StreamingCapabilities,
};
use loom_protocol::ui_descriptors::UiCapabilitySlot;
use serde::de::DeserializeOwned;
use serde_json::Value;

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
    let ui_capabilities =
        loom_protocol::ui_descriptors::parse_client_ui_capabilities(params.capabilities.as_ref())
            .map_err(|error| RpcError::with_error_info(error_codes::INVALID_REQUEST, error))?;
    state.extension_ui.set_capabilities(ui_capabilities);
    state.mark_initialized();
    let result = InitializeResult {
        server_info: ServerInfo {
            name: state.config.server_name.clone(),
            version: state.config.server_version.clone(),
        },
        protocol_version: PROTOCOL_VERSION,
        api_version: EXTENSION_API_VERSION,
        capabilities: ServerCapabilities {
            attachments: true,
            streaming: StreamingCapabilities {
                text: true,
                thinking: true,
                tool_input: true,
                tool_output: true,
            },
            media: vec![
                MediaKind::Image,
                MediaKind::Audio,
                MediaKind::Video,
                MediaKind::File,
            ],
            steering: vec!["steer".to_string(), "follow_up".to_string()],
            compaction_events: true,
            retry_events: true,
            methods: methods::ALL
                .iter()
                .map(|method| (*method).to_string())
                .collect(),
            durable_journal: state.config.journal_dir.is_some(),
            ui_descriptors: UiCapabilitySlot::ALL
                .iter()
                .map(|slot| slot.as_str().to_string())
                .collect(),
            ui_rich_documents: true,
            ui_resources: true,
        },
        workspace: state.config.workspace.clone(),
    };
    to_value(result)
}

/// Routes a post-handshake request. Handlers that need custom response ordering
/// (prompt, subscribe/resume) send their own response and return.
pub async fn dispatch(state: Arc<ConnectionState>, request: Request) {
    let id = request.id.clone();
    let result = match request.method.as_str() {
        methods::SESSION_CREATE => session::create(&state, &request).await,
        methods::SESSION_LOAD => {
            session::load(&state, &request, id).await;
            return;
        }
        methods::SESSION_SUBSCRIBE => {
            session::subscribe(&state, &request, id, false).await;
            return;
        }
        methods::SESSION_UNSUBSCRIBE => session::unsubscribe(&state, &request).await,
        methods::SESSION_RESUME => {
            session::subscribe(&state, &request, id, true).await;
            return;
        }
        methods::SESSION_PROMPT => {
            session::prompt(&state, &request, id).await;
            return;
        }
        methods::SESSION_CANCEL => session::cancel(&state, &request).await,
        methods::SESSION_COMPACT => session::compact(&state, &request).await,
        methods::MODEL_LIST => control::model_list(&state, &request).await,
        methods::SESSION_LIST => control::session_list(&state, &request).await,
        methods::SESSION_SET_MODEL => control::session_set_model(&state, &request).await,
        methods::SESSION_SET_PERMISSION_MODE => {
            control::session_set_permission_mode(&state, &request).await
        }
        methods::SESSION_SET_THINKING => control::session_set_thinking(&state, &request).await,
        methods::SESSION_FORK => control::session_fork(&state, &request).await,
        methods::SESSION_TREE => control::session_tree(&state, &request).await,
        methods::SESSION_HISTORY => control::session_history(&state, &request).await,
        methods::SESSION_SWITCH_LEAF => control::session_switch_leaf(&state, &request).await,
        methods::SESSION_PLAN => control::session_plan(&state, &request).await,
        methods::SESSION_SET_NAME => control::session_set_name(&state, &request).await,
        methods::SESSION_DELETE => control::session_delete(&state, &request).await,
        methods::INTERACTION_RESOLVE => session::resolve_interaction(&state, &request).await,
        methods::ATTACHMENT_BEGIN => files::attachment_begin(&state, &request).await,
        methods::ATTACHMENT_CHUNK => files::attachment_chunk(&state, &request).await,
        methods::ATTACHMENT_COMMIT => files::attachment_commit(&state, &request).await,
        methods::ATTACHMENT_ABORT => files::attachment_abort(&state, &request).await,
        methods::ARTIFACT_READ => files::artifact_read(&state, &request).await,
        methods::COMMAND_LIST => commands::command_list(&state, &request).await,
        methods::COMMAND_RUN => commands::command_run(&state, &request).await,
        methods::EXTENSION_LIST => commands::extension_list(&state, &request).await,
        methods::EXTENSION_RELOAD => commands::extension_reload(&state, &request).await,
        methods::EXTENSION_UI_RESOLVE => session::resolve_extension_ui(&state, &request).await,
        methods::FILES_SEARCH => files::file_search(&state, &request).await,
        methods::FILES_SEARCH_CANCEL => files::file_search_cancel(&state, &request).await,
        other => Err(RpcError::method_not_found(other)),
    };
    match result {
        Ok(value) => state.send_result(id, value).await,
        Err(error) => state.send_error(id, error).await,
    }
}
