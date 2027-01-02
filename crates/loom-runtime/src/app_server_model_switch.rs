//! Lock-free turn-boundary model-switch handle for [`crate::RuntimeSessionBackend`].

use std::sync::Arc;

use loom_app_server::{ModelSwitchHandle, ModelSwitchOutcome};
use loom_core::{LoomError, ModelProvider, PendingModelSwitch};
use loom_providers::ModelCatalog;
use loom_session::SessionStore;

use crate::catalog::{EnvKeys, ResolvedModel, try_build_catalog_with_extensions};
use crate::config::RuntimeConfig;
use crate::services::SessionServices;
use crate::session::RuntimeHooks;
use crate::session::provider_ops::{overlay_remote_catalog_models, select_provider_with_auth};

pub(crate) struct AppliedModelSwitch {
    pub(crate) config: RuntimeConfig,
    pub(crate) catalog: ModelCatalog,
    pub(crate) resolved: ResolvedModel,
    pub(crate) provider: Arc<dyn ModelProvider>,
    pub(crate) provider_auth: Option<Arc<dyn loom_providers::AuthProvider>>,
}

pub(crate) type SharedAppliedSwitch = Arc<std::sync::Mutex<Option<AppliedModelSwitch>>>;

pub(crate) struct SessionModelSwitchHandle {
    pub(crate) slot: loom_core::ModelSwitchSlot,
    pub(crate) session_id_shared: Arc<std::sync::Mutex<String>>,
    pub(crate) store: Arc<dyn SessionStore>,
    pub(crate) live_state: crate::session::extensions::LiveSessionState,
    pub(crate) services: SessionServices,
    pub(crate) hook_config: RuntimeHooks,
    pub(crate) provider_override: Option<Arc<dyn ModelProvider>>,
    pub(crate) request_projector: Arc<crate::context::RuntimeRequestProjector>,
    #[cfg(feature = "extensions")]
    pub(crate) composite_host: Option<Arc<loom_ext_host::CompositeExtensionHost>>,
    pub(crate) applied: SharedAppliedSwitch,
}

impl ModelSwitchHandle for SessionModelSwitchHandle {
    fn request_model_switch(&self, model: &str) -> Result<ModelSwitchOutcome, LoomError> {
        self.request_model_switch_with_provider(model, None)
    }

    fn request_model_switch_with_provider(
        &self,
        model: &str,
        explicit_provider: Option<&str>,
    ) -> Result<ModelSwitchOutcome, LoomError> {
        let (mut new_config, active_provider, live_hooks, remote_catalog_models) =
            self.live_state.model_switch_snapshot();
        new_config.model = Some(model.to_string());
        #[cfg(feature = "extensions")]
        let ext_models = self
            .composite_host
            .as_ref()
            .map(|host| crate::catalog::extension_catalog_models_from_metadata(&host.metadata()))
            .unwrap_or_default();
        #[cfg(not(feature = "extensions"))]
        let ext_models: Vec<loom_providers::ModelInfo> = Vec::new();
        let base_catalog = overlay_remote_catalog_models(
            self.services.base_model_catalog().clone(),
            &remote_catalog_models,
        );
        let new_catalog =
            try_build_catalog_with_extensions(&new_config, base_catalog, &ext_models)?;
        let env_keys = self
            .hook_config
            .lifecycle
            .env_keys
            .clone()
            .unwrap_or_else(|| EnvKeys::new("", "", ""));
        let api_key_store = self.services.api_key_store();
        let env = |key: &str| {
            if key.is_empty() {
                None
            } else {
                api_key_store.get(key)
            }
        };
        let resolve_req =
            crate::resolver::ModelResolveRequest::switch(crate::resolver::ModelSwitchParams {
                config: &new_config,
                catalog: &new_catalog,
                env_keys: &env_keys,
                active_provider: Some(&active_provider),
                requested_model: model,
                explicit_provider,
                require_catalog_entry: true,
                env: &env,
            });
        let mut new_resolved = self.services.model_resolver().resolve(&resolve_req)?;
        new_config.model = Some(new_resolved.model.clone());
        new_config.provider = Some(new_resolved.provider.clone());
        crate::session::selection::apply_selection_hooks_sync(
            &live_hooks,
            &new_catalog,
            &mut new_config,
            &mut new_resolved,
            crate::session::selection::SelectionContext {
                trigger: Some("switch_model".to_string()),
                base_url_env_key: self
                    .hook_config
                    .lifecycle
                    .env_keys
                    .as_ref()
                    .map(|keys| keys.base_url.as_str()),
                env: &env,
            },
        )?;
        if let Some(validator) = &self.hook_config.lifecycle.model_config_validator {
            validator.validate(&new_config, &new_catalog, &new_resolved)?;
        }
        let _ = new_config.validated_context_budget(&new_resolved.info)?;
        #[cfg(feature = "extensions")]
        let switch_scope = {
            let session_id = self
                .session_id_shared
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let (_, permission_mode) = self.live_state.scope_fields();
            let metadata = self
                .hook_config
                .ui
                .scope_metadata_provider
                .as_ref()
                .map(|provider| provider())
                .unwrap_or_default();
            crate::session::build::session_scope(
                &session_id,
                self.services.workspace(),
                self.services.config_dir(),
                &new_resolved,
                &permission_mode,
                "switch_model",
                metadata,
            )
        };
        let (new_provider, new_provider_auth) = match &self.provider_override {
            Some(provider) => (Arc::clone(provider), self.services.provider_auth()),
            None => select_provider_with_auth(
                &self.services,
                &new_config,
                &new_resolved,
                #[cfg(feature = "extensions")]
                self.composite_host.as_ref(),
                #[cfg(feature = "extensions")]
                switch_scope,
                &self.hook_config,
            )?,
        };
        let effective_model = new_resolved.model.clone();
        let effective_provider = new_resolved.provider.clone();
        let outcome_provider = effective_provider.clone();
        let params = new_resolved.params.clone();
        let applied_state = AppliedModelSwitch {
            config: new_config,
            catalog: new_catalog,
            resolved: new_resolved,
            provider: Arc::clone(&new_provider),
            provider_auth: new_provider_auth,
        };
        let store = Arc::clone(&self.store);
        let session_id_shared = Arc::clone(&self.session_id_shared);
        let applied_slot = Arc::clone(&self.applied);
        let request_projector = Arc::clone(&self.request_projector);
        let live_state = self.live_state.clone();
        let applied_state = Arc::new(std::sync::Mutex::new(Some(applied_state)));
        let pending = PendingModelSwitch::new(new_provider, effective_model.clone(), params)
            .with_on_applied(Arc::new(move |applied_model: &str| {
                request_projector.clear_epoch_anchor();
                request_projector.discard_staged();
                request_projector.clear_stale_s3_estimate();
                if let Some(state) = applied_state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .as_ref()
                {
                    let compaction_cfg = state.config.compaction_config(&state.resolved.info);
                    request_projector.apply_compaction_budget(&compaction_cfg);
                    live_state.update_rewrite_state(&state.config, &state.catalog, &state.resolved);
                }
                let session_id = session_id_shared
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                match store.append(
                    &session_id,
                    loom_session::EntryKind::ModelChange {
                        model: applied_model.to_string(),
                        provider: Some(effective_provider.clone()),
                    },
                ) {
                    Ok(_) => {
                        if let Some(state) = applied_state
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .take()
                        {
                            *applied_slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(state);
                        }
                    }
                    Err(error) => {
                        tracing::warn!(
                            session_id = %session_id,
                            model = %applied_model,
                            error = %error,
                            "failed to persist ModelChange entry for applied model switch"
                        );
                    }
                }
            }));
        self.slot.request_switch(pending);
        Ok(ModelSwitchOutcome::Queued {
            model: effective_model,
            provider: Some(outcome_provider),
        })
    }
}
