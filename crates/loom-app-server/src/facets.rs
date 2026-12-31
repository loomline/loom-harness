//! Optional capability facets that decompose [`crate::SessionBackend`].
//!
//! Backends opt into extension, command, UI, and control surfaces by
//! implementing only the facets they support and exposing them through the
//! default accessors on [`crate::SessionBackend`].

use std::sync::Arc;

use async_trait::async_trait;
use loom_core::{ErrorKind, LoomError};
use loom_protocol::ExtensionStateSnapshot;
use loom_protocol::results::{CommandInfo, CommandRunResult, ExtensionInfo, ModelSummary};
use loom_protocol::ui_descriptors::{
    UiDescriptor, UiRenderDescriptor, UiResourceDeclaration, UiResourceMessage,
};
use serde_json::{Value, json};

use crate::backend::ExtensionContentDrainer;
use crate::extension_ui::ExtensionUiBroker;

/// Structured reason tag carried in `LoomError.details` when an extension RPC
/// method is unknown or unsupported by the backend.
pub const REASON_METHOD_NOT_FOUND: &str = "method_not_found";

/// Structured reason tag carried in `LoomError.details` when a backend does not
/// implement an optional capability facet required by an RPC method.
pub const REASON_UNSUPPORTED_FACET: &str = "unsupported_facet";

/// Builds the `NotFound` error returned when a backend does not implement a
/// requested namespaced extension RPC (`ext/<id>/<method>`).
pub fn method_not_found_error(method: &str) -> LoomError {
    LoomError::new(
        ErrorKind::NotFound,
        format!("extension RPC method not found: {method}"),
    )
    .with_details(json!({
        "reason": REASON_METHOD_NOT_FOUND,
        "method": method,
    }))
}

/// Builds the structured `InvalidRequest` error returned when a backend omits
/// an optional capability facet (returns `None`).
pub fn unsupported_facet_error(facet: &str, message: impl Into<String>) -> LoomError {
    LoomError::new(ErrorKind::InvalidRequest, message).with_details(json!({
        "reason": REASON_UNSUPPORTED_FACET,
        "facet": facet,
    }))
}

/// Optional extension lifecycle, state, and namespaced RPC facet.
#[async_trait]
pub trait ExtensionFacet: Send {
    /// Loaded extensions and current host reload generation.
    async fn list_extensions(
        &mut self,
        _session_id: &str,
    ) -> Result<(u64, Vec<ExtensionInfo>), LoomError> {
        Ok((0, Vec::new()))
    }

    /// Reloads host extensions, returning `true` when a new generation was
    /// published.
    fn reload_extensions(&mut self) -> bool {
        false
    }

    /// Fallible extension reload surfaced by `extension/reload`.
    fn try_reload_extensions(&mut self) -> Result<bool, LoomError> {
        Ok(self.reload_extensions())
    }

    /// Drains extension state updates appended since the previous call.
    fn take_extension_state_updates(&mut self) -> Vec<ExtensionStateSnapshot> {
        Vec::new()
    }

    /// Drains client-visible extension content entries appended since the
    /// previous call as `(message_id, message)` pairs.
    fn take_extension_content_updates(&mut self) -> Vec<(String, loom_core::Message)> {
        Vec::new()
    }

    /// Optional lock-free handle allowing snapshot paths to drain queued
    /// client-visible extension content updates while a turn holds the backend
    /// lock so existing subscribers receive them live before a snapshot covers
    /// them.
    fn extension_content_drainer(&self) -> Option<ExtensionContentDrainer> {
        None
    }

    /// Dispatches a dynamic namespaced extension RPC (`ext/<id>/<method>`).
    async fn call_extension_rpc(
        &mut self,
        method: &str,
        _params: Value,
    ) -> Result<Value, LoomError> {
        Err(method_not_found_error(method))
    }
}

/// Optional slash-command listing and execution facet.
#[async_trait]
pub trait CommandFacet: Send {
    /// Commands, skill triggers, and prompt templates exposed by the session.
    async fn list_commands(&mut self, _session_id: &str) -> Result<Vec<CommandInfo>, LoomError> {
        Ok(Vec::new())
    }

    /// Runs a command by name with raw argument text.
    async fn run_command(
        &mut self,
        _session_id: &str,
        name: &str,
        _arguments: &str,
    ) -> Result<CommandRunResult, LoomError> {
        Err(LoomError::new(
            ErrorKind::NotFound,
            format!("unknown command: {name}"),
        ))
    }

    /// Runs a command with a cancellation token signalled on disconnect or
    /// `session/cancel`. Defaults to [`Self::run_command`].
    async fn run_command_cancellable(
        &mut self,
        session_id: &str,
        name: &str,
        arguments: &str,
        _cancel: loom_core::CancellationToken,
    ) -> Result<CommandRunResult, LoomError> {
        self.run_command(session_id, name, arguments).await
    }

    /// Returns `true` once when the session's available command list changed
    /// since the previous call, signalling the server to refresh cached
    /// commands and emit a transient `commands_changed` notification.
    fn take_commands_changed(&mut self) -> bool {
        false
    }
}

/// Optional extension UI broker, descriptor, and `ui://` resource facet.
#[async_trait]
pub trait UiFacet: Send {
    /// Installs the broker used for extension custom UI documents and resources.
    fn set_extension_ui_broker(&mut self, _broker: Option<Arc<dyn ExtensionUiBroker>>) {}

    /// Current declarative UI descriptors and structured render descriptors.
    fn client_ui_state(&self) -> (Vec<UiDescriptor>, Vec<UiRenderDescriptor>) {
        (Vec::new(), Vec::new())
    }

    /// Drains a full descriptor replacement when descriptor state changed.
    fn take_ui_descriptor_updates(
        &mut self,
    ) -> Option<(Vec<UiDescriptor>, Vec<UiRenderDescriptor>)> {
        None
    }

    /// Declared optional `ui://` resources for the active session.
    fn ui_resources(&self) -> Vec<UiResourceDeclaration> {
        Vec::new()
    }

    /// Handles a validated client-originated `ui://` resource message that was
    /// not handled by `call_extension_rpc`. Returns `(delivered, response)`.
    async fn handle_ui_resource_message(
        &mut self,
        _uri: &str,
        _message: UiResourceMessage,
    ) -> Result<(bool, Option<UiResourceMessage>), LoomError> {
        Ok((false, None))
    }
}

/// Optional session control facet (model, permission mode, thinking, branching).
#[async_trait]
pub trait ControlFacet: Send {
    /// Switches the session's active model.
    async fn set_model(&mut self, _model: &str) -> Result<(), LoomError> {
        Err(LoomError::new(
            ErrorKind::InvalidRequest,
            "backend does not support model selection",
        ))
    }

    /// Switches the session's active model, optionally pinned to `provider`.
    async fn set_model_with_provider(
        &mut self,
        model: &str,
        provider: Option<&str>,
    ) -> Result<(), LoomError> {
        match provider {
            None => self.set_model(model).await,
            Some(_) => Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "backend does not support explicit provider selection",
            )),
        }
    }

    /// Switches the session's permission mode.
    async fn set_permission_mode(&mut self, _mode: &str) -> Result<(), LoomError> {
        Err(LoomError::new(
            ErrorKind::InvalidRequest,
            "backend does not support permission modes",
        ))
    }

    /// Switches the session's thinking level.
    async fn set_thinking_level(&mut self, _level: &str) -> Result<(), LoomError> {
        Err(LoomError::new(
            ErrorKind::InvalidRequest,
            "backend does not support thinking levels",
        ))
    }

    /// Forks the session at `from_entry_id` (or the current leaf when `None`).
    async fn fork(&mut self, _from_entry_id: Option<String>) -> Result<(), LoomError> {
        Err(LoomError::new(
            ErrorKind::InvalidRequest,
            "backend does not support fork",
        ))
    }

    /// Forks the session with an optional host-defined profile name. Defaults
    /// to [`Self::fork`].
    async fn fork_with_profile(
        &mut self,
        from_entry_id: Option<String>,
        _profile: Option<String>,
    ) -> Result<(), LoomError> {
        self.fork(from_entry_id).await
    }

    /// Moves the active leaf to `entry_id`, optionally summarizing the
    /// abandoned branch.
    async fn switch_leaf(
        &mut self,
        _entry_id: &str,
        _summarize: bool,
    ) -> Result<Option<String>, LoomError> {
        Err(LoomError::new(
            ErrorKind::InvalidRequest,
            "backend does not support leaf switching",
        ))
    }

    /// Models selectable through `session/set_model`.
    fn models(&self) -> Vec<ModelSummary> {
        Vec::new()
    }
}
