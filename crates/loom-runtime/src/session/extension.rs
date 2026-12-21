//! Extension integration seam for [`RuntimeSession`](super::RuntimeSession).
//!
//! Hosts can implement [`SessionExtensionProvider`] directly or wrap an
//! existing `loom_ext::ExtensionRuntimeHost` with [`HostExtensionProvider`].
//! The runtime never compiles a script host or depends on an application's
//! extension layer.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_core::{HookRegistry, LoomError, Middleware, ModelProvider, Tool, ToolOrigin};
use loom_ext::{CommandInfo, ExecutionScope, ExtensionRuntimeHost};

/// One scoped generation of host extensions as seen by a runtime session.
#[async_trait]
pub trait SessionExtensionProvider: Send + Sync {
    fn tools_with_origins(&self) -> Vec<(Arc<dyn Tool>, ToolOrigin)> {
        Vec::new()
    }

    fn hooks(&self) -> HookRegistry {
        HookRegistry::new()
    }

    fn middlewares(&self) -> Vec<Arc<dyn Middleware>> {
        Vec::new()
    }

    /// Extension-provided model providers keyed by provider name; a provider
    /// matching the resolved model's provider name overrides config-built
    /// adapters.
    fn providers(&self) -> Vec<(String, Arc<dyn ModelProvider>)> {
        Vec::new()
    }

    fn commands(&self) -> Vec<CommandInfo> {
        Vec::new()
    }

    /// Drain load and runtime errors since the last call.
    fn take_errors(&self) -> Vec<String> {
        Vec::new()
    }

    /// Check for changed extension sources; `true` means the provider now
    /// serves a new generation and the session must rebuild its agent.
    fn reload(&self) -> Result<bool, LoomError> {
        Ok(false)
    }

    /// Update the identity/model/state scope used for future callbacks.
    fn update_scope(&self, _scope: &ExecutionScope) {}

    async fn run_command(&self, name: &str, args: &str) -> Result<Option<String>, LoomError> {
        let _ = (name, args);
        Ok(None)
    }

    /// Extension runtime host backing this provider, when there is one.
    fn extension_host(&self) -> Option<Arc<dyn ExtensionRuntimeHost>> {
        None
    }
}

struct HostProviderState {
    scope: ExecutionScope,
    scope_applied: bool,
    reported_generation: Option<u64>,
}

/// [`SessionExtensionProvider`] backed by a `loom_ext` runtime host.
pub struct HostExtensionProvider {
    host: Arc<dyn ExtensionRuntimeHost>,
    state: Mutex<HostProviderState>,
}

impl HostExtensionProvider {
    pub fn new(host: Arc<dyn ExtensionRuntimeHost>, scope: ExecutionScope) -> Self {
        Self {
            host,
            state: Mutex::new(HostProviderState {
                scope,
                scope_applied: false,
                reported_generation: None,
            }),
        }
    }

    pub fn host(&self) -> Arc<dyn ExtensionRuntimeHost> {
        Arc::clone(&self.host)
    }

    pub fn scope(&self) -> ExecutionScope {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .scope
            .clone()
    }
}

#[async_trait]
impl SessionExtensionProvider for HostExtensionProvider {
    fn tools_with_origins(&self) -> Vec<(Arc<dyn Tool>, ToolOrigin)> {
        self.host.scoped(self.scope()).tools_with_origins()
    }

    fn hooks(&self) -> HookRegistry {
        let mut registry = HookRegistry::new();
        for hook in self.host.scoped(self.scope()).hooks() {
            registry.add(hook);
        }
        registry
    }

    fn middlewares(&self) -> Vec<Arc<dyn Middleware>> {
        self.host.scoped(self.scope()).middlewares()
    }

    fn providers(&self) -> Vec<(String, Arc<dyn ModelProvider>)> {
        self.host.providers()
    }

    fn commands(&self) -> Vec<CommandInfo> {
        self.host.commands()
    }

    fn take_errors(&self) -> Vec<String> {
        let generation = self.host.generation();
        let mut errors = Vec::new();
        {
            let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            if state.reported_generation != Some(generation) {
                errors.extend(
                    self.host
                        .load_errors()
                        .into_iter()
                        .map(|error| error.to_string()),
                );
                state.reported_generation = Some(generation);
            }
        }
        errors.extend(
            self.host
                .take_runtime_errors()
                .into_iter()
                .map(|error| error.to_string()),
        );
        errors
    }

    fn reload(&self) -> Result<bool, LoomError> {
        Ok(self.host.reload_if_changed())
    }

    fn update_scope(&self, scope: &ExecutionScope) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if state.scope_applied && state.scope == *scope {
            return;
        }
        state.scope = scope.clone();
        state.scope_applied = true;
        drop(state);
        self.host
            .set_session_scope(scope.session_id.clone(), scope.clone());
    }

    async fn run_command(&self, name: &str, args: &str) -> Result<Option<String>, LoomError> {
        self.host.run_command_scoped(name, args, self.scope()).await
    }

    fn extension_host(&self) -> Option<Arc<dyn ExtensionRuntimeHost>> {
        Some(Arc::clone(&self.host))
    }
}
