//! Extension, command, UI, and control facet implementations for
//! [`CodingSessionBackend`].

use std::sync::Arc;
use std::sync::atomic::Ordering;

use async_trait::async_trait;
use loom_app_server::{CommandFacet, ControlFacet, ExtensionFacet, SessionBackend, UiFacet};
use loom_core::{CancellationToken, LoomError};
use loom_protocol::ExtensionStateSnapshot;
use loom_protocol::results::{CommandInfo, CommandRunResult, ExtensionInfo, ModelSummary};
use loom_protocol::ui_descriptors::{
    UiDescriptor, UiRenderDescriptor, UiResourceDeclaration, UiResourceMessage,
};
use serde_json::json;

use super::{CodingSessionBackend, host_ui_descriptors, profile};

#[async_trait]
impl ExtensionFacet for CodingSessionBackend {
    async fn list_extensions(
        &mut self,
        _session_id: &str,
    ) -> Result<(u64, Vec<ExtensionInfo>), LoomError> {
        Ok(self.session.extension_infos())
    }

    fn reload_extensions(&mut self) -> bool {
        let result = self
            .session
            .runtime_backend_mut()
            .extension_facet_mut()
            .is_some_and(|facet| facet.reload_extensions());
        self.session.sync_config();
        result
    }

    fn try_reload_extensions(&mut self) -> Result<bool, LoomError> {
        let result = match self.session.runtime_backend_mut().extension_facet_mut() {
            Some(facet) => facet.try_reload_extensions(),
            None => Err(loom_app_server::unsupported_facet_error(
                "extension",
                "backend does not support extensions",
            )),
        };
        self.session.sync_config();
        result
    }

    fn take_extension_state_updates(&mut self) -> Vec<ExtensionStateSnapshot> {
        self.session
            .runtime_backend_mut()
            .extension_facet_mut()
            .map_or_else(Vec::new, |facet| facet.take_extension_state_updates())
    }

    fn take_extension_content_updates(&mut self) -> Vec<(String, loom_core::Message)> {
        self.session
            .runtime_backend_mut()
            .extension_facet_mut()
            .map_or_else(Vec::new, |facet| facet.take_extension_content_updates())
    }

    fn extension_content_drainer(&self) -> Option<loom_app_server::ExtensionContentDrainer> {
        self.session
            .runtime_backend()
            .extension_facet()
            .and_then(|facet| facet.extension_content_drainer())
    }

    async fn call_extension_rpc(
        &mut self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, LoomError> {
        match self.session.runtime_backend_mut().extension_facet_mut() {
            Some(facet) => facet.call_extension_rpc(method, params).await,
            None => Err(loom_app_server::method_not_found_error(method)),
        }
    }
}

#[async_trait]
impl CommandFacet for CodingSessionBackend {
    async fn list_commands(&mut self, _session_id: &str) -> Result<Vec<CommandInfo>, LoomError> {
        Ok(self.session.command_infos())
    }

    async fn run_command(
        &mut self,
        _session_id: &str,
        name: &str,
        arguments: &str,
    ) -> Result<CommandRunResult, LoomError> {
        self.session.run_command_outcome(name, arguments).await
    }

    async fn run_command_cancellable(
        &mut self,
        _session_id: &str,
        name: &str,
        arguments: &str,
        cancel: CancellationToken,
    ) -> Result<CommandRunResult, LoomError> {
        self.session
            .run_command_outcome_with_cancel(name, arguments, cancel)
            .await
    }

    fn take_commands_changed(&mut self) -> bool {
        self.session
            .runtime_backend_mut()
            .command_facet_mut()
            .is_some_and(|facet| facet.take_commands_changed())
    }
}

#[async_trait]
impl UiFacet for CodingSessionBackend {
    fn set_extension_ui_broker(
        &mut self,
        broker: Option<Arc<dyn loom_app_server::ExtensionUiBroker>>,
    ) {
        if let Some(facet) = self.session.runtime_backend_mut().ui_facet_mut() {
            facet.set_extension_ui_broker(broker);
        }
    }

    fn client_ui_state(&self) -> (Vec<UiDescriptor>, Vec<UiRenderDescriptor>) {
        let (descriptors, render_descriptors) = self
            .session
            .runtime_backend()
            .ui_facet()
            .map_or_else(|| (Vec::new(), Vec::new()), |facet| facet.client_ui_state());
        self.merged_ui_state(descriptors, render_descriptors)
    }

    fn take_ui_descriptor_updates(
        &mut self,
    ) -> Option<(Vec<UiDescriptor>, Vec<UiRenderDescriptor>)> {
        let runtime_update = self
            .session
            .runtime_backend_mut()
            .ui_facet_mut()
            .and_then(|facet| facet.take_ui_descriptor_updates());
        let host = host_ui_descriptors(&self.session);
        let host_changed = host != self.last_host_descriptors;
        if runtime_update.is_none() && !host_changed {
            return None;
        }
        self.last_host_descriptors = host;
        let (descriptors, render_descriptors) = match runtime_update {
            Some(pair) => pair,
            None => self
                .session
                .runtime_backend()
                .ui_facet()
                .map_or_else(|| (Vec::new(), Vec::new()), |facet| facet.client_ui_state()),
        };
        Some(self.merged_ui_state(descriptors, render_descriptors))
    }

    fn ui_resources(&self) -> Vec<UiResourceDeclaration> {
        self.session
            .runtime_backend()
            .ui_facet()
            .map_or_else(Vec::new, |facet| facet.ui_resources())
    }

    async fn handle_ui_resource_message(
        &mut self,
        uri: &str,
        message: UiResourceMessage,
    ) -> Result<(bool, Option<UiResourceMessage>), LoomError> {
        match self.session.runtime_backend_mut().ui_facet_mut() {
            Some(facet) => facet.handle_ui_resource_message(uri, message).await,
            None => Ok((false, None)),
        }
    }
}

#[async_trait]
impl ControlFacet for CodingSessionBackend {
    fn models(&self) -> Vec<ModelSummary> {
        self.session
            .runtime_backend()
            .control_facet()
            .map_or_else(Vec::new, |facet| facet.models())
    }

    async fn set_model(&mut self, model: &str) -> Result<(), LoomError> {
        self.set_model_with_provider(model, None).await
    }

    async fn set_model_with_provider(
        &mut self,
        model: &str,
        provider: Option<&str>,
    ) -> Result<(), LoomError> {
        self.paused.store(false, Ordering::SeqCst);
        let result = match self.session.runtime_backend_mut().control_facet_mut() {
            Some(facet) => facet.set_model_with_provider(model, provider).await,
            None => Err(loom_app_server::unsupported_facet_error(
                "control",
                "backend does not support model selection",
            )),
        };
        self.session.sync_config();
        result
    }

    async fn set_permission_mode(&mut self, mode: &str) -> Result<(), LoomError> {
        let result = match self.session.runtime_backend_mut().control_facet_mut() {
            Some(facet) => facet.set_permission_mode(mode).await,
            None => Err(loom_app_server::unsupported_facet_error(
                "control",
                "backend does not support permission modes",
            )),
        };
        self.session.sync_config();
        result
    }

    async fn set_thinking_level(&mut self, level: &str) -> Result<(), LoomError> {
        let result = match self.session.runtime_backend_mut().control_facet_mut() {
            Some(facet) => facet.set_thinking_level(level).await,
            None => Err(loom_app_server::unsupported_facet_error(
                "control",
                "backend does not support thinking levels",
            )),
        };
        self.session.sync_config();
        result
    }

    async fn fork(&mut self, from_entry_id: Option<String>) -> Result<(), LoomError> {
        let result = match self.session.runtime_backend_mut().control_facet_mut() {
            Some(facet) => facet.fork(from_entry_id).await,
            None => Err(loom_app_server::unsupported_facet_error(
                "control",
                "backend does not support fork",
            )),
        };
        self.session.sync_config();
        if let Some(registry) = &self.registry {
            registry.register_parent(
                self.session.session_id().to_string(),
                self.session.subagent_host().clone(),
                self.session.store(),
            );
        }
        result
    }

    async fn fork_with_profile(
        &mut self,
        from_entry_id: Option<String>,
        profile_name: Option<String>,
    ) -> Result<(), LoomError> {
        let resolved_profile = if let Some(name) = profile_name.as_deref() {
            let config = self.session.config().clone();
            let catalog = self.session.model_catalog().clone();
            let services = self.session.services().clone();
            let resolved = profile::resolve_main_agent_profile(
                self.session.workspace(),
                Some(services.config_dir()),
                &config,
                &catalog,
                self.session.provider_name(),
                name,
            )?;
            Some(resolved)
        } else {
            None
        };
        self.fork(from_entry_id).await?;
        if let Some(resolved) = &resolved_profile {
            profile::apply_profile_to_session(&mut self.session, resolved, true)?;
            let _ = self.session.store().append(
                self.session.session_id(),
                loom_session::EntryKind::Custom {
                    namespace: Some("profile".to_string()),
                    data: json!({
                        "name": resolved.name,
                        "color": resolved.color,
                    }),
                },
            );
        }
        Ok(())
    }

    async fn switch_leaf(
        &mut self,
        entry_id: &str,
        summarize: bool,
    ) -> Result<Option<String>, LoomError> {
        let result = match self.session.runtime_backend_mut().control_facet_mut() {
            Some(facet) => facet.switch_leaf(entry_id, summarize).await,
            None => Err(loom_app_server::unsupported_facet_error(
                "control",
                "backend does not support leaf switching",
            )),
        };
        self.session.sync_config();
        result
    }
}
