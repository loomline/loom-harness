use std::sync::Arc;

use loom_core::LoomError;
use loom_protocol::SessionEvent;
use loom_protocol::error_codes;
use loom_protocol::jsonrpc::{Request, RpcError};
use loom_protocol::methods;
use loom_protocol::params::{
    CommandCompleteParams, CommandListParams, CommandRunParams, ExtensionListParams,
    ExtensionReloadParams, ResourceReloadParams,
};
use loom_protocol::results::{
    CommandCompleteResult, CommandInfo, CommandListResult, CommandRunResult, ExtensionListResult,
    ExtensionReloadResult,
};
use serde_json::Value;

use super::control::ensure_idle;
use super::session::load_or_get;
use super::subsession::{ensure_mutable, ensure_mutable_locked};
use super::{parse_params, to_value};
use crate::backend::SessionBackend;
use crate::error::map_loom_error;
use crate::facets::unsupported_facet_error;
use crate::runtime::{
    apply_context_info, drain_extension_and_ui_updates, emit_diagnostics_if_changed_locked,
    emit_extension_content_updates_locked, emit_extension_state_updates_locked,
    emit_themes_if_changed_locked, emit_ui_descriptor_updates_locked, emit_ui_resources_locked,
    latest_session_name, merge_runtime_info_identity,
};
use crate::server::ConnectionState;

fn map_backend_error(error: LoomError) -> RpcError {
    map_loom_error(error, error_codes::INTERNAL_ERROR)
}

async fn backend_list_commands(
    backend: &mut dyn SessionBackend,
    session_id: &str,
) -> Result<Vec<CommandInfo>, LoomError> {
    match backend.command_facet_mut() {
        Some(facet) => facet.list_commands(session_id).await,
        None => Ok(Vec::new()),
    }
}

async fn backend_run_command(
    backend: &mut dyn SessionBackend,
    session_id: &str,
    name: &str,
    arguments: &str,
    cancel: loom_core::CancellationToken,
) -> Result<CommandRunResult, LoomError> {
    match backend.command_facet_mut() {
        Some(facet) => {
            facet
                .run_command_cancellable(session_id, name, arguments, cancel)
                .await
        }
        None => Err(unsupported_facet_error(
            "command",
            "backend does not support commands",
        )),
    }
}

fn backend_try_reload_extensions(backend: &mut dyn SessionBackend) -> Result<bool, LoomError> {
    match backend.extension_facet_mut() {
        Some(facet) => facet.try_reload_extensions(),
        None => Err(unsupported_facet_error(
            "extension",
            "backend does not support extensions",
        )),
    }
}

async fn backend_list_extensions(
    backend: &mut dyn SessionBackend,
    session_id: &str,
) -> Result<(u64, Vec<loom_protocol::results::ExtensionInfo>), LoomError> {
    match backend.extension_facet_mut() {
        Some(facet) => facet.list_extensions(session_id).await,
        None => Ok((0, Vec::new())),
    }
}

fn backend_take_commands_changed(backend: &mut dyn SessionBackend) -> bool {
    backend
        .command_facet_mut()
        .is_some_and(|facet| facet.take_commands_changed())
}

pub(super) async fn command_list(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: CommandListParams = parse_params(request)?;
    let runtime = load_or_get(state, &params.session_id).await?;
    let session_id = runtime.shared.session_id.clone();
    let (result, diagnostics) = if let Ok(mut backend) = runtime.backend.try_lock() {
        let result = backend_list_commands(backend.as_mut(), &session_id).await;
        let diagnostics = backend.resource_diagnostics();
        drop(backend);
        if let Ok(ref commands) = result {
            let mut runtime_state = runtime.shared.state.lock().await;
            runtime_state.commands = Some(commands.clone());
            runtime_state.resource_diagnostics = Some(diagnostics.clone());
        }
        (result, diagnostics)
    } else {
        let (cached_commands, cached_diagnostics) = {
            let runtime_state = runtime.shared.state.lock().await;
            (
                runtime_state.commands.clone(),
                runtime_state.resource_diagnostics.clone(),
            )
        };
        match cached_commands {
            Some(commands) => (Ok(commands), cached_diagnostics.unwrap_or_default()),
            None => {
                let mut backend = runtime.backend.lock().await;
                let result = backend_list_commands(backend.as_mut(), &session_id).await;
                let diagnostics = backend.resource_diagnostics();
                drop(backend);
                if let Ok(ref commands) = result {
                    let mut runtime_state = runtime.shared.state.lock().await;
                    runtime_state.commands = Some(commands.clone());
                    runtime_state.resource_diagnostics = Some(diagnostics.clone());
                }
                (result, diagnostics)
            }
        }
    };
    let commands = result.map_err(map_backend_error)?;
    to_value(CommandListResult {
        commands,
        diagnostics,
    })
}

const DEFAULT_COMMAND_COMPLETE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);
const MAX_COMMAND_COMPLETE_ITEMS: usize = 50;
const MAX_COMMAND_COMPLETE_TEXT_BYTES: usize = 256;

fn clamp_utf8(text: &str, max_bytes: usize) -> (String, bool) {
    if text.len() <= max_bytes {
        return (text.to_string(), false);
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    (text[..end].to_string(), true)
}

fn clamp_complete_result(mut result: CommandCompleteResult, limit: usize) -> CommandCompleteResult {
    let cap = limit.min(MAX_COMMAND_COMPLETE_ITEMS);
    if result.items.len() > cap {
        result.items.truncate(cap);
        result.truncated = true;
    }
    for item in &mut result.items {
        let (id, t1) = clamp_utf8(&item.id, MAX_COMMAND_COMPLETE_TEXT_BYTES);
        let (label, t2) = clamp_utf8(&item.label, MAX_COMMAND_COMPLETE_TEXT_BYTES);
        let (insert_text, t3) = clamp_utf8(&item.insert_text, MAX_COMMAND_COMPLETE_TEXT_BYTES);
        let (description, t4) = clamp_utf8(&item.description, MAX_COMMAND_COMPLETE_TEXT_BYTES);
        let disambiguator = item.disambiguator.as_deref().map(|d| {
            let (clamped, t) = clamp_utf8(d, MAX_COMMAND_COMPLETE_TEXT_BYTES);
            if t {
                result.truncated = true;
            }
            clamped
        });
        item.id = id;
        item.label = label;
        item.insert_text = insert_text;
        item.description = description;
        item.disambiguator = disambiguator;
        if t1 || t2 || t3 || t4 {
            result.truncated = true;
        }
    }
    result
}

/// Lock-free command argument completion: queries `runtime.shared.command_completer()`
/// without acquiring `runtime.backend` so typing never stalls behind an active turn.
pub(super) async fn command_complete(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: CommandCompleteParams = parse_params(request)?;
    if params.command.trim().is_empty() {
        return Err(RpcError::invalid_params("command must not be empty"));
    }
    let runtime = load_or_get(state, &params.session_id).await?;
    let Some(completer) = runtime.shared.command_completer() else {
        return to_value(CommandCompleteResult::default());
    };
    let limit = params
        .limit
        .unwrap_or(MAX_COMMAND_COMPLETE_ITEMS)
        .min(MAX_COMMAND_COMPLETE_ITEMS);
    let cancel = loom_core::CancellationToken::new();
    let cancel_for_call = cancel.clone();
    let result = tokio::time::timeout(
        DEFAULT_COMMAND_COMPLETE_TIMEOUT,
        completer.complete(&params.command, &params.prefix, limit, cancel_for_call),
    )
    .await;
    match result {
        Ok(Ok(res)) => to_value(clamp_complete_result(res, limit)),
        Ok(Err(error)) => Err(map_backend_error(error)),
        Err(_) => {
            cancel.cancel();
            Err(map_backend_error(LoomError::new(
                loom_core::ErrorKind::Timeout,
                "command completion timed out",
            )))
        }
    }
}

pub(super) async fn command_run(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: CommandRunParams = parse_params(request)?;
    if params.name.trim().is_empty() {
        return Err(RpcError::invalid_params("name must not be empty"));
    }
    if let Some(authorizer) = &state.config.action_authorizer {
        let action = crate::authorizer::PrivilegedAction::command(
            &params.session_id,
            &params.name,
            &params.arguments,
            "rpc:command/run",
        );
        authorizer.authorize(&action).map_err(map_backend_error)?;
    }
    let runtime = load_or_get(state, &params.session_id).await?;
    ensure_mutable(&runtime)?;
    if runtime.shared.is_deleting() || runtime.shared.is_deleted() {
        return Err(RpcError::session_not_found(&params.session_id));
    }
    if let Some(key) = params.client_request_id.as_deref() {
        let runtime_state = runtime.shared.state.lock().await;
        if let Some(cached) = runtime_state.idempotency.get(methods::COMMAND_RUN, key) {
            return Ok(cached);
        }
    }
    ensure_idle(&runtime, "cannot run a command while a turn is running").await?;
    let session_id = runtime.shared.session_id.clone();
    let mut backend = runtime.backend.lock().await;
    ensure_mutable_locked(&runtime, backend.as_ref())?;
    if runtime.shared.is_deleting() || runtime.shared.is_deleted() {
        return Err(RpcError::session_not_found(&params.session_id));
    }
    ensure_idle(&runtime, "cannot run a command while a turn is running").await?;
    let cancel = state.outbound_close_token().child_token();
    struct CommandCancelGuard {
        shared: Arc<crate::runtime::RuntimeShared>,
        token: loom_core::CancellationToken,
        cleared: bool,
    }
    impl CommandCancelGuard {
        async fn clear(&mut self) {
            if self.cleared {
                return;
            }
            self.cleared = true;
            let mut runtime_state = self.shared.state.lock().await;
            if runtime_state
                .command_cancel
                .as_ref()
                .is_some_and(|existing| existing.same_token(&self.token))
            {
                runtime_state.command_cancel = None;
            }
        }
    }
    impl Drop for CommandCancelGuard {
        fn drop(&mut self) {
            if self.cleared {
                return;
            }
            self.cleared = true;
            if let Ok(mut runtime_state) = self.shared.state.try_lock() {
                if runtime_state
                    .command_cancel
                    .as_ref()
                    .is_some_and(|existing| existing.same_token(&self.token))
                {
                    runtime_state.command_cancel = None;
                }
                return;
            }
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let shared = Arc::clone(&self.shared);
                let token = self.token.clone();
                handle.spawn(async move {
                    let mut runtime_state = shared.state.lock().await;
                    if runtime_state
                        .command_cancel
                        .as_ref()
                        .is_some_and(|existing| existing.same_token(&token))
                    {
                        runtime_state.command_cancel = None;
                    }
                });
            }
        }
    }
    {
        let mut runtime_state = runtime.shared.state.lock().await;
        if runtime.shared.is_deleting() || runtime.shared.is_deleted() {
            return Err(RpcError::session_not_found(&params.session_id));
        }
        runtime_state.command_cancel = Some(cancel.clone());
    }
    let mut cancel_guard = CommandCancelGuard {
        shared: Arc::clone(&runtime.shared),
        token: cancel.clone(),
        cleared: false,
    };
    let run_result = backend_run_command(
        backend.as_mut(),
        &session_id,
        &params.name,
        &params.arguments,
        cancel,
    )
    .await;
    cancel_guard.clear().await;
    let commands_changed = backend_take_commands_changed(backend.as_mut());
    let result = match run_result {
        Ok(result) => result,
        Err(error) => {
            let themes = backend.themes();
            let backend_diagnostics = backend.diagnostics();
            let refreshed = if commands_changed {
                let commands = backend_list_commands(backend.as_mut(), &session_id).await;
                let diagnostics = backend.resource_diagnostics();
                Some((commands, diagnostics))
            } else {
                None
            };
            drop(backend);
            let mut runtime_state = runtime.shared.state.lock().await;
            if let Some((commands, diagnostics)) = refreshed {
                if let Ok(commands) = commands {
                    runtime_state.commands = Some(commands);
                }
                runtime_state.resource_diagnostics = Some(diagnostics);
                if !runtime.shared.is_deleted() && !runtime.shared.is_deleting() {
                    runtime
                        .shared
                        .emit_locked(&mut runtime_state, SessionEvent::CommandsChanged)
                        .await;
                }
            }
            emit_themes_if_changed_locked(&runtime.shared, &mut runtime_state, themes).await;
            emit_diagnostics_if_changed_locked(
                &runtime.shared,
                &mut runtime_state,
                backend_diagnostics,
            )
            .await;
            return Err(map_backend_error(error));
        }
    };
    let commands = backend_list_commands(backend.as_mut(), &session_id).await;
    let diagnostics = backend.resource_diagnostics();
    let themes = backend.themes();
    let backend_diagnostics = backend.diagnostics();
    let context_usage = backend.context_usage();
    let context_window = backend.context_window();
    let mut info = backend.session_info();
    apply_context_info(&mut info, context_window, context_usage);
    let (extension_updates, content_updates, ui_updates) =
        drain_extension_and_ui_updates(backend.as_mut());
    drop(backend);
    let branch_name = runtime
        .shared
        .store
        .load(&session_id)
        .ok()
        .map(|session| latest_session_name(&session));
    let value = to_value(result)?;
    {
        let mut runtime_state = runtime.shared.state.lock().await;
        if let Ok(commands) = commands {
            runtime_state.commands = Some(commands);
        }
        runtime_state.resource_diagnostics = Some(diagnostics);
        emit_extension_state_updates_locked(&runtime.shared, &mut runtime_state, extension_updates)
            .await;
        emit_extension_content_updates_locked(&runtime.shared, &mut runtime_state, content_updates)
            .await;
        emit_ui_descriptor_updates_locked(
            &runtime.shared,
            &mut runtime_state,
            runtime.extension_ui.as_ref(),
            ui_updates,
        )
        .await;
        if !runtime.shared.is_deleted() && !runtime.shared.is_deleting() {
            runtime_state.context_window = context_window;
            merge_runtime_info_identity(&mut runtime_state, &mut info);
            if let Some(name) = branch_name {
                info.name = name;
            }
            runtime
                .shared
                .update_info_locked(&mut runtime_state, info)
                .await;
            if commands_changed {
                runtime
                    .shared
                    .emit_locked(&mut runtime_state, SessionEvent::CommandsChanged)
                    .await;
            }
        }
        emit_themes_if_changed_locked(&runtime.shared, &mut runtime_state, themes).await;
        emit_diagnostics_if_changed_locked(
            &runtime.shared,
            &mut runtime_state,
            backend_diagnostics,
        )
        .await;
        if let Some(key) = params.client_request_id {
            runtime_state
                .idempotency
                .insert(methods::COMMAND_RUN, key, value.clone());
        }
    }
    Ok(value)
}

pub(super) async fn extension_list(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: ExtensionListParams = parse_params(request)?;
    let runtime = load_or_get(state, &params.session_id).await?;
    let session_id = runtime.shared.session_id.clone();
    let result = if let Ok(mut backend) = runtime.backend.try_lock() {
        let result = backend_list_extensions(backend.as_mut(), &session_id).await;
        drop(backend);
        if let Ok(ref extensions) = result {
            runtime.shared.state.lock().await.extensions = Some(extensions.clone());
        }
        result
    } else {
        let cached = runtime.shared.state.lock().await.extensions.clone();
        match cached {
            Some(extensions) => Ok(extensions),
            None => {
                let mut backend = runtime.backend.lock().await;
                let result = backend_list_extensions(backend.as_mut(), &session_id).await;
                drop(backend);
                if let Ok(ref extensions) = result {
                    runtime.shared.state.lock().await.extensions = Some(extensions.clone());
                }
                result
            }
        }
    };
    let (generation, extensions) = result.map_err(map_backend_error)?;
    to_value(ExtensionListResult {
        generation,
        extensions,
    })
}

pub(super) async fn extension_reload(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: ExtensionReloadParams = parse_params(request)?;
    let runtime = load_or_get(state, &params.session_id).await?;
    ensure_mutable(&runtime)?;
    if runtime.shared.is_deleting() || runtime.shared.is_deleted() {
        return Err(RpcError::session_not_found(&params.session_id));
    }
    ensure_idle(&runtime, "cannot reload extensions while a turn is running").await?;
    let session_id = runtime.shared.session_id.clone();
    let mut backend = runtime.backend.lock().await;
    ensure_mutable_locked(&runtime, backend.as_ref())?;
    if runtime.shared.is_deleting() || runtime.shared.is_deleted() {
        return Err(RpcError::session_not_found(&params.session_id));
    }
    ensure_idle(&runtime, "cannot reload extensions while a turn is running").await?;
    let reloaded = backend_try_reload_extensions(backend.as_mut()).map_err(map_backend_error)?;
    let diagnostics = backend.resource_diagnostics();
    let commands = backend_list_commands(backend.as_mut(), &session_id).await;
    let commands_changed = backend_take_commands_changed(backend.as_mut());
    let extensions = backend_list_extensions(backend.as_mut(), &session_id).await;
    let models = backend
        .control_facet()
        .map_or_else(Vec::new, |facet| facet.models());
    let themes = backend.themes();
    let backend_diagnostics = backend.diagnostics();
    let context_usage = backend.context_usage();
    let context_window = backend.context_window();
    let mut info = backend.session_info();
    apply_context_info(&mut info, context_window, context_usage);
    let (extension_updates, content_updates, ui_updates) =
        drain_extension_and_ui_updates(backend.as_mut());
    let mut new_resources = if state.config.capabilities.extension_ui_enabled() {
        backend
            .ui_facet()
            .map_or_else(Vec::new, |facet| facet.ui_resources())
    } else {
        Vec::new()
    };
    drop(backend);
    let branch_name = runtime
        .shared
        .store
        .load(&session_id)
        .ok()
        .map(|session| latest_session_name(&session));
    let had_broker_resources = runtime
        .extension_ui
        .as_ref()
        .is_some_and(|ui| !ui.ui_resources(&session_id).is_empty());
    // Extension generations are immutable; pending UI from the old generation
    // must not survive a reload. Leave active UI prompts open when reload was
    // a no-op (`reloaded == false`).
    if reloaded && let Some(ui) = &runtime.extension_ui {
        ui.close_session(&session_id, "extensions_reloaded").await;
    }
    new_resources.sort_by(|left, right| left.uri.cmp(&right.uri));
    new_resources.dedup_by(|left, right| left.uri == right.uri);
    if loom_protocol::ui_descriptors::validate_ui_resources(&new_resources).is_err() {
        new_resources.clear();
    }
    {
        let mut runtime_state = runtime.shared.state.lock().await;
        if let Ok(commands) = commands {
            runtime_state.commands = Some(commands);
        }
        runtime_state.resource_diagnostics = Some(diagnostics.clone());
        if let Ok(extensions) = extensions {
            runtime_state.extensions = Some(extensions);
        }
        runtime_state.models = Some(models);
        if !runtime.shared.is_deleted() && !runtime.shared.is_deleting() {
            runtime_state.context_window = context_window;
            merge_runtime_info_identity(&mut runtime_state, &mut info);
            if let Some(name) = branch_name {
                info.name = name;
            }
            runtime
                .shared
                .update_info_locked(&mut runtime_state, info)
                .await;
        }
        emit_extension_state_updates_locked(&runtime.shared, &mut runtime_state, extension_updates)
            .await;
        emit_extension_content_updates_locked(&runtime.shared, &mut runtime_state, content_updates)
            .await;
        emit_ui_descriptor_updates_locked(
            &runtime.shared,
            &mut runtime_state,
            runtime.extension_ui.as_ref(),
            ui_updates,
        )
        .await;
        if runtime_state.ui_resources != new_resources || had_broker_resources {
            runtime_state.ui_resources = new_resources;
            emit_ui_resources_locked(
                &runtime.shared,
                &mut runtime_state,
                runtime.extension_ui.as_ref(),
            )
            .await;
        }
        if commands_changed && !runtime.shared.is_deleted() && !runtime.shared.is_deleting() {
            runtime
                .shared
                .emit_locked(&mut runtime_state, SessionEvent::CommandsChanged)
                .await;
        }
        emit_themes_if_changed_locked(&runtime.shared, &mut runtime_state, themes).await;
        emit_diagnostics_if_changed_locked(
            &runtime.shared,
            &mut runtime_state,
            backend_diagnostics,
        )
        .await;
    }
    to_value(ExtensionReloadResult {
        reloaded,
        diagnostics,
    })
}

pub(super) async fn resource_reload(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: ResourceReloadParams = parse_params(request)?;
    let runtime = load_or_get(state, &params.session_id).await?;
    ensure_mutable(&runtime)?;
    if runtime.shared.is_deleting() || runtime.shared.is_deleted() {
        return Err(RpcError::session_not_found(&params.session_id));
    }
    ensure_idle(&runtime, "cannot reload resources while a turn is running").await?;
    let session_id = runtime.shared.session_id.clone();
    let mut backend = runtime.backend.lock().await;
    ensure_mutable_locked(&runtime, backend.as_ref())?;
    if runtime.shared.is_deleting() || runtime.shared.is_deleted() {
        return Err(RpcError::session_not_found(&params.session_id));
    }
    ensure_idle(&runtime, "cannot reload resources while a turn is running").await?;
    if !backend.is_session_idle() {
        return Err(RpcError::invalid_state(
            "cannot reload resources while session is busy",
        ));
    }
    let result = backend
        .reload_resources(&session_id)
        .await
        .map_err(map_backend_error)?;
    let diagnostics = backend.resource_diagnostics();
    let commands = backend_list_commands(backend.as_mut(), &session_id).await;
    let backend_commands_changed = backend_take_commands_changed(backend.as_mut());
    let commands_changed = result.commands_changed || backend_commands_changed;
    let themes = backend.themes();
    let backend_diagnostics = backend.diagnostics();
    let context_usage = backend.context_usage();
    let context_window = backend.context_window();
    let mut info = backend.session_info();
    apply_context_info(&mut info, context_window, context_usage);
    drop(backend);
    let branch_name = runtime
        .shared
        .store
        .load(&session_id)
        .ok()
        .map(|session| latest_session_name(&session));
    {
        let mut runtime_state = runtime.shared.state.lock().await;
        if let Ok(commands) = commands {
            runtime_state.commands = Some(commands);
        }
        runtime_state.resource_diagnostics = Some(diagnostics);
        if !runtime.shared.is_deleted() && !runtime.shared.is_deleting() {
            runtime_state.context_window = context_window;
            merge_runtime_info_identity(&mut runtime_state, &mut info);
            if let Some(name) = branch_name {
                info.name = name;
            }
            runtime
                .shared
                .update_info_locked(&mut runtime_state, info)
                .await;
            if commands_changed {
                runtime
                    .shared
                    .emit_locked(&mut runtime_state, SessionEvent::CommandsChanged)
                    .await;
            }
            emit_themes_if_changed_locked(&runtime.shared, &mut runtime_state, themes).await;
            emit_diagnostics_if_changed_locked(
                &runtime.shared,
                &mut runtime_state,
                backend_diagnostics,
            )
            .await;
        }
    }
    to_value(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use loom_artifacts::FileBlobStore;
    use loom_core::{AgentEndReason, AgentEvent, AgentInput, CancellationToken, PermissionBroker};
    use loom_protocol::results::ResourceReloadResult;
    use loom_session::{FileSessionStore, SessionStore};
    use serde_json::json;
    use std::sync::Mutex as StdMutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Mutex as AsyncMutex;

    use crate::backend::{BackendRequest, SteerSink};
    use crate::facets::{CommandFacet, ExtensionFacet};
    use crate::runtime::{RuntimeShared, SessionRuntime};
    use crate::server::ServerConfig;

    struct NullSteer;
    impl SteerSink for NullSteer {
        fn steer(&self, _input: AgentInput) -> bool {
            true
        }
    }

    struct GuardTestBackend {
        session_id: String,
        store: Arc<dyn SessionStore>,
        command_calls: Arc<AtomicUsize>,
        ext_reload_calls: Arc<AtomicUsize>,
        res_reload_calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl CommandFacet for GuardTestBackend {
        async fn run_command(
            &mut self,
            _session_id: &str,
            _name: &str,
            _arguments: &str,
        ) -> Result<CommandRunResult, LoomError> {
            self.command_calls.fetch_add(1, Ordering::SeqCst);
            Ok(CommandRunResult::display(""))
        }
    }

    #[async_trait]
    impl ExtensionFacet for GuardTestBackend {
        fn try_reload_extensions(&mut self) -> Result<bool, LoomError> {
            self.ext_reload_calls.fetch_add(1, Ordering::SeqCst);
            Ok(true)
        }
    }

    #[async_trait]
    impl SessionBackend for GuardTestBackend {
        fn session_id(&self) -> String {
            self.session_id.clone()
        }
        fn model(&self) -> Option<String> {
            None
        }
        fn store(&self) -> Arc<dyn SessionStore> {
            self.store.clone()
        }
        fn set_permission_broker(&mut self, _broker: Option<Arc<dyn PermissionBroker>>) {}
        fn steering_handle(&self) -> Box<dyn SteerSink> {
            Box::new(NullSteer)
        }
        fn command_facet(&self) -> Option<&dyn CommandFacet> {
            Some(self)
        }
        fn command_facet_mut(&mut self) -> Option<&mut dyn CommandFacet> {
            Some(self)
        }
        fn extension_facet(&self) -> Option<&dyn ExtensionFacet> {
            Some(self)
        }
        fn extension_facet_mut(&mut self) -> Option<&mut dyn ExtensionFacet> {
            Some(self)
        }
        async fn reload_resources(
            &mut self,
            _session_id: &str,
        ) -> Result<ResourceReloadResult, LoomError> {
            self.res_reload_calls.fetch_add(1, Ordering::SeqCst);
            Ok(ResourceReloadResult {
                added: Vec::new(),
                updated: Vec::new(),
                removed: Vec::new(),
                invalid: Vec::new(),
                generation: 1,
                diagnostics: Vec::new(),
                model_index_changed: false,
                commands_changed: false,
            })
        }
        async fn run_turn(
            &mut self,
            _input: AgentInput,
            _cancel: CancellationToken,
            _on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
        ) -> Result<AgentEndReason, LoomError> {
            Ok(AgentEndReason::Completed)
        }
        async fn compact(&mut self, _cancel: CancellationToken) -> Result<bool, LoomError> {
            Ok(false)
        }
    }

    async fn setup_guard_state() -> (
        tempfile::TempDir,
        Arc<ConnectionState>,
        Arc<SessionRuntime>,
        Arc<AtomicUsize>,
        Arc<AtomicUsize>,
        Arc<AtomicUsize>,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
        let session_id = store.create().unwrap().id;
        let (outbound, _rx) = tokio::sync::mpsc::channel(8);
        let config = ServerConfig::new(Arc::new(FileBlobStore::for_dir(dir.path().join("blobs"))))
            .with_store(store.clone());
        let factory: crate::backend::BackendFactory = Arc::new(|_req: BackendRequest| {
            Err(LoomError::new(loom_core::ErrorKind::Internal, "unused"))
        });
        let state = Arc::new(ConnectionState::new(config, factory, outbound.clone()));
        let command_calls = Arc::new(AtomicUsize::new(0));
        let ext_reload_calls = Arc::new(AtomicUsize::new(0));
        let res_reload_calls = Arc::new(AtomicUsize::new(0));
        let runtime = Arc::new(SessionRuntime {
            shared: Arc::new(RuntimeShared::new(
                session_id.clone(),
                store.clone(),
                outbound,
                8,
            )),
            backend: AsyncMutex::new(Box::new(GuardTestBackend {
                session_id: session_id.clone(),
                store,
                command_calls: command_calls.clone(),
                ext_reload_calls: ext_reload_calls.clone(),
                res_reload_calls: res_reload_calls.clone(),
            })),
            extension_ui: None,
            extensions_enabled: true,
            background_tasks: StdMutex::new(Vec::new()),
        });
        state
            .ownership
            .insert(session_id.clone(), runtime.clone())
            .await;
        (
            dir,
            state,
            runtime,
            command_calls,
            ext_reload_calls,
            res_reload_calls,
        )
    }

    #[tokio::test]
    async fn command_run_and_reloads_reject_deleting_and_deleted_sessions() {
        let (_dir, state, runtime, command_calls, ext_reload_calls, res_reload_calls) =
            setup_guard_state().await;
        let session_id = runtime.shared.session_id.clone();

        // Race case: mark_deleting while each handler waits on the backend lock.
        let held = runtime.backend.lock().await;
        let (s1, s2, s3) = (state.clone(), state.clone(), state.clone());
        let (id1, id2, id3) = (session_id.clone(), session_id.clone(), session_id.clone());
        let t1 = tokio::spawn(async move {
            command_run(
                &s1,
                &Request::new(1, methods::COMMAND_RUN).with_params(json!({
                    "session_id": id1,
                    "name": "demo"
                })),
            )
            .await
        });
        let t2 = tokio::spawn(async move {
            extension_reload(
                &s2,
                &Request::new(2, methods::EXTENSION_RELOAD).with_params(json!({
                    "session_id": id2
                })),
            )
            .await
        });
        let t3 = tokio::spawn(async move {
            resource_reload(
                &s3,
                &Request::new(3, methods::RESOURCE_RELOAD).with_params(json!({
                    "session_id": id3
                })),
            )
            .await
        });
        tokio::task::yield_now().await;
        runtime.shared.mark_deleting();
        drop(held);

        for (label, res) in [
            ("command/run", t1.await.unwrap()),
            ("extension/reload", t2.await.unwrap()),
            ("resource/reload", t3.await.unwrap()),
        ] {
            let err = res.unwrap_err();
            assert_eq!(
                err.code,
                error_codes::SESSION_NOT_FOUND,
                "{label} must reject deleting session"
            );
        }

        // Deleted case after releasing lock.
        runtime.shared.mark_deleted();
        let err_cmd = command_run(
            &state,
            &Request::new(4, methods::COMMAND_RUN).with_params(json!({
                "session_id": session_id,
                "name": "demo"
            })),
        )
        .await
        .unwrap_err();
        let err_ext = extension_reload(
            &state,
            &Request::new(5, methods::EXTENSION_RELOAD).with_params(json!({
                "session_id": session_id
            })),
        )
        .await
        .unwrap_err();
        let err_res = resource_reload(
            &state,
            &Request::new(6, methods::RESOURCE_RELOAD).with_params(json!({
                "session_id": session_id
            })),
        )
        .await
        .unwrap_err();
        assert_eq!(err_cmd.code, error_codes::SESSION_NOT_FOUND);
        assert_eq!(err_ext.code, error_codes::SESSION_NOT_FOUND);
        assert_eq!(err_res.code, error_codes::SESSION_NOT_FOUND);

        assert_eq!(command_calls.load(Ordering::SeqCst), 0);
        assert_eq!(ext_reload_calls.load(Ordering::SeqCst), 0);
        assert_eq!(res_reload_calls.load(Ordering::SeqCst), 0);
    }
}
