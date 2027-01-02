//! Standalone, atomic resource reloading, deterministic skill diffing,
//! external dirty-flag signaling, and before-turn reload policy execution for
//! [`RuntimeSession`].

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use loom_core::{ErrorKind, LoomError};
use loom_resources::{
    ResourceDiagnostic, ResourceDiagnosticCode, ResourceDiagnosticSeverity, ResourceKind,
    ResourceLoadRequest, ResourceSnapshot, Skill,
};

use super::RuntimeSession;
use super::commands::CommandRegistry;
#[cfg(feature = "extensions")]
use super::extensions_load::append_policy_diagnostics;
use super::extensions_load::{
    ResourceMergeInputs, discover_session_package_resources, try_merge_session_resources,
};
use super::skills::ResourceReloadPolicy;

/// Structured outcome of [`RuntimeSession::reload_resources`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceReloadReport {
    /// Sorted names of skills newly present in the active snapshot.
    pub added: Vec<String>,
    /// Sorted names of skills whose frontmatter digest, origin, or body source
    /// changed compared to the previous snapshot.
    pub updated: Vec<String>,
    /// Sorted names of skills removed from the active snapshot.
    pub removed: Vec<String>,
    /// Sorted labels of skills rejected by candidate error/parse diagnostics.
    pub invalid: Vec<String>,
    /// Active [`ResourceSnapshot::generation`] after the reload completes.
    pub generation: u64,
    /// Combined, deterministically sorted diagnostics for the active snapshot.
    pub diagnostics: Vec<ResourceDiagnostic>,
    /// True when the rendered S0 model index digest or model-invocable skill
    /// availability changed, requiring an agent rebuild.
    pub model_index_changed: bool,
    /// True when the resolved slash-command catalog changed.
    pub commands_changed: bool,
}

fn skill_changed(prev: &Skill, next: &Skill) -> bool {
    prev.frontmatter_digest() != next.frontmatter_digest()
        || prev.origin != next.origin
        || prev.body_source != next.body_source
        || prev != next
}

fn diff_skills(prev: &[Skill], next: &[Skill]) -> (Vec<String>, Vec<String>, Vec<String>) {
    let prev_map: BTreeMap<&str, &Skill> = prev
        .iter()
        .map(|skill| (skill.name.as_str(), skill))
        .collect();
    let next_map: BTreeMap<&str, &Skill> = next
        .iter()
        .map(|skill| (skill.name.as_str(), skill))
        .collect();

    let mut added = Vec::new();
    let mut updated = Vec::new();
    let mut removed = Vec::new();

    for (name, next_skill) in &next_map {
        match prev_map.get(name) {
            None => added.push((*name).to_string()),
            Some(prev_skill) => {
                if skill_changed(prev_skill, next_skill) {
                    updated.push((*name).to_string());
                }
            }
        }
    }

    for name in prev_map.keys() {
        if !next_map.contains_key(name) {
            removed.push((*name).to_string());
        }
    }

    (added, updated, removed)
}

fn invalid_skill_label(diag: &ResourceDiagnostic) -> Option<String> {
    if diag.kind != Some(ResourceKind::Skill) {
        return None;
    }
    let is_invalid = diag.severity == ResourceDiagnosticSeverity::Error
        || diag.code == ResourceDiagnosticCode::ParseError;
    if !is_invalid {
        return None;
    }
    if let Some(name) = diag
        .name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        return Some(name.to_string());
    }
    if diag
        .path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("SKILL.md"))
        && let Some(parent_name) = diag
            .path
            .parent()
            .and_then(|parent| parent.file_name())
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty())
    {
        return Some(parent_name.to_string());
    }
    if let Some(stem) = diag
        .path
        .file_stem()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
    {
        return Some(stem.to_string());
    }
    let display = diag.path.display().to_string();
    (!display.is_empty()).then_some(display)
}

fn invalid_skill_labels(diagnostics: &[ResourceDiagnostic]) -> Vec<String> {
    let mut labels = BTreeSet::new();
    for diag in diagnostics {
        if let Some(label) = invalid_skill_label(diag) {
            labels.insert(label);
        }
    }
    labels.into_iter().collect()
}

/// Restores a previously set dirty flag if a reload returns an error before
/// committing, while preserving any concurrent dirty write that arrives during
/// reload.
struct DirtyRestoreGuard {
    flag: Arc<AtomicBool>,
    restore_if_dropped: bool,
}

impl DirtyRestoreGuard {
    fn arm(flag: Arc<AtomicBool>) -> Self {
        let was_dirty = flag.swap(false, Ordering::AcqRel);
        Self {
            flag,
            restore_if_dropped: was_dirty,
        }
    }

    fn disarm(mut self) {
        self.restore_if_dropped = false;
    }
}

impl Drop for DirtyRestoreGuard {
    fn drop(&mut self) {
        if self.restore_if_dropped {
            self.flag.store(true, Ordering::Release);
        }
    }
}

impl RuntimeSession {
    /// Marks this session's resources as dirty so the next user turn reloads
    /// them before entering the agent loop.
    pub fn mark_resources_dirty(&self) {
        self.resources_dirty.store(true, Ordering::Release);
    }

    /// Returns the shared atomic dirty flag for optional external file
    /// watchers without requiring concurrent `&mut RuntimeSession` access.
    pub fn resources_dirty_handle(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.resources_dirty)
    }

    /// Returns whether an external signal has marked resources dirty since the
    /// last successful reload.
    pub fn is_resources_dirty(&self) -> bool {
        self.resources_dirty.load(Ordering::Acquire)
    }

    /// Standalone, atomic resource reload that works with or without an active
    /// extension host.
    ///
    /// Rejects when the session is busy. Fatal loader or discovery-hook errors,
    /// as well as `RebuildHook::before_commit` rejections, leave the previous
    /// snapshot, generation, and [`loom_resources::SkillLoadCache`] completely
    /// untouched.
    ///
    /// Rebuilds the agent only when `model_index_changed` is true so edits to
    /// slash-only or budget-omitted skills swap the live snapshot handle
    /// without resetting `DynamicCatalog::catalog_generation` or triggering a
    /// spurious `ToolSchemaChanged` / `SystemPromptChanged` epoch.
    pub fn reload_resources(&mut self) -> Result<ResourceReloadReport, LoomError> {
        if !self.is_session_idle() {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "cannot reload resources while session is busy",
            ));
        }

        // Clear the dirty flag before reading disk/package sources so any
        // concurrent watcher write arriving mid-reload survives completion,
        // while a failed reload restores the prior dirty state on drop.
        let dirty_guard = DirtyRestoreGuard::arm(Arc::clone(&self.resources_dirty));

        let request = ResourceLoadRequest::new(self.services.layout(), self.config.trust_project)
            .with_filters(&self.hook_config.prompt.resource_filters)
            .with_load_skills(self.hook_config.prompt.skills_config.enabled)
            .with_strict_manifests(true);
        let base = self.services.load_base_resources_request(&request)?;

        #[cfg(feature = "extensions")]
        let extra_capabilities: Vec<String> = self
            .extension_spec
            .as_ref()
            .map(|spec| spec.extra_capabilities.clone())
            .unwrap_or_default();
        #[cfg(not(feature = "extensions"))]
        let extra_capabilities: Vec<String> = Vec::new();

        let package_resources = discover_session_package_resources(
            &self.services,
            &self.config,
            &base,
            &self.hook_config,
            &extra_capabilities,
        );

        let scope = self.main_scope();
        #[cfg(feature = "extensions")]
        let (scoped_contributions, extension_grants) = match &self.composite_host {
            Some(host) => (
                Some(host.scoped_contributions_guarded(scope.clone())),
                Some(host.effective_grants()),
            ),
            None => (None, None),
        };
        #[cfg(feature = "extensions")]
        let contributions = scoped_contributions
            .as_ref()
            .map(loom_ext_host::ScopedContributions::contributions);
        #[cfg(not(feature = "extensions"))]
        let contributions: Option<&loom_ext::abi::ExtensionContributionSet> = None;

        #[cfg_attr(not(feature = "extensions"), allow(unused_mut))]
        let mut merged = try_merge_session_resources(ResourceMergeInputs {
            workspace: &self.workspace,
            config: &self.config,
            config_dir: self.services.config_dir(),
            contributions,
            #[cfg(feature = "extensions")]
            extension_grants: extension_grants.as_ref(),
            scope: &scope,
            base,
            package_resources,
            hooks: &self.hook_config,
        })?;

        #[cfg(feature = "extensions")]
        if !self.services.extensions_disabled() && self.config.extensions_host_enabled() {
            append_policy_diagnostics(&mut merged, &self.hook_config);
        }

        let prev_snapshot = self.resource_snapshot.current();
        let (added, updated, removed) =
            diff_skills(&prev_snapshot.resources.skills, &merged.skills);

        let prev_commands =
            CommandRegistry::resolve_with_resources(self, &prev_snapshot.resources).commands;
        let candidate_commands = CommandRegistry::resolve_with_resources(self, &merged).commands;
        let commands_changed = candidate_commands != prev_commands;

        let candidate_resources = Arc::new(merged);
        let budget = self
            .hook_config
            .prompt
            .skills_metadata_max_bytes
            .unwrap_or(candidate_resources.metadata_budget_bytes);
        let mut candidate = ResourceSnapshot::from_resources(
            prev_snapshot.generation,
            prev_snapshot.command_generation,
            Arc::clone(&candidate_resources),
            self.skill_index_renderer.as_ref(),
            budget,
            self.hook_config.prompt.skills_config.enabled,
        );

        let invalid = invalid_skill_labels(&candidate.diagnostics);
        let catalog_changed = !added.is_empty()
            || !updated.is_empty()
            || !removed.is_empty()
            || candidate.resources.templates != prev_snapshot.resources.templates
            || candidate.resources.themes != prev_snapshot.resources.themes
            || candidate.resources.custom != prev_snapshot.resources.custom
            || candidate.resources.metadata_budget_bytes
                != prev_snapshot.resources.metadata_budget_bytes;
        let diagnostics_changed = candidate.diagnostics != prev_snapshot.diagnostics;
        let snapshot_changed = catalog_changed || diagnostics_changed || commands_changed;

        if snapshot_changed {
            candidate.generation = prev_snapshot.generation.saturating_add(1);
        }
        if commands_changed {
            candidate.command_generation = prev_snapshot.command_generation.saturating_add(1);
        }

        let model_index_changed = candidate.model_index_digest != prev_snapshot.model_index_digest
            || candidate.has_model_invocable_skills != prev_snapshot.has_model_invocable_skills;

        let candidate_arc = Arc::new(candidate);
        if model_index_changed {
            self.rebuild_agent_with_candidate_snapshot(Some(candidate_arc))?;
        } else if snapshot_changed {
            self.swap_resource_snapshot(candidate_arc);
        }

        if catalog_changed {
            self.skill_load_cache.clear();
        }
        self.reload_warning_diagnostics.clear();
        dirty_guard.disarm();
        self.sync_commands_changed();

        Ok(ResourceReloadReport {
            added,
            updated,
            removed,
            invalid,
            generation: self.resource_snapshot.generation(),
            diagnostics: self.resource_diagnostics(),
            model_index_changed,
            commands_changed,
        })
    }

    /// Runs a fail-open resource reload at the start of a user turn when
    /// [`ResourceReloadPolicy::BeforeTurn`] is configured or when an external
    /// signal marked resources dirty.
    ///
    /// On error, the previous snapshot is retained untouched, a structured
    /// warning diagnostic is surfaced via [`Self::resource_diagnostics`], and
    /// the turn proceeds normally.
    pub(crate) fn maybe_reload_resources_before_turn(&mut self) {
        let should_reload = self.hook_config.prompt.skills_config.reload_policy
            == ResourceReloadPolicy::BeforeTurn
            || self.resources_dirty.load(Ordering::Acquire);
        if !should_reload {
            return;
        }
        if let Err(err) = self.reload_resources() {
            tracing::warn!(
                session_id = %self.session_id,
                error = %err,
                "before-turn resource reload failed; retaining previous snapshot"
            );
            self.reload_warning_diagnostics = vec![ResourceDiagnostic {
                code: ResourceDiagnosticCode::Other,
                severity: ResourceDiagnosticSeverity::Warning,
                kind: None,
                name: None,
                path: self.workspace.clone(),
                replaced_path: None,
                message: format!(
                    "before-turn resource reload failed; retaining previous snapshot: {err}"
                ),
            }];
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use loom_core::{CancellationToken, ErrorKind};
    use loom_providers::{MemoryApiKeyStore, ModelCatalog};
    use loom_testing::{MemoryBlobStore, MemorySessionStore, ScriptedProvider};
    use tempfile::tempdir;

    use crate::catalog::{EnvKeys, no_env, resolve_model, try_build_catalog_with_base};
    use crate::config::{ProviderModelConfig, ProviderSettings, RuntimeConfig};
    use crate::paths::SessionPaths;
    use crate::services::SessionOptions;
    use crate::session::{RuntimeHooks, RuntimeSession};

    #[test]
    fn active_cancel_marks_extensionless_session_busy_and_rejects_reload_resources() {
        let tmp = tempdir().unwrap();
        let workspace = tmp.path().join("workspace");
        let config_dir = tmp.path().join("config");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&config_dir).unwrap();

        let mut config = RuntimeConfig {
            model: Some("test-model".to_string()),
            permission_mode: Some("bypass".to_string()),
            ..RuntimeConfig::default()
        };
        config.providers.insert(
            "openai".to_string(),
            ProviderSettings {
                kind: "anthropic".to_string(),
                base_url: Some("http://localhost:1".to_string()),
                api_key_env: Some("TEST_KEY".to_string()),
                models: vec![ProviderModelConfig {
                    id: "test-model".to_string(),
                    context_window: Some(32_000),
                    max_output_tokens: Some(4_000),
                    ..Default::default()
                }],
                ..Default::default()
            },
        );
        let catalog = try_build_catalog_with_base(&config, ModelCatalog::builtin()).unwrap();
        let resolved = resolve_model(
            &config,
            &catalog,
            &EnvKeys::new("HOST_MODEL", "HOST_PROVIDER", "HOST_BASE_URL"),
            "test-model",
            &no_env,
        )
        .unwrap();
        let paths = SessionPaths::new(&workspace, ".host-state").with_config_dir(&config_dir);
        let options = SessionOptions::new()
            .with_session_store(Arc::new(MemorySessionStore::new()))
            .with_blob_store(Arc::new(MemoryBlobStore::new()))
            .with_api_key_store(Arc::new(MemoryApiKeyStore::new()))
            .without_extensions();
        let mut session = RuntimeSession::new(
            paths,
            config,
            resolved,
            Some(Arc::new(ScriptedProvider::new(vec![]))),
            options,
            RuntimeHooks::new(),
        )
        .unwrap();

        assert!(session.is_session_idle());
        session.active_cancel.set(Some(CancellationToken::new()));
        assert!(
            !session.is_session_idle(),
            "session with active turn token must report busy even without an extension host"
        );
        let err = session
            .reload_resources()
            .expect_err("busy session must reject reload_resources");
        assert_eq!(err.kind, ErrorKind::InvalidRequest);
        assert!(err.message.contains("busy"), "unexpected error: {err}");

        session.active_cancel.clear();
        assert!(session.is_session_idle());
        session
            .reload_resources()
            .expect("idle session must reload cleanly");
    }

    #[cfg(feature = "extensions")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reload_resources_binds_live_scoped_lease_for_discovery_hooks() {
        use async_trait::async_trait;
        use loom_ext::abi::{
            ABI_API_VERSION, AbiExecutionScope, AbiManifest, AbiResourceDiscoveryHook,
            ExtensionContribution, ExtensionOrigin, HOOK_REGISTER, HostServiceRouter, ServiceCall,
            ServiceError, ServiceHandler,
        };
        use loom_ext_host::{
            CompositeExtensionHost, InMemoryExtensionSource, NativeExtension, StaticRustAdapter,
        };
        use serde_json::{Value, json};
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct ProbeService {
            calls: Arc<AtomicUsize>,
        }

        #[async_trait]
        impl ServiceHandler for ProbeService {
            fn service_name(&self) -> &str {
                "probe_res"
            }

            fn required_capability(&self, _method: &str) -> Option<&str> {
                Some("custom:probe_res")
            }

            async fn invoke(&self, _call: ServiceCall) -> Result<Value, ServiceError> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Ok(json!({ "ok": true }))
            }
        }

        struct DiscoveryHook {
            router: Arc<dyn HostServiceRouter>,
            ext_id: String,
            generation: u64,
        }

        #[async_trait]
        impl AbiResourceDiscoveryHook for DiscoveryHook {
            async fn discover(
                &self,
                context: Value,
                scope: &AbiExecutionScope,
            ) -> Result<Value, loom_core::LoomError> {
                self.router
                    .invoke(ServiceCall::new(
                        &self.ext_id,
                        self.generation,
                        scope.clone(),
                        CancellationToken::new(),
                        "probe_res",
                        "ping",
                        json!({}),
                    ))
                    .await
                    .map_err(|err| {
                        loom_core::LoomError::new(ErrorKind::Permission, err.to_string())
                    })?;
                Ok(context)
            }
        }

        struct DiscoveryExt;

        #[async_trait]
        impl NativeExtension for DiscoveryExt {
            fn id(&self) -> &str {
                "disc-ext"
            }

            fn origin(&self) -> ExtensionOrigin {
                ExtensionOrigin::extension("disc-ext")
            }

            fn manifest(&self) -> AbiManifest {
                let mut m = AbiManifest::minimal("disc-ext", "0.1.0");
                m.runtime = Some("native".to_string());
                m.api_version = ABI_API_VERSION;
                m.requires = vec![HOOK_REGISTER.to_string(), "custom:probe_res".to_string()];
                m
            }

            fn build_contributions(
                &self,
                router: Arc<dyn HostServiceRouter>,
            ) -> Result<ExtensionContribution, loom_core::LoomError> {
                self.build_contributions_for(0, router)
            }

            fn build_contributions_for(
                &self,
                generation: u64,
                router: Arc<dyn HostServiceRouter>,
            ) -> Result<ExtensionContribution, loom_core::LoomError> {
                let mut c = ExtensionContribution::new("disc-ext", self.origin());
                c.resource_discovery_hooks.push(Arc::new(DiscoveryHook {
                    router,
                    ext_id: "disc-ext".to_string(),
                    generation,
                }));
                Ok(c)
            }
        }

        let tmp = tempdir().unwrap();
        let workspace = tmp.path().join("workspace");
        let config_dir = tmp.path().join("config");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&config_dir).unwrap();

        let calls = Arc::new(AtomicUsize::new(0));
        let adapter = Arc::new(StaticRustAdapter::new().with_extension(Arc::new(DiscoveryExt)));
        let host = Arc::new(
            CompositeExtensionHost::builder()
                .with_adapter(adapter.clone())
                .with_service(Arc::new(ProbeService {
                    calls: Arc::clone(&calls),
                }))
                .with_capabilities([HOOK_REGISTER, "custom:probe_res"])
                .build(),
        );
        let source = InMemoryExtensionSource::new(adapter.extension_specs());
        host.load(&source, AbiExecutionScope::root("sess-disc"))
            .await
            .unwrap();

        let mut config = RuntimeConfig {
            model: Some("test-model".to_string()),
            permission_mode: Some("bypass".to_string()),
            ..RuntimeConfig::default()
        };
        config.providers.insert(
            "openai".to_string(),
            ProviderSettings {
                kind: "anthropic".to_string(),
                base_url: Some("http://localhost:1".to_string()),
                api_key_env: Some("TEST_KEY".to_string()),
                models: vec![ProviderModelConfig {
                    id: "test-model".to_string(),
                    context_window: Some(32_000),
                    max_output_tokens: Some(4_000),
                    ..Default::default()
                }],
                ..Default::default()
            },
        );
        let catalog = try_build_catalog_with_base(&config, ModelCatalog::builtin()).unwrap();
        let resolved = resolve_model(
            &config,
            &catalog,
            &EnvKeys::new("HOST_MODEL", "HOST_PROVIDER", "HOST_BASE_URL"),
            "test-model",
            &no_env,
        )
        .unwrap();
        let paths = SessionPaths::new(&workspace, ".host-state").with_config_dir(&config_dir);
        let options = SessionOptions::new()
            .with_session_store(Arc::new(MemorySessionStore::new()))
            .with_blob_store(Arc::new(MemoryBlobStore::new()))
            .with_api_key_store(Arc::new(MemoryApiKeyStore::new()))
            .with_composite_host(Arc::clone(&host));
        let mut session = RuntimeSession::new(
            paths,
            config,
            resolved,
            Some(Arc::new(ScriptedProvider::new(vec![]))),
            options,
            RuntimeHooks::new(),
        )
        .unwrap();

        let before = calls.load(Ordering::SeqCst);
        session
            .reload_resources()
            .expect("reload_resources must bind a live scoped lease for discovery hooks");
        assert!(
            calls.load(Ordering::SeqCst) > before,
            "discovery hook must have invoked host service under live lease"
        );
    }
}
