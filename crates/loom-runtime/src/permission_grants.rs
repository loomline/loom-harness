//! Atomic monotonic grant persistence, session-scoped approval cache, and
//! metadata-only approval audit observer contracts.
//!
//! No default paths, permission modes, or app-specific assumptions live here;
//! hosts supply the backing [`GrantStore`], optional [`ApprovalAuditObserver`],
//! and workspace root.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use loom_core::{
    ApprovalAuditEvent, ApprovalMode, ErrorKind, LoomError, PermissionDecision, PermissionPolicy,
    PermissionRequest,
};
use loom_policy::{PermissionRule, PolicyEngine, is_protected_path, resolve_path_with_symlinks};
use serde::{Deserialize, Serialize};

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

/// Metadata-only observer receiving [`ApprovalAuditEvent`] records for
/// approval decisions, suspension resumes, and privileged non-tool actions.
pub trait ApprovalAuditObserver: Send + Sync {
    fn on_approval_audit(&self, event: &ApprovalAuditEvent);
}

/// Persistent storage contract for monotonic permission grant rules.
pub trait GrantStore: Send + Sync {
    /// Load currently persisted grant rules. Missing backing files return an
    /// empty `Vec`.
    fn load_rules(&self) -> Result<Vec<PermissionRule>, LoomError>;

    /// Atomically validate, merge, deduplicate, and persist `rules` on top of
    /// existing rules. Existing `Deny` and `Ask` rules are never removed or
    /// weakened. Returns the merged rule set on success.
    fn append_rules_atomic(
        &self,
        rules: &[PermissionRule],
    ) -> Result<Vec<PermissionRule>, LoomError>;
}

fn rule_selector(rule: &PermissionRule) -> (&str, Option<&str>, Option<&str>, Option<&str>) {
    (
        rule.tool.as_str(),
        rule.command.as_deref(),
        rule.path.as_deref(),
        rule.workdir.as_deref(),
    )
}

fn is_non_empty_scoped_pattern(value: Option<&str>) -> bool {
    let Some(raw) = value.map(str::trim) else {
        return false;
    };
    !raw.is_empty() && raw != "*" && raw != "**" && raw != "**/*"
}

/// Validate monotonicity and reject empty, wildcard, or unscoped `Allow` rules
/// before anything is persisted.
pub(crate) fn validate_grant_rules(
    existing: &[PermissionRule],
    incoming: &[PermissionRule],
) -> Result<(), LoomError> {
    for rule in incoming {
        if rule.tool.trim().is_empty() {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "grant rule tool name must not be empty",
            )
            .with_retryable(false));
        }
        if matches!(rule.decision, PermissionDecision::Allow) {
            if rule.tool.trim() == "*" {
                return Err(LoomError::new(
                    ErrorKind::Permission,
                    "grant cannot create a wildcard tool-wide allow rule",
                )
                .with_retryable(false));
            }
            let has_command = is_non_empty_scoped_pattern(rule.command.as_deref());
            let has_path = is_non_empty_scoped_pattern(rule.path.as_deref());
            if !has_command && !has_path {
                return Err(LoomError::new(
                    ErrorKind::Permission,
                    format!(
                        "grant for tool `{}` must specify a non-wildcard command or path scope",
                        rule.tool
                    ),
                )
                .with_retryable(false));
            }
            let incoming_sel = rule_selector(rule);
            for prev in existing {
                if !matches!(prev.decision, PermissionDecision::Allow)
                    && rule_selector(prev) == incoming_sel
                {
                    return Err(LoomError::new(
                        ErrorKind::Permission,
                        format!(
                            "grant for tool `{}` cannot weaken or override an existing deny/ask rule",
                            rule.tool
                        ),
                    )
                    .with_retryable(false));
                }
            }
        }
    }
    Ok(())
}

/// Merge incoming rules onto `existing`, preserving every existing rule
/// verbatim (including all `Deny` and `Ask` rules) and deduplicating exact
/// matches.
fn merge_monotonic_rules(
    existing: &[PermissionRule],
    incoming: &[PermissionRule],
) -> Result<Vec<PermissionRule>, LoomError> {
    validate_grant_rules(existing, incoming)?;
    let mut merged = existing.to_vec();
    for rule in incoming {
        if !merged.contains(rule) {
            merged.push(rule.clone());
        }
    }
    for prev in existing {
        if !matches!(prev.decision, PermissionDecision::Allow) && !merged.contains(prev) {
            return Err(LoomError::new(
                ErrorKind::Internal,
                "monotonic grant invariant violated: existing deny/ask rule missing after merge",
            )
            .with_retryable(false));
        }
    }
    Ok(merged)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct GrantFileEnvelope {
    version: u32,
    rules: Vec<PermissionRule>,
}

const GRANT_FILE_VERSION: u32 = 1;

fn lock_path_for(path: &Path) -> PathBuf {
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "grants".to_string());
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    parent.join(format!(".{file_name}.lock"))
}

fn read_rules_from_file(path: &Path) -> Result<Vec<PermissionRule>, LoomError> {
    let raw = match fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => {
            return Err(LoomError::new(
                ErrorKind::Config,
                format!("failed to read grant store `{}`: {err}", path.display()),
            )
            .with_retryable(false));
        }
    };
    if raw.trim().is_empty() {
        return Ok(Vec::new());
    }
    let envelope: GrantFileEnvelope = serde_json::from_str(&raw).map_err(|err| {
        LoomError::new(
            ErrorKind::InvalidRequest,
            format!("failed to parse grant store `{}`: {err}", path.display()),
        )
        .with_retryable(false)
    })?;
    if envelope.version != GRANT_FILE_VERSION {
        return Err(LoomError::new(
            ErrorKind::InvalidRequest,
            format!(
                "unsupported grant store version {} in `{}`",
                envelope.version,
                path.display()
            ),
        )
        .with_retryable(false));
    }
    Ok(envelope.rules)
}

fn atomic_write_synced(target: &Path, bytes: &[u8]) -> Result<(), LoomError> {
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = target
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "grants".to_string());
    let pid = std::process::id();
    let (tmp_path, mut file) = loop {
        let seq = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".{file_name}.tmp-{pid}-{seq}"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => break (candidate, file),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(LoomError::new(
                    ErrorKind::Config,
                    format!(
                        "failed to create temp grant file `{}`: {err}",
                        candidate.display()
                    ),
                )
                .with_retryable(false));
            }
        }
    };

    let write_res = (|| -> std::io::Result<()> {
        file.write_all(bytes)?;
        file.sync_data()?;
        drop(file);
        fs::rename(&tmp_path, target)?;
        if let Ok(dir) = File::open(parent) {
            let _ = dir.sync_all();
        }
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(LoomError::new(
            ErrorKind::Config,
            format!(
                "failed to persist grant store `{}`: {err}",
                target.display()
            ),
        )
        .with_retryable(false));
    }
    Ok(())
}

/// File-locked, atomically persisted, monotonic [`GrantStore`].
pub struct FileGrantStore {
    path: PathBuf,
    in_process_lock: Mutex<()>,
}

impl FileGrantStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            in_process_lock: Mutex::new(()),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn acquire_file_lock(&self) -> Result<File, LoomError> {
        if let Some(parent) = self.path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|err| {
                LoomError::new(
                    ErrorKind::Config,
                    format!(
                        "failed to create grant store directory `{}`: {err}",
                        parent.display()
                    ),
                )
                .with_retryable(false)
            })?;
        }
        let lock_path = lock_path_for(&self.path);
        let lock_file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|err| {
                LoomError::new(
                    ErrorKind::Config,
                    format!(
                        "failed to open grant lock file `{}`: {err}",
                        lock_path.display()
                    ),
                )
                .with_retryable(false)
            })?;
        lock_file.lock().map_err(|err| {
            LoomError::new(
                ErrorKind::Config,
                format!(
                    "failed to lock grant store `{}`: {err}",
                    lock_path.display()
                ),
            )
            .with_retryable(false)
        })?;
        Ok(lock_file)
    }
}

impl GrantStore for FileGrantStore {
    fn load_rules(&self) -> Result<Vec<PermissionRule>, LoomError> {
        let _guard = self
            .in_process_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _file_lock = if self.path.exists() {
            Some(self.acquire_file_lock()?)
        } else {
            None
        };
        read_rules_from_file(&self.path)
    }

    fn append_rules_atomic(
        &self,
        rules: &[PermissionRule],
    ) -> Result<Vec<PermissionRule>, LoomError> {
        let _guard = self
            .in_process_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _file_lock = self.acquire_file_lock()?;
        let existing = read_rules_from_file(&self.path)?;
        let merged = merge_monotonic_rules(&existing, rules)?;
        let envelope = GrantFileEnvelope {
            version: GRANT_FILE_VERSION,
            rules: merged.clone(),
        };
        let bytes = serde_json::to_vec_pretty(&envelope).map_err(|err| {
            LoomError::new(
                ErrorKind::Internal,
                format!("failed to serialize grant store: {err}"),
            )
            .with_retryable(false)
        })?;
        atomic_write_synced(&self.path, &bytes)?;
        Ok(merged)
    }
}

#[derive(Default)]
struct MemoryGrantStoreState {
    rules: Vec<PermissionRule>,
    fail_with: Option<LoomError>,
}

/// In-memory [`GrantStore`] for tests and secondary hosts, enforcing the same
/// monotonicity checks as [`FileGrantStore`] and supporting failure injection.
#[derive(Clone, Default)]
pub struct MemoryGrantStore {
    state: Arc<Mutex<MemoryGrantStoreState>>,
}

impl MemoryGrantStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_rules(rules: Vec<PermissionRule>) -> Self {
        Self {
            state: Arc::new(Mutex::new(MemoryGrantStoreState {
                rules,
                fail_with: None,
            })),
        }
    }

    pub fn set_failure(&self, error: Option<LoomError>) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .fail_with = error;
    }
}

impl GrantStore for MemoryGrantStore {
    fn load_rules(&self) -> Result<Vec<PermissionRule>, LoomError> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(err) = &state.fail_with {
            return Err(err.clone());
        }
        Ok(state.rules.clone())
    }

    fn append_rules_atomic(
        &self,
        rules: &[PermissionRule],
    ) -> Result<Vec<PermissionRule>, LoomError> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(err) = &state.fail_with {
            return Err(err.clone());
        }
        let merged = merge_monotonic_rules(&state.rules, rules)?;
        state.rules = merged.clone();
        Ok(merged)
    }
}

/// Coordinates atomic grant persistence with in-memory rule state.
///
/// Always persists via [`GrantStore::append_rules_atomic`] first; if
/// persistence fails, in-memory rules remain unchanged.
pub struct GrantRecorder {
    store: Arc<dyn GrantStore>,
    in_memory: Arc<Mutex<Vec<PermissionRule>>>,
}

impl GrantRecorder {
    pub fn new(store: Arc<dyn GrantStore>, initial_rules: Vec<PermissionRule>) -> Self {
        Self {
            store,
            in_memory: Arc::new(Mutex::new(initial_rules)),
        }
    }

    pub fn from_store(store: Arc<dyn GrantStore>) -> Result<Self, LoomError> {
        let initial = store.load_rules()?;
        Ok(Self::new(store, initial))
    }

    pub fn record(&self, rules: &[PermissionRule]) -> Result<Vec<PermissionRule>, LoomError> {
        let merged = self.store.append_rules_atomic(rules)?;
        *self.in_memory.lock().unwrap_or_else(|e| e.into_inner()) = merged.clone();
        Ok(merged)
    }

    pub fn load_from_store(&self) -> Result<Vec<PermissionRule>, LoomError> {
        let loaded = self.store.load_rules()?;
        *self.in_memory.lock().unwrap_or_else(|e| e.into_inner()) = loaded.clone();
        Ok(loaded)
    }

    pub fn rules(&self) -> Vec<PermissionRule> {
        self.in_memory
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

/// Precise cache key for an in-memory session-scoped approval grant.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SessionGrantKey {
    pub tool_name: String,
    pub canonical_command: Option<Vec<String>>,
    pub cwd: Option<PathBuf>,
    pub resolved_paths: Vec<PathBuf>,
    pub extension_generation: Option<u64>,
    pub policy_fingerprint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_scope: Option<String>,
}

fn canonical_resolved_path(raw: &str, workspace_root: Option<&Path>) -> PathBuf {
    let p = Path::new(raw);
    let joined = if p.is_absolute() {
        p.to_path_buf()
    } else if let Some(root) = workspace_root {
        root.join(p)
    } else {
        p.to_path_buf()
    };
    resolve_path_with_symlinks(&joined)
}

fn workdir_is_outside(raw_workdir: &str, workspace_root: &Path) -> bool {
    let canon_ws = resolve_path_with_symlinks(workspace_root);
    let canon_wd = canonical_resolved_path(raw_workdir, Some(workspace_root));
    !canon_wd.starts_with(&canon_ws)
}

impl SessionGrantKey {
    /// Derive a bounded key from `request`, or return `None` when the request
    /// has neither a command nor a path argument (preventing tool-wide session
    /// grants).
    pub fn from_request(
        request: &PermissionRequest,
        workspace_root: Option<&Path>,
        policy_fingerprint: impl Into<String>,
    ) -> Option<Self> {
        Self::from_request_with_scope(
            request,
            workspace_root,
            policy_fingerprint,
            request.execution_scope.as_deref(),
        )
    }

    pub fn from_request_with_scope(
        request: &PermissionRequest,
        workspace_root: Option<&Path>,
        policy_fingerprint: impl Into<String>,
        execution_scope: Option<&str>,
    ) -> Option<Self> {
        let mut canonical_command: Option<Vec<String>> = None;
        if let Some(cmd_key) = request.annotations.shell_command_arg.as_deref()
            && let Some(cmd) = request.arguments.get(cmd_key).and_then(|v| v.as_str())
        {
            let segments = loom_policy::split_compound_commands(cmd).ok()?;
            if segments.is_empty() {
                return None;
            }
            let mut tokens = Vec::new();
            for (idx, seg) in segments.iter().enumerate() {
                if idx > 0 {
                    tokens.push("&&".to_string());
                }
                tokens.extend(seg.iter().cloned());
            }
            canonical_command = Some(tokens);
        }

        let cwd = if let Some(wd_key) = request.annotations.workdir_arg.as_deref()
            && let Some(wd) = request
                .arguments
                .get(wd_key)
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
        {
            Some(canonical_resolved_path(wd, workspace_root))
        } else {
            workspace_root.map(resolve_path_with_symlinks)
        };

        let mut resolved_paths = Vec::new();
        let path_key = request.annotations.path_arg.as_deref().unwrap_or("path");
        if let Some(raw_path) = request
            .arguments
            .get(path_key)
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
        {
            resolved_paths.push(canonical_resolved_path(raw_path, workspace_root));
        }
        resolved_paths.sort();
        resolved_paths.dedup();

        if canonical_command.is_none() && resolved_paths.is_empty() {
            return None;
        }

        Some(Self {
            tool_name: request.tool_name.clone(),
            canonical_command,
            cwd,
            resolved_paths,
            extension_generation: request.extension_generation,
            policy_fingerprint: policy_fingerprint.into(),
            execution_scope: execution_scope.map(str::to_string),
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
struct SessionScopedRule {
    rule: PermissionRule,
    policy_fingerprint: String,
    execution_scope: Option<String>,
}

#[derive(Default)]
struct SessionGrantCacheState {
    keys: HashSet<SessionGrantKey>,
    rules: Vec<SessionScopedRule>,
}

/// In-memory session-scoped approval cache keyed by `(policy_fingerprint,
/// execution_scope)` plus request identity or scoped prefix rules.
///
/// Never overrides a current policy `Deny` decision, never bypasses
/// `ApprovalMode::UserOnce`, never authorizes a protected path write, and never
/// authorizes an outside-workspace `workdir` escalation.
#[derive(Clone, Default)]
pub struct SessionGrantCache {
    state: Arc<Mutex<SessionGrantCacheState>>,
}

impl SessionGrantCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&self, key: SessionGrantKey) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .keys
            .insert(key);
    }

    /// Insert a scoped `Allow` rule (for example `cargo test *`) valid for
    /// this session only while `(policy_fingerprint, execution_scope)` matches.
    pub fn insert_rule(
        &self,
        rule: PermissionRule,
        execution_scope: Option<&str>,
        policy_fingerprint: impl Into<String>,
    ) {
        if !matches!(rule.decision, PermissionDecision::Allow) {
            return;
        }
        let entry = SessionScopedRule {
            rule,
            policy_fingerprint: policy_fingerprint.into(),
            execution_scope: execution_scope.map(str::to_string),
        };
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.rules.contains(&entry) {
            guard.rules.push(entry);
        }
    }

    pub fn rule_count(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .rules
            .len()
    }

    pub fn len(&self) -> usize {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.keys.len() + guard.rules.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn clear(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.keys.clear();
        guard.rules.clear();
    }

    pub fn allows(
        &self,
        request: &PermissionRequest,
        current_policy: &dyn PermissionPolicy,
        workspace_root: Option<&Path>,
        protected_paths: &[String],
        policy_fingerprint: &str,
    ) -> bool {
        self.allows_with_scope(
            request,
            current_policy,
            request.execution_scope.as_deref(),
            workspace_root,
            protected_paths,
            policy_fingerprint,
        )
    }

    pub fn allows_with_scope(
        &self,
        request: &PermissionRequest,
        current_policy: &dyn PermissionPolicy,
        execution_scope: Option<&str>,
        workspace_root: Option<&Path>,
        protected_paths: &[String],
        policy_fingerprint: &str,
    ) -> bool {
        if request.approval_mode == ApprovalMode::UserOnce {
            return false;
        }
        let decision = current_policy.evaluate(request);
        if matches!(decision, PermissionDecision::Deny { .. })
            || matches!(
                decision,
                PermissionDecision::Ask {
                    approval_mode: ApprovalMode::UserOnce,
                    ..
                }
            )
        {
            return false;
        }
        if let Some(ws) = workspace_root
            && let Some(wd_key) = request.annotations.workdir_arg.as_deref()
            && let Some(wd) = request
                .arguments
                .get(wd_key)
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
            && workdir_is_outside(wd, ws)
        {
            return false;
        }
        let is_mutating = !request.is_read_only && !request.annotations.read_only_hint;
        if is_mutating {
            let path_key = request.annotations.path_arg.as_deref().unwrap_or("path");
            if let Some(raw_path) = request
                .arguments
                .get(path_key)
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                && is_protected_path(raw_path, workspace_root, protected_paths)
            {
                return false;
            }
        }
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(key) = SessionGrantKey::from_request_with_scope(
            request,
            workspace_root,
            policy_fingerprint,
            execution_scope,
        ) && guard.keys.contains(&key)
        {
            return true;
        }
        let matching_rules: Vec<PermissionRule> = guard
            .rules
            .iter()
            .filter(|entry| {
                entry.policy_fingerprint == policy_fingerprint
                    && entry.execution_scope.as_deref() == execution_scope
            })
            .map(|entry| entry.rule.clone())
            .collect();
        drop(guard);
        if matching_rules.is_empty() {
            return false;
        }
        let mut eval_req = request.clone();
        eval_req.mode = loom_core::PermissionMode::new(loom_core::PermissionMode::DONT_ASK);
        eval_req.is_read_only = false;
        eval_req.annotations.read_only_hint = false;
        let mut engine = PolicyEngine::with_rules(
            loom_core::PermissionMode::new(loom_core::PermissionMode::DONT_ASK),
            matching_rules,
        );
        if let Some(ws) = workspace_root {
            engine = engine.with_workspace_root(ws.to_path_buf());
        }
        if !protected_paths.is_empty() {
            engine = engine.with_protected_paths(protected_paths.iter().cloned());
        }
        matches!(engine.evaluate(&eval_req), PermissionDecision::Allow)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use loom_core::{PermissionMode, ToolAnnotations};
    use loom_policy::{PolicyEngine, RuleSource};
    use serde_json::json;

    #[test]
    fn file_grant_store_is_atomic_monotonic_and_deduplicates() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("grants.json");
        let store = FileGrantStore::new(&path);

        let deny = PermissionRule::new("bash", PermissionDecision::deny("no rm"))
            .with_command("rm *")
            .with_source(RuleSource::User);
        let allow_test = PermissionRule::new("bash", PermissionDecision::allow())
            .with_command("cargo test")
            .with_source(RuleSource::Grant);

        let merged = store
            .append_rules_atomic(&[deny.clone(), allow_test.clone()])
            .unwrap();
        assert_eq!(merged.len(), 2);

        // Deduplicates repeated append.
        let merged = store.append_rules_atomic(&[allow_test]).unwrap();
        assert_eq!(merged.len(), 2);

        // Rejects weakening an existing deny rule with the same selector.
        let weaken = PermissionRule::new("bash", PermissionDecision::allow())
            .with_command("rm *")
            .with_source(RuleSource::Grant);
        assert!(store.append_rules_atomic(&[weaken]).is_err());

        // Rejects wildcard tool-wide and unscoped allow rules.
        let wildcard = PermissionRule::new("*", PermissionDecision::allow()).with_command("ls");
        assert!(store.append_rules_atomic(&[wildcard]).is_err());
        let unscoped = PermissionRule::new("custom_tool", PermissionDecision::allow());
        assert!(store.append_rules_atomic(&[unscoped]).is_err());

        // Original deny rule remains intact on disk.
        let loaded = store.load_rules().unwrap();
        assert_eq!(loaded.len(), 2);
        assert!(loaded.contains(&deny));
    }

    #[test]
    fn grant_recorder_leaves_in_memory_unchanged_on_store_failure() {
        let initial = vec![
            PermissionRule::new("bash", PermissionDecision::allow()).with_command("cargo check"),
        ];
        let store = Arc::new(MemoryGrantStore::with_rules(initial.clone()));
        store.set_failure(Some(LoomError::new(ErrorKind::Config, "disk full")));
        let recorder = GrantRecorder::new(store, initial.clone());

        let new_rule =
            PermissionRule::new("bash", PermissionDecision::allow()).with_command("cargo test");
        assert!(recorder.record(&[new_rule]).is_err());
        assert_eq!(recorder.rules(), initial);
    }

    #[test]
    fn session_grant_cache_blocks_deny_and_outside_workdir_escalation() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        let outside = dir.path().join("outside");
        fs::create_dir_all(&ws).unwrap();
        fs::create_dir_all(&outside).unwrap();

        let shell = ToolAnnotations::default()
            .with_shell_command_arg("command")
            .with_workdir_arg("workdir");
        let ws_req = PermissionRequest::new(
            "c1",
            "bash",
            json!({"command": "cat foo"}),
            PermissionMode::new(PermissionMode::DEFAULT),
            false,
        )
        .with_annotations(shell.clone());

        let cache = SessionGrantCache::new();
        let key = SessionGrantKey::from_request(&ws_req, Some(&ws), "fp-1").unwrap();
        cache.insert(key);

        let allow_policy = PolicyEngine::new(PermissionMode::new(PermissionMode::DEFAULT))
            .with_workspace_root(&ws);
        assert!(cache.allows(&ws_req, &allow_policy, Some(&ws), &[], "fp-1"));
        assert!(!cache.allows(&ws_req, &allow_policy, Some(&ws), &[], "fp-2"));

        // Outside-workspace workdir must not reuse workspace session grant.
        let esc_req = PermissionRequest::new(
            "c2",
            "bash",
            json!({"command": "cat foo", "workdir": outside.to_string_lossy()}),
            PermissionMode::new(PermissionMode::DEFAULT),
            false,
        )
        .with_annotations(shell.clone());
        assert!(!cache.allows(&esc_req, &allow_policy, Some(&ws), &[], "fp-1"));

        // Policy deny always overrides a cached session grant.
        let deny_policy = PolicyEngine::new(PermissionMode::new(PermissionMode::DEFAULT))
            .with_workspace_root(&ws)
            .with_rule(
                PermissionRule::new("bash", PermissionDecision::deny("blocked"))
                    .with_command("cat foo"),
            );
        assert!(!cache.allows(&ws_req, &deny_policy, Some(&ws), &[], "fp-1"));
    }
}
