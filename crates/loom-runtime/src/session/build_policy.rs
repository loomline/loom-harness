//! Live permission policy handle, session-grant integration, tool overlay
//! policy, and mode helpers used during `RuntimeSession` agent assembly and
//! mid-turn updates.

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use loom_core::{
    ApprovalMode, LoomError, PermissionDecision, PermissionMode, PermissionPolicy,
    PermissionRequest, ToolDefinition, ToolOrigin,
};
use loom_policy::{PermissionRule, PolicyEngine, ReadOnlyShellPolicy};
use loom_session::EntryKind;

use crate::config::RuntimeConfig;
use crate::context::sha256_hex;
use crate::permission::PermissionOverlay;
use crate::permission_grants::{GrantStore, SessionGrantCache, SessionGrantKey};
use crate::tools::ToolOverlayPolicy;

use super::RuntimeSession;

/// Snapshot of live permission evaluation inputs shared atomically across a
/// session's running agent and any subagents holding a policy clone.
#[derive(Debug, Clone)]
pub(crate) struct LivePermissionPolicyState {
    pub(crate) mode: PermissionMode,
    pub(crate) rules: Vec<PermissionRule>,
    pub(crate) workspace_root: PathBuf,
    pub(crate) protected_paths: Vec<String>,
    pub(crate) readonly_shell: Option<ReadOnlyShellPolicy>,
    pub(crate) policy_fingerprint: String,
}

impl LivePermissionPolicyState {
    pub(crate) fn new(
        mode: PermissionMode,
        rules: Vec<PermissionRule>,
        workspace_root: PathBuf,
        protected_paths: Vec<String>,
        readonly_shell: Option<ReadOnlyShellPolicy>,
    ) -> Self {
        let policy_fingerprint = compute_policy_fingerprint(
            &mode,
            &rules,
            &workspace_root,
            &protected_paths,
            readonly_shell.as_ref(),
        );
        Self {
            mode,
            rules,
            workspace_root,
            protected_paths,
            readonly_shell,
            policy_fingerprint,
        }
    }

    pub(crate) fn recompute_fingerprint(&mut self) {
        self.policy_fingerprint = compute_policy_fingerprint(
            &self.mode,
            &self.rules,
            &self.workspace_root,
            &self.protected_paths,
            self.readonly_shell.as_ref(),
        );
    }

    pub(crate) fn build_engine(&self) -> PolicyEngine {
        let mut engine = PolicyEngine::with_rules(self.mode.clone(), self.rules.clone())
            .with_workspace_root(self.workspace_root.clone());
        if !self.protected_paths.is_empty() {
            engine = engine.with_protected_paths(self.protected_paths.iter().cloned());
        }
        if let Some(classifier) = &self.readonly_shell {
            engine = engine.with_readonly_shell_classifier(classifier.clone());
        }
        engine
    }
}

/// Deterministic SHA-256 fingerprint over mode, rules, workspace root,
/// protected paths, and read-only shell classifier configuration. Any change
/// invalidates stale session grants bound to the previous fingerprint.
/// Merge persisted host grant rules from `store` onto `rules`, preserving rule
/// order and deduplicating exact matches. Store load failures propagate
/// fail-closed so a malformed or unreadable grant file never silently drops
/// persisted Deny/Allow decisions.
pub(crate) fn merge_persisted_grant_rules(
    rules: &mut Vec<PermissionRule>,
    store: Option<&dyn GrantStore>,
) -> Result<(), LoomError> {
    let Some(store) = store else {
        return Ok(());
    };
    for rule in store.load_rules()? {
        if !rules.contains(&rule) {
            rules.push(rule);
        }
    }
    Ok(())
}

pub(crate) fn compute_policy_fingerprint(
    mode: &PermissionMode,
    rules: &[PermissionRule],
    workspace_root: &Path,
    protected_paths: &[String],
    readonly_shell: Option<&ReadOnlyShellPolicy>,
) -> String {
    let payload = serde_json::json!({
        "mode": mode.as_str(),
        "rules": rules,
        "workspace_root": workspace_root.to_string_lossy(),
        "protected_paths": protected_paths,
        "readonly_shell": readonly_shell.map(|p| serde_json::json!({
            "max_command_len": p.max_command_len,
            "allow_build_checks": p.allow_build_checks,
            "extra_safe_env_vars": p.extra_safe_env_vars,
            "extra_commands": p.extra_commands,
        })),
    });
    let bytes = serde_json::to_vec(&payload).unwrap_or_default();
    sha256_hex(&bytes)
}

/// Shared handle allowing mid-turn mode switches, immediate session grants,
/// and persistent rule updates without waiting for the next `run_turn`.
#[derive(Clone)]
pub(crate) struct LivePermissionHandle {
    state: Arc<RwLock<LivePermissionPolicyState>>,
    #[cfg(feature = "app-server")]
    mode_switch_lock: Arc<std::sync::Mutex<()>>,
    session_grants: SessionGrantCache,
    overlay: Option<Arc<dyn PermissionOverlay>>,
    grant_store: Option<Arc<dyn GrantStore>>,
}

impl LivePermissionHandle {
    pub(crate) fn new(
        state: LivePermissionPolicyState,
        session_grants: SessionGrantCache,
        overlay: Option<Arc<dyn PermissionOverlay>>,
        grant_store: Option<Arc<dyn GrantStore>>,
    ) -> Self {
        Self {
            state: Arc::new(RwLock::new(state)),
            #[cfg(feature = "app-server")]
            mode_switch_lock: Arc::new(std::sync::Mutex::new(())),
            session_grants,
            overlay,
            grant_store,
        }
    }

    pub(crate) fn snapshot_state(&self) -> LivePermissionPolicyState {
        self.state.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub(crate) fn policy_fingerprint(&self) -> String {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .policy_fingerprint
            .clone()
    }

    pub(crate) fn session_grants(&self) -> SessionGrantCache {
        self.session_grants.clone()
    }

    pub(crate) fn set_mode(&self, mode: PermissionMode) {
        let mut guard = self.state.write().unwrap_or_else(|e| e.into_inner());
        guard.mode = mode;
        guard.recompute_fingerprint();
    }

    #[cfg(feature = "app-server")]
    pub(crate) fn set_mode_atomic(
        &self,
        mode: PermissionMode,
        store: &dyn loom_session::SessionStore,
        session_id: &str,
    ) -> Result<(), LoomError> {
        let _switch_guard = self
            .mode_switch_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        store.append(
            session_id,
            EntryKind::PermissionMode {
                mode: mode.as_str().to_string(),
            },
        )?;
        let mut guard = self.state.write().unwrap_or_else(|e| e.into_inner());
        guard.mode = mode;
        guard.recompute_fingerprint();
        Ok(())
    }

    #[cfg(feature = "app-server")]
    pub(crate) fn grant_store(&self) -> Option<Arc<dyn GrantStore>> {
        self.grant_store.clone()
    }

    pub(crate) fn add_persistent_rules(
        &self,
        rules: &[PermissionRule],
    ) -> Result<Vec<PermissionRule>, LoomError> {
        let (restrictive, allows): (Vec<PermissionRule>, Vec<PermissionRule>) = rules
            .iter()
            .cloned()
            .partition(|r| !matches!(r.decision, PermissionDecision::Allow));

        if !restrictive.is_empty() {
            let mut guard = self.state.write().unwrap_or_else(|e| e.into_inner());
            for rule in &restrictive {
                if !guard.rules.contains(rule) {
                    guard.rules.push(rule.clone());
                }
            }
            guard.recompute_fingerprint();
        }

        let merged = if let Some(store) = &self.grant_store {
            store.append_rules_atomic(rules)?
        } else {
            let mut guard = self
                .state
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .rules
                .clone();
            for rule in &allows {
                if !guard.contains(rule) {
                    guard.push(rule.clone());
                }
            }
            guard
        };

        let mut guard = self.state.write().unwrap_or_else(|e| e.into_inner());
        for rule in &merged {
            if !guard.rules.contains(rule) {
                guard.rules.push(rule.clone());
            }
        }
        guard.recompute_fingerprint();
        Ok(merged)
    }

    pub(crate) fn set_rules(&self, rules: Vec<PermissionRule>) {
        let mut guard = self.state.write().unwrap_or_else(|e| e.into_inner());
        guard.rules = rules;
        guard.recompute_fingerprint();
    }

    pub(crate) fn set_mode_and_rules(&self, mode: PermissionMode, rules: Vec<PermissionRule>) {
        let mut guard = self.state.write().unwrap_or_else(|e| e.into_inner());
        guard.mode = mode;
        guard.rules = rules;
        guard.recompute_fingerprint();
    }

    pub(crate) fn policy(&self) -> RuntimePermissionPolicy {
        RuntimePermissionPolicy { live: self.clone() }
    }

    pub(crate) fn engine(&self) -> PolicyEngine {
        self.snapshot_state().build_engine()
    }

    pub(crate) fn source(&self) -> LivePermissionSource {
        LivePermissionSource(self.clone())
    }
}

/// Public read-only handle to a session's live permission policy state and
/// shared [`SessionGrantCache`].
///
/// Hosts pass this into derived subagent snapshots so mid-turn mode switches,
/// `Session` grants, and newly persisted rules take effect immediately
/// without waiting for the next `run_turn`.
#[derive(Clone)]
pub struct LivePermissionSource(LivePermissionHandle);

impl LivePermissionSource {
    /// Current effective mode on the live policy handle.
    pub fn mode(&self) -> PermissionMode {
        self.0.snapshot_state().mode
    }

    /// Current effective rule list on the live policy handle.
    pub fn rules(&self) -> Vec<PermissionRule> {
        self.0.snapshot_state().rules
    }

    /// Workspace root bound to the live policy handle.
    pub fn workspace_root(&self) -> PathBuf {
        self.0.snapshot_state().workspace_root
    }

    /// Protected path patterns bound to the live policy handle.
    pub fn protected_paths(&self) -> Vec<String> {
        self.0.snapshot_state().protected_paths
    }

    /// Current SHA-256 fingerprint binding session grants to the live policy.
    pub fn policy_fingerprint(&self) -> String {
        self.0.policy_fingerprint()
    }

    /// Shared [`SessionGrantCache`] consulted live on standard `Ask` outcomes.
    pub fn session_grants(&self) -> SessionGrantCache {
        self.0.session_grants()
    }

    /// Whether the live policy engine has an explicit matching rule for
    /// `request`.
    pub fn has_matching_rule(&self, request: &PermissionRequest) -> bool {
        self.0.engine().has_matching_rule(request)
    }

    /// Evaluate `request` against the live policy handle (mode, rules,
    /// workspace root, protected paths, read-only shell classifier, optional
    /// host [`PermissionOverlay`], and policy-fingerprinted
    /// [`SessionGrantCache`]) atomically.
    pub fn evaluate(&self, request: &PermissionRequest) -> PermissionDecision {
        self.0.policy().evaluate(request)
    }

    /// Evaluate `request` under `mode` using the live rules, workspace root,
    /// protected paths, and optional read-only shell classifier, then consult
    /// the shared [`SessionGrantCache`] (bound to the live policy fingerprint)
    /// strictly for `Ask(Standard)` outcomes.
    ///
    /// `Deny` and `Ask(UserOnce)` outcomes are never widened by session grants.
    pub fn evaluate_in_mode(
        &self,
        mode: &PermissionMode,
        request: &PermissionRequest,
    ) -> PermissionDecision {
        let state = self.0.snapshot_state();
        let mut snapshot = loom_policy::PolicySnapshot::new(mode.clone(), state.rules)
            .with_workspace_root(state.workspace_root.clone());
        if !state.protected_paths.is_empty() {
            snapshot = snapshot.with_protected_paths(state.protected_paths.iter().cloned());
        }
        if let Some(classifier) = &state.readonly_shell {
            snapshot = snapshot.with_readonly_shell_classifier(classifier.clone());
        }
        let decision = snapshot.evaluate(request);
        let (execution_scope, is_standard_ask) = match &decision {
            PermissionDecision::Ask {
                approval_mode,
                execution_scope,
                ..
            } => (
                execution_scope
                    .as_deref()
                    .or(request.execution_scope.as_deref()),
                *approval_mode == ApprovalMode::Standard,
            ),
            _ => return decision,
        };
        if !is_standard_ask {
            return decision;
        }
        let mut effective_req = request.clone();
        effective_req.mode = mode.clone();
        if self.0.session_grants.allows_with_scope(
            &effective_req,
            &snapshot,
            execution_scope,
            Some(&state.workspace_root),
            &state.protected_paths,
            &state.policy_fingerprint,
        ) {
            return PermissionDecision::Allow;
        }
        decision
    }
}

/// Live policy evaluating against [`LivePermissionHandle`] (mode, rules,
/// optional read-only shell classifier, optional host overlay, and
/// policy-fingerprinted [`SessionGrantCache`]).
#[derive(Clone)]
pub(crate) struct RuntimePermissionPolicy {
    live: LivePermissionHandle,
}

impl PermissionPolicy for RuntimePermissionPolicy {
    fn evaluate(&self, request: &PermissionRequest) -> PermissionDecision {
        let state = self.live.snapshot_state();
        let engine = state.build_engine();
        let mut effective_req = request.clone();
        effective_req.mode = state.mode.clone();
        let base = engine.evaluate(&effective_req);
        let has_rule = engine.has_matching_rule(&effective_req);
        let decision = match &self.live.overlay {
            Some(overlay) => overlay.overlay(&effective_req, base, has_rule),
            None => base,
        };
        let (execution_scope, is_standard_ask) = match &decision {
            PermissionDecision::Ask {
                approval_mode,
                execution_scope,
                ..
            } => (
                execution_scope
                    .as_deref()
                    .or(request.execution_scope.as_deref()),
                *approval_mode == ApprovalMode::Standard,
            ),
            _ => return decision,
        };
        if !is_standard_ask {
            return decision;
        }
        if self.live.session_grants.allows_with_scope(
            &effective_req,
            &engine,
            execution_scope,
            Some(&state.workspace_root),
            &state.protected_paths,
            &state.policy_fingerprint,
        ) {
            return PermissionDecision::Allow;
        }
        decision
    }
}

impl RuntimeSession {
    /// Shared [`SessionGrantCache`] consulted live on every permission check
    /// and suitable for sharing with child subagents.
    pub fn session_grants(&self) -> SessionGrantCache {
        self.live_permissions.session_grants()
    }

    /// Current SHA-256 fingerprint binding session grants to the active mode,
    /// rules, workspace root, protected paths, and classifier settings.
    pub fn policy_fingerprint(&self) -> String {
        self.live_permissions.policy_fingerprint()
    }

    /// Live [`PermissionPolicy`] reflecting mid-turn mode switches, session
    /// grants, and newly persisted rules immediately.
    pub fn live_permission_policy(&self) -> Arc<dyn PermissionPolicy> {
        Arc::new(self.live_permissions.policy())
    }

    /// Read-only live handle exposing mode, rules, classifier settings,
    /// policy fingerprint, and the shared [`SessionGrantCache`] for subagent
    /// snapshot derivation.
    pub fn live_permission_source(&self) -> LivePermissionSource {
        self.live_permissions.source()
    }

    /// Snapshot the live mode from the shared policy handle (may be ahead of
    /// `self.permission_mode` when a lock-free mid-turn switch ran).
    pub fn live_permission_mode(&self) -> PermissionMode {
        self.live_permissions.snapshot_state().mode
    }

    /// Snapshot of the active [`PolicyEngine`] (including optional read-only
    /// shell classifier) for rule preview and simulation.
    pub fn policy_engine_snapshot(&self) -> PolicyEngine {
        self.live_permissions.engine()
    }

    /// Record a one-request session grant keyed by `(policy_fingerprint,
    /// execution_scope)`. Takes effect immediately on the next tool call in
    /// the current turn and for subagents sharing this session's grant cache.
    pub fn grant_for_session(
        &self,
        request: &PermissionRequest,
        execution_scope: Option<&str>,
    ) -> bool {
        if request.approval_mode == ApprovalMode::UserOnce {
            return false;
        }
        let state = self.live_permissions.snapshot_state();
        let engine = state.build_engine();
        if matches!(
            engine.evaluate(request),
            PermissionDecision::Deny { .. }
                | PermissionDecision::Ask {
                    approval_mode: ApprovalMode::UserOnce,
                    ..
                }
        ) {
            return false;
        }
        let scope = execution_scope.or(request.execution_scope.as_deref());
        let Some(key) = SessionGrantKey::from_request_with_scope(
            request,
            Some(&state.workspace_root),
            &state.policy_fingerprint,
            scope,
        ) else {
            return false;
        };
        self.live_permissions.session_grants.insert(key);
        true
    }

    /// Record scoped `Allow` rules in the shared [`SessionGrantCache`] keyed by
    /// `(policy_fingerprint, execution_scope)`. Takes effect immediately on the
    /// next tool call in the active turn and for subagents sharing the cache.
    pub fn grant_session_rules(&self, rules: &[PermissionRule], execution_scope: Option<&str>) {
        let fingerprint = self.live_permissions.policy_fingerprint();
        for rule in rules {
            if matches!(rule.decision, PermissionDecision::Allow) {
                self.live_permissions.session_grants.insert_rule(
                    rule.clone(),
                    execution_scope,
                    &fingerprint,
                );
            }
        }
    }

    /// Persist `rules` via the configured [`GrantStore`] (when wired) and
    /// update the live in-memory policy immediately.
    ///
    /// Restrictive (`Deny`/`Ask`) rules publish to the live policy BEFORE the
    /// disk write (fail-closed); `Allow` rules publish only AFTER the disk
    /// write succeeds.
    pub fn record_persistent_grants(
        &mut self,
        rules: &[PermissionRule],
    ) -> Result<Vec<PermissionRule>, LoomError> {
        self.live_permissions.add_persistent_rules(rules)
    }

    /// Switch the active permission mode atomically on the live policy handle
    /// (taking effect immediately on subsequent tool calls without aborting or
    /// requiring an idle turn) and persist `EntryKind::PermissionMode` on the
    /// active branch.
    pub(crate) fn set_permission_mode_live(
        &mut self,
        mode: PermissionMode,
    ) -> Result<(), LoomError> {
        if !self.is_valid_permission_mode(mode.as_str()) {
            return Err(LoomError::config(format!(
                "unknown permission mode: {}",
                mode.as_str()
            )));
        }
        let previous = self.live_permission_mode();
        self.permission_mode = mode.clone();
        self.live_permissions.set_mode(mode.clone());
        if let Err(error) = self.rebuild_agent() {
            self.permission_mode = previous.clone();
            self.live_permissions.set_mode(previous);
            return Err(error);
        }
        if let Err(error) = self.store.append(
            &self.session_id,
            EntryKind::PermissionMode {
                mode: mode.as_str().to_string(),
            },
        ) {
            self.permission_mode = previous.clone();
            self.live_permissions.set_mode(previous);
            let _ = self.rebuild_agent();
            return Err(error);
        }
        Ok(())
    }

    pub(crate) fn restore_default_permission_mode(&mut self) {
        let default_mode = self
            .hook_config
            .permissions
            .default_mode
            .as_deref()
            .unwrap_or(PermissionMode::DEFAULT)
            .trim();
        if let Ok(config_mode) = self
            .config
            .resolved_permission_mode_with_custom(default_mode, &self.custom_permission_modes)
        {
            self.permission_mode = config_mode.clone();
            self.live_permissions.set_mode(config_mode);
        }
    }

    pub(crate) fn restore_permission_mode_from_session(&mut self, session: &loom_session::Session) {
        if let Ok(Some(mode_name)) = loom_session::latest_permission_mode(session)
            && self.is_valid_permission_mode(&mode_name)
        {
            let mode = PermissionMode::new(mode_name);
            self.permission_mode = mode.clone();
            self.live_permissions.set_mode(mode);
        } else {
            self.restore_default_permission_mode();
        }
    }
}

pub(crate) struct HostToolPolicy<'a> {
    pub(crate) inner: &'a dyn ToolOverlayPolicy,
    pub(crate) config: &'a RuntimeConfig,
}

impl ToolOverlayPolicy for HostToolPolicy<'_> {
    fn allow_external(&self, name: &str, origin: &ToolOrigin) -> bool {
        self.inner.allow_external(name, origin)
    }

    fn allow_replace_base(&self, name: &str, origin: &ToolOrigin) -> bool {
        self.inner.allow_replace_base(name, origin)
    }

    fn is_disabled(&self, name: &str) -> bool {
        self.config.is_tool_disabled(name) || self.inner.is_disabled(name)
    }
}

pub(crate) fn tool_names_from_definitions(definitions: &[ToolDefinition]) -> Vec<String> {
    definitions
        .iter()
        .map(|definition| definition.name.clone())
        .collect()
}

pub(crate) fn is_allowed_permission_mode(mode: &str, custom_modes: &[String]) -> bool {
    let trimmed = mode.trim();
    loom_core::PermissionMode::BUILTIN_MODES.contains(&trimmed)
        || custom_modes.iter().any(|custom| custom.trim() == trimmed)
}

pub(crate) fn session_scope(
    session_id: &str,
    workspace: &std::path::Path,
    config_dir: Option<&std::path::Path>,
    resolved: &crate::catalog::ResolvedModel,
    permission_mode: &PermissionMode,
    trigger: &str,
    metadata: std::collections::BTreeMap<String, serde_json::Value>,
) -> loom_ext::abi::AbiExecutionScope {
    let mut scope = loom_ext::abi::AbiExecutionScope::root(session_id)
        .with_model(resolved.model.clone())
        .with_trigger(trigger.to_string())
        .with_host_metadata("provider", resolved.provider.clone())
        .with_host_metadata("permission_mode", permission_mode.as_str().to_string());
    if !workspace.as_os_str().is_empty() {
        scope = scope.with_workspace(workspace.to_path_buf());
    }
    if let Some(dir) = config_dir
        && !dir.as_os_str().is_empty()
    {
        scope = scope.with_host_metadata("config_dir", dir.to_string_lossy().into_owned());
    }
    for (key, value) in metadata {
        scope = scope.with_host_metadata(key, value);
    }
    scope
}
