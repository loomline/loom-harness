//! Shared live session state read by closures that outlive individual
//! `RuntimeSession` rebuilds (extension scope providers,
//! `SessionModelSwitchHandle`, and post-`model.request` rewrite validation).

use std::sync::{Arc, Mutex, RwLock};

use loom_core::{HookRegistry, PermissionMode};
use loom_providers::{ModelCatalog, ModelInfo};

use crate::catalog::ResolvedModel;
use crate::config::RuntimeConfig;
use crate::model_rewrite::LiveModelRewriteState;

struct LiveSessionSnapshot {
    #[cfg_attr(not(feature = "app-server"), allow(dead_code))]
    config: RuntimeConfig,
    #[cfg_attr(
        not(any(feature = "app-server", feature = "extensions")),
        allow(dead_code)
    )]
    resolved: ResolvedModel,
    #[cfg_attr(not(feature = "extensions"), allow(dead_code))]
    permission_mode: PermissionMode,
    #[cfg_attr(not(feature = "app-server"), allow(dead_code))]
    hooks: HookRegistry,
    #[cfg_attr(not(feature = "app-server"), allow(dead_code))]
    remote_catalog_models: Vec<ModelInfo>,
}

/// Shared live session state read by closures that outlive individual rebuilds.
#[derive(Clone)]
pub(crate) struct LiveSessionState {
    #[cfg_attr(
        not(any(feature = "app-server", feature = "extensions")),
        allow(dead_code)
    )]
    inner: Arc<Mutex<LiveSessionSnapshot>>,
    rewrite_state: Arc<RwLock<LiveModelRewriteState>>,
}

impl LiveSessionState {
    pub(crate) fn new(
        config: &RuntimeConfig,
        catalog: &ModelCatalog,
        resolved: &ResolvedModel,
        permission_mode: &PermissionMode,
        hooks: &HookRegistry,
    ) -> Self {
        Self {
            inner: Arc::new(Mutex::new(LiveSessionSnapshot {
                config: config.clone(),
                resolved: resolved.clone(),
                permission_mode: permission_mode.clone(),
                hooks: hooks.clone(),
                remote_catalog_models: Vec::new(),
            })),
            rewrite_state: Arc::new(RwLock::new(LiveModelRewriteState {
                config: config.clone(),
                catalog: catalog.clone(),
                resolved: resolved.clone(),
            })),
        }
    }

    pub(crate) fn update(
        &self,
        config: &RuntimeConfig,
        catalog: &ModelCatalog,
        resolved: &ResolvedModel,
        permission_mode: &PermissionMode,
        hooks: &HookRegistry,
        remote_catalog_models: &[ModelInfo],
    ) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.config = config.clone();
        guard.resolved = resolved.clone();
        guard.permission_mode = permission_mode.clone();
        guard.hooks = hooks.clone();
        guard.remote_catalog_models = remote_catalog_models.to_vec();
        drop(guard);
        *self
            .rewrite_state
            .write()
            .unwrap_or_else(|e| e.into_inner()) = LiveModelRewriteState {
            config: config.clone(),
            catalog: catalog.clone(),
            resolved: resolved.clone(),
        };
    }

    #[cfg(feature = "app-server")]
    pub(crate) fn update_rewrite_state(
        &self,
        config: &RuntimeConfig,
        catalog: &ModelCatalog,
        resolved: &ResolvedModel,
    ) {
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.config = config.clone();
            guard.resolved = resolved.clone();
        }
        *self
            .rewrite_state
            .write()
            .unwrap_or_else(|e| e.into_inner()) = LiveModelRewriteState {
            config: config.clone(),
            catalog: catalog.clone(),
            resolved: resolved.clone(),
        };
    }

    pub(crate) fn rewrite_state(&self) -> Arc<RwLock<LiveModelRewriteState>> {
        Arc::clone(&self.rewrite_state)
    }

    #[cfg(feature = "app-server")]
    pub(crate) fn model_switch_snapshot(
        &self,
    ) -> (RuntimeConfig, String, HookRegistry, Vec<ModelInfo>) {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        (
            guard.config.clone(),
            guard.resolved.provider.clone(),
            guard.hooks.clone(),
            guard.remote_catalog_models.clone(),
        )
    }

    #[cfg_attr(not(feature = "app-server"), allow(dead_code))]
    pub(crate) fn set_permission_mode(&self, permission_mode: &PermissionMode) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.permission_mode = permission_mode.clone();
    }

    #[cfg(feature = "extensions")]
    pub(crate) fn scope_fields(&self) -> (ResolvedModel, PermissionMode) {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        (guard.resolved.clone(), guard.permission_mode.clone())
    }
}
