use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use loom_core::{ErrorKind, LoomError};
use loom_protocol::error_codes;
use loom_protocol::jsonrpc::{Request, RpcError};
use loom_protocol::methods;
use serde_json::Value;

use crate::error::map_loom_error;
use crate::facets::REASON_METHOD_NOT_FOUND;
use crate::server::ConnectionState;

fn is_namespaced_extension_rpc(method: &str) -> bool {
    let Some(rest) = method.strip_prefix("ext/") else {
        return false;
    };
    let Some((ext_id, rpc_method)) = rest.split_once('/') else {
        return false;
    };
    !ext_id.is_empty() && !rpc_method.is_empty()
}

fn map_extension_rpc_error(error: LoomError) -> RpcError {
    if error.kind == ErrorKind::NotFound
        && error
            .details
            .as_ref()
            .and_then(|details| details.get("reason"))
            .and_then(Value::as_str)
            == Some(REASON_METHOD_NOT_FOUND)
    {
        return RpcError::with_error_info(error_codes::METHOD_NOT_FOUND, error);
    }
    map_loom_error(error, error_codes::INTERNAL_ERROR)
}

/// Dispatches an unmatched `ext/<id>/<method>` request to the target
/// session's backend when extensions are enabled; fails closed otherwise.
pub(super) async fn dispatch_extension_rpc(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    if !state.config.capabilities.extensions || !is_namespaced_extension_rpc(&request.method) {
        return Err(RpcError::method_not_found(&request.method));
    }
    let params = request.params.clone().unwrap_or(Value::Null);
    let session_id = params
        .get("session_id")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(str::to_string)
        .ok_or_else(|| RpcError::invalid_params("session_id is required for extension RPC"))?;
    if let Some(authorizer) = &state.config.action_authorizer {
        let origin = request
            .method
            .strip_prefix("ext/")
            .and_then(|rest| rest.split_once('/').map(|(ext_id, _)| ext_id.to_string()));
        let action = crate::authorizer::PrivilegedAction::custom_rpc(
            &session_id,
            &request.method,
            &params,
            origin,
        );
        authorizer
            .authorize(&action)
            .map_err(map_extension_rpc_error)?;
    }
    let runtime = super::session::load_or_get(state, &session_id).await?;
    let mut backend = runtime.backend.lock().await;
    let result = match backend.extension_facet_mut() {
        Some(facet) => facet.call_extension_rpc(&request.method, params).await,
        None => Err(crate::facets::method_not_found_error(&request.method)),
    };
    result.map_err(map_extension_rpc_error)
}

/// Result of a registered method handler. `Result` is sent as the request's
/// JSON-RPC result; `Responded` is for streaming handlers that already sent
/// their own response (and possibly notifications) out of order.
#[derive(Debug, Clone, PartialEq)]
pub enum MethodOutcome {
    Result(Value),
    Responded,
}

type MethodFuture = Pin<Box<dyn Future<Output = Result<MethodOutcome, RpcError>> + Send>>;

/// A JSON-RPC method handler registered with the app-server. Built-in protocol
/// methods and host-provided custom methods use the same registry.
pub struct MethodHandler {
    call: Arc<dyn Fn(Arc<ConnectionState>, Request) -> MethodFuture + Send + Sync>,
}

impl MethodHandler {
    pub fn new<F, Fut>(handler: F) -> Self
    where
        F: Fn(Arc<ConnectionState>, Request) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<MethodOutcome, RpcError>> + Send + 'static,
    {
        Self {
            call: Arc::new(move |state, request| Box::pin(handler(state, request))),
        }
    }

    pub(crate) fn call(&self, state: Arc<ConnectionState>, request: Request) -> MethodFuture {
        (self.call)(state, request)
    }
}

impl std::fmt::Debug for MethodHandler {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MethodHandler")
            .finish_non_exhaustive()
    }
}

/// Builds the connection method registry: built-ins first, then host
/// registrations so a custom handler can replace a built-in with the same name.
pub(crate) fn build_registry(
    custom: &HashMap<String, Arc<MethodHandler>>,
) -> HashMap<String, Arc<MethodHandler>> {
    let mut registry = builtin_registry();
    for (name, handler) in custom {
        registry.insert(name.clone(), handler.clone());
    }
    registry
}

fn register<F, Fut>(registry: &mut HashMap<String, Arc<MethodHandler>>, name: &str, handler: F)
where
    F: Fn(Arc<ConnectionState>, Request) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<MethodOutcome, RpcError>> + Send + 'static,
{
    registry.insert(name.to_string(), Arc::new(MethodHandler::new(handler)));
}

fn builtin_registry() -> HashMap<String, Arc<MethodHandler>> {
    let mut registry = HashMap::new();

    register(
        &mut registry,
        methods::INITIALIZE,
        |state, request| async move {
            super::initialize(&state, &request)
                .await
                .map(MethodOutcome::Result)
        },
    );
    register(
        &mut registry,
        methods::SESSION_CREATE,
        |state, request| async move {
            super::session::create(&state, &request)
                .await
                .map(MethodOutcome::Result)
        },
    );
    register(
        &mut registry,
        methods::SESSION_LOAD,
        |state, request| async move {
            let id = request.id.clone();
            super::session::load(&state, &request, id).await;
            Ok(MethodOutcome::Responded)
        },
    );
    register(
        &mut registry,
        methods::SESSION_READ,
        |state, request| async move {
            super::session::read(&state, &request)
                .await
                .map(MethodOutcome::Result)
        },
    );
    register(
        &mut registry,
        methods::SESSION_SUBSCRIBE,
        |state, request| async move {
            let id = request.id.clone();
            super::session::subscribe(&state, &request, id, false).await;
            Ok(MethodOutcome::Responded)
        },
    );
    register(
        &mut registry,
        methods::SESSION_UNSUBSCRIBE,
        |state, request| async move {
            super::session::unsubscribe(&state, &request)
                .await
                .map(MethodOutcome::Result)
        },
    );
    register(
        &mut registry,
        methods::SESSION_RESUME,
        |state, request| async move {
            let id = request.id.clone();
            super::session::subscribe(&state, &request, id, true).await;
            Ok(MethodOutcome::Responded)
        },
    );
    register(
        &mut registry,
        methods::SESSION_CONTINUE,
        |state, request| async move {
            super::session::continue_work(&state, &request)
                .await
                .map(MethodOutcome::Result)
        },
    );
    register(
        &mut registry,
        methods::SESSION_PROMPT,
        |state, request| async move {
            let id = request.id.clone();
            super::session::prompt(&state, &request, id).await;
            Ok(MethodOutcome::Responded)
        },
    );
    register(
        &mut registry,
        methods::SESSION_DEQUEUE_INPUT,
        |state, request| async move {
            super::session::dequeue_input(&state, &request)
                .await
                .map(MethodOutcome::Result)
        },
    );
    register(
        &mut registry,
        methods::SESSION_CANCEL,
        |state, request| async move {
            super::session::cancel(&state, &request)
                .await
                .map(MethodOutcome::Result)
        },
    );
    register(
        &mut registry,
        methods::SESSION_COMPACT,
        |state, request| async move {
            super::session::compact(&state, &request)
                .await
                .map(MethodOutcome::Result)
        },
    );
    register(
        &mut registry,
        methods::MODEL_LIST,
        |state, request| async move {
            super::control::model_list(&state, &request)
                .await
                .map(MethodOutcome::Result)
        },
    );
    register(
        &mut registry,
        methods::SESSION_LIST,
        |state, request| async move {
            super::control::session_list(&state, &request)
                .await
                .map(MethodOutcome::Result)
        },
    );
    register(
        &mut registry,
        methods::SESSION_SET_MODEL,
        |state, request| async move {
            super::control::session_set_model(&state, &request)
                .await
                .map(MethodOutcome::Result)
        },
    );
    register(
        &mut registry,
        methods::SESSION_SET_PERMISSION_MODE,
        |state, request| async move {
            super::control::session_set_permission_mode(&state, &request)
                .await
                .map(MethodOutcome::Result)
        },
    );
    register(
        &mut registry,
        methods::SESSION_SET_THINKING,
        |state, request| async move {
            super::control::session_set_thinking(&state, &request)
                .await
                .map(MethodOutcome::Result)
        },
    );
    register(
        &mut registry,
        methods::SESSION_FORK,
        |state, request| async move {
            super::control::session_fork(&state, &request)
                .await
                .map(MethodOutcome::Result)
        },
    );
    register(
        &mut registry,
        methods::SESSION_TREE,
        |state, request| async move {
            super::control::session_tree(&state, &request)
                .await
                .map(MethodOutcome::Result)
        },
    );
    register(
        &mut registry,
        methods::SESSION_HISTORY,
        |state, request| async move {
            super::control::session_history(&state, &request)
                .await
                .map(MethodOutcome::Result)
        },
    );
    register(
        &mut registry,
        methods::SESSION_SWITCH_LEAF,
        |state, request| async move {
            super::control::session_switch_leaf(&state, &request)
                .await
                .map(MethodOutcome::Result)
        },
    );
    register(
        &mut registry,
        methods::SESSION_SET_NAME,
        |state, request| async move {
            super::control::session_set_name(&state, &request)
                .await
                .map(MethodOutcome::Result)
        },
    );
    register(
        &mut registry,
        methods::SESSION_SET_LABEL,
        |state, request| async move {
            super::control::session_set_label(&state, &request)
                .await
                .map(MethodOutcome::Result)
        },
    );
    register(
        &mut registry,
        methods::SESSION_DELETE,
        |state, request| async move {
            super::control::session_delete(&state, &request)
                .await
                .map(MethodOutcome::Result)
        },
    );
    register(
        &mut registry,
        methods::INTERACTION_RESOLVE,
        |state, request| async move {
            super::session::resolve_interaction(&state, &request)
                .await
                .map(MethodOutcome::Result)
        },
    );
    register(
        &mut registry,
        methods::ATTACHMENT_BEGIN,
        |state, request| async move {
            super::files::attachment_begin(&state, &request)
                .await
                .map(MethodOutcome::Result)
        },
    );
    register(
        &mut registry,
        methods::ATTACHMENT_CHUNK,
        |state, request| async move {
            super::files::attachment_chunk(&state, &request)
                .await
                .map(MethodOutcome::Result)
        },
    );
    register(
        &mut registry,
        methods::ATTACHMENT_COMMIT,
        |state, request| async move {
            super::files::attachment_commit(&state, &request)
                .await
                .map(MethodOutcome::Result)
        },
    );
    register(
        &mut registry,
        methods::ATTACHMENT_ABORT,
        |state, request| async move {
            super::files::attachment_abort(&state, &request)
                .await
                .map(MethodOutcome::Result)
        },
    );
    register(
        &mut registry,
        methods::ARTIFACT_READ,
        |state, request| async move {
            super::files::artifact_read(&state, &request)
                .await
                .map(MethodOutcome::Result)
        },
    );
    register(
        &mut registry,
        methods::COMMAND_LIST,
        |state, request| async move {
            super::commands::command_list(&state, &request)
                .await
                .map(MethodOutcome::Result)
        },
    );
    register(
        &mut registry,
        methods::COMMAND_RUN,
        |state, request| async move {
            super::commands::command_run(&state, &request)
                .await
                .map(MethodOutcome::Result)
        },
    );
    register(
        &mut registry,
        methods::COMMAND_COMPLETE,
        |state, request| async move {
            super::commands::command_complete(&state, &request)
                .await
                .map(MethodOutcome::Result)
        },
    );
    register(
        &mut registry,
        methods::RESOURCE_RELOAD,
        |state, request| async move {
            super::commands::resource_reload(&state, &request)
                .await
                .map(MethodOutcome::Result)
        },
    );
    register(
        &mut registry,
        methods::EXTENSION_LIST,
        |state, request| async move {
            super::commands::extension_list(&state, &request)
                .await
                .map(MethodOutcome::Result)
        },
    );
    register(
        &mut registry,
        methods::EXTENSION_RELOAD,
        |state, request| async move {
            super::commands::extension_reload(&state, &request)
                .await
                .map(MethodOutcome::Result)
        },
    );
    register(
        &mut registry,
        methods::EXTENSION_UI_RESOLVE,
        |state, request| async move {
            super::session::resolve_extension_ui(&state, &request)
                .await
                .map(MethodOutcome::Result)
        },
    );
    register(
        &mut registry,
        methods::EXTENSION_UI_RESOURCE_MESSAGE,
        |state, request| async move {
            super::session::resource_message_extension_ui(&state, &request)
                .await
                .map(MethodOutcome::Result)
        },
    );
    register(
        &mut registry,
        methods::FILES_SEARCH,
        |state, request| async move {
            super::files::file_search(&state, &request)
                .await
                .map(MethodOutcome::Result)
        },
    );
    register(
        &mut registry,
        methods::FILES_SEARCH_CANCEL,
        |state, request| async move {
            super::files::file_search_cancel(&state, &request)
                .await
                .map(MethodOutcome::Result)
        },
    );
    register(
        &mut registry,
        methods::TRIGGER_LIST,
        |state, request| async move {
            super::subsession::trigger_list(&state, &request)
                .await
                .map(MethodOutcome::Result)
        },
    );
    register(
        &mut registry,
        methods::BOARD_LIST,
        |state, request| async move {
            super::board::board_list(&state, &request)
                .await
                .map(MethodOutcome::Result)
        },
    );
    register(
        &mut registry,
        methods::BOARD_READ,
        |state, request| async move {
            super::board::board_read(&state, &request)
                .await
                .map(MethodOutcome::Result)
        },
    );
    register(
        &mut registry,
        methods::BOARD_POST,
        |state, request| async move {
            super::board::board_post(&state, &request)
                .await
                .map(MethodOutcome::Result)
        },
    );
    register(
        &mut registry,
        methods::BOARD_MARK_READ,
        |state, request| async move {
            super::board::board_mark_read(&state, &request)
                .await
                .map(MethodOutcome::Result)
        },
    );
    register(
        &mut registry,
        methods::ARTIFACT_LIST,
        |state, request| async move {
            super::board::artifact_list(&state, &request)
                .await
                .map(MethodOutcome::Result)
        },
    );
    register(
        &mut registry,
        methods::TASK_LIST,
        |state, request| async move {
            super::task::task_list(&state, &request)
                .await
                .map(MethodOutcome::Result)
        },
    );
    register(
        &mut registry,
        methods::TASK_READ_OUTPUT,
        |state, request| async move {
            super::task::task_read_output(&state, &request)
                .await
                .map(MethodOutcome::Result)
        },
    );
    register(
        &mut registry,
        methods::TASK_STOP,
        |state, request| async move {
            super::task::task_stop(&state, &request)
                .await
                .map(MethodOutcome::Result)
        },
    );
    register(
        &mut registry,
        methods::TASK_SEND_INPUT,
        |state, request| async move {
            super::task::task_send_input(&state, &request)
                .await
                .map(MethodOutcome::Result)
        },
    );

    registry
}
