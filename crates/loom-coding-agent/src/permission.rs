use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

use loom_core::{PermissionDecision, PermissionMode, PermissionPolicy, PermissionRequest};
use loom_policy::{
    NarrowedPolicy, PermissionRule, PolicyEngine, PolicySnapshot, intersect_decisions,
};

const PLAN_WRITE_DENIED: &str =
    "plan mode is read-only; only files under the session plans directory may be modified";
/// Upper bound on plan bytes embedded in the system prompt.
pub const PLAN_MAX_BYTES: usize = 64 * 1024;

#[cfg(test)]
pub(crate) use loom_runtime::always_allow_rule;
pub(crate) use loom_runtime::scoped_always_allow_rules_checked;

/// Default authority-bearing protected path patterns for `loom-coding-agent`:
/// `.git`, `.loom`, and the host's user config directory when known.
pub fn coding_protected_paths(config_dir: Option<&Path>) -> Vec<String> {
    let mut paths = vec![
        ".git".to_string(),
        ".git/**".to_string(),
        "**/.git".to_string(),
        "**/.git/**".to_string(),
        ".loom".to_string(),
        ".loom/**".to_string(),
        "**/.loom".to_string(),
        "**/.loom/**".to_string(),
    ];
    if let Some(dir) = config_dir {
        let normalized = dir.to_string_lossy().replace('\\', "/");
        let trimmed = normalized.trim_end_matches('/');
        if !trimmed.is_empty() {
            paths.push(trimmed.to_string());
            paths.push(format!("{trimmed}/**"));
        }
    }
    paths
}

fn is_loom_state_pattern_for(
    pattern: &str,
    workspace_root: Option<&Path>,
    config_dir: Option<&Path>,
) -> bool {
    if matches!(pattern, ".loom" | ".loom/**" | "**/.loom" | "**/.loom/**") {
        return true;
    }
    let Some(ws) = workspace_root else {
        return false;
    };
    let worktrees_dir = crate::config::workspace_layout_for(ws, config_dir)
        .state_dir()
        .join("worktrees");
    let wt_norm = normalize_lexical(&absolutize(&worktrees_dir))
        .to_string_lossy()
        .replace('\\', "/");
    let base = pattern
        .strip_suffix("/**")
        .unwrap_or(pattern)
        .trim_end_matches('/');
    !base.is_empty() && (wt_norm == base || wt_norm.starts_with(&format!("{base}/")))
}

/// Result of checking whether a mutating path targets an owned child worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChildWorktreeAccess {
    /// Path does not target a child worktree owned by the caller.
    NotOwned,
    /// Child is owned by the caller and not currently `Running`.
    Allowed { child_session_id: String },
    /// Child is owned by the caller and currently `Running`; concurrent parent
    /// writes must be blocked to avoid clobbering the child's workspace.
    ConflictRunning { child_session_id: String },
}

/// Resolver supplied by [`crate::subagent::SubagentHost`] to exempt active
/// owned child worktrees from `.loom/**` protection and block concurrent
/// parent writes while the child is running.
pub type ChildWorktreeAccessHook = Arc<dyn Fn(&str) -> ChildWorktreeAccess + Send + Sync>;

/// If `raw_path` lexically resolves inside `<state_dir>/worktrees/<child_id>`
/// without symlinks escaping the worktree and without targeting nested
/// `.git` or `.loom` metadata inside the worktree, returns `Some(child_id)`.
pub fn resolve_child_worktree_id(workspace_root: &Path, raw_path: &str) -> Option<String> {
    resolve_child_worktree_id_with_config_dir(workspace_root, None, raw_path)
}

/// Variant of [`resolve_child_worktree_id`] using an explicit `config_dir` so
/// managed state isolation honors `SessionOptions::with_config_dir`.
pub fn resolve_child_worktree_id_with_config_dir(
    workspace_root: &Path,
    config_dir: Option<&Path>,
    raw_path: &str,
) -> Option<String> {
    let ws = normalize_lexical(&absolutize(workspace_root));
    let state_dir = normalize_lexical(&absolutize(
        &crate::config::workspace_layout_for(&ws, config_dir).state_dir(),
    ));
    let worktrees_dir = state_dir.join("worktrees");
    let resolved = resolve_argument_path(&ws, raw_path);
    let relative = resolved.strip_prefix(&worktrees_dir).ok()?;
    let mut components = relative.components();
    let child_id = match components.next()? {
        Component::Normal(part) => part.to_str()?.to_string(),
        _ => return None,
    };
    let symlink_root = if worktrees_dir.starts_with(&ws) {
        &ws
    } else {
        &state_dir
    };
    if child_id.is_empty()
        || is_symlink_entry(&state_dir)
        || is_symlink_entry(&worktrees_dir)
        || raw_path_contains_symlink(symlink_root, &ws, raw_path)
        || path_contains_symlink(symlink_root, &resolved)
    {
        return None;
    }
    // Keep nested `.git` and `.loom` inside a child worktree protected.
    for comp in components {
        if let Component::Normal(part) = comp
            && (part == ".git" || part == ".loom")
        {
            return None;
        }
    }
    let unnormalized = unnormalized_argument_path(&ws, raw_path);
    let canonical_target = loom_policy::try_resolve_path_with_symlinks(&unnormalized).ok()?;
    let canonical_child_wt =
        loom_policy::try_resolve_path_with_symlinks(&worktrees_dir.join(&child_id)).ok()?;
    let canonical_rel = canonical_target.strip_prefix(&canonical_child_wt).ok()?;
    for comp in canonical_rel.components() {
        if let Component::Normal(part) = comp
            && (part == ".git" || part == ".loom")
        {
            return None;
        }
    }
    Some(child_id)
}

fn canonical_child_worktree_id(
    workspace_root: &Path,
    config_dir: Option<&Path>,
    raw_path: &str,
) -> Option<String> {
    let ws = normalize_lexical(&absolutize(workspace_root));
    let state_dir = normalize_lexical(&absolutize(
        &crate::config::workspace_layout_for(&ws, config_dir).state_dir(),
    ));
    let worktrees_dir = state_dir.join("worktrees");
    let unnormalized = unnormalized_argument_path(&ws, raw_path);
    let canonical_target = loom_policy::try_resolve_path_with_symlinks(&unnormalized).ok()?;
    let canonical_wt_dir = loom_policy::try_resolve_path_with_symlinks(&worktrees_dir).ok()?;
    let relative = canonical_target.strip_prefix(&canonical_wt_dir).ok()?;
    let child_id = match relative.components().next()? {
        Component::Normal(part) => part.to_str()?.to_string(),
        _ => return None,
    };
    (!child_id.is_empty()).then_some(child_id)
}

fn request_is_mutating(request: &PermissionRequest) -> bool {
    !request.is_read_only && !request.annotations.read_only_hint
}

fn request_target_path(request: &PermissionRequest) -> Option<&str> {
    let path_key = request.annotations.path_arg.as_deref().unwrap_or("path");
    request
        .arguments
        .get(path_key)
        .and_then(|value| value.as_str())
        .filter(|value| !value.is_empty())
}

/// Evaluate the worktree conflict/exemption check for a mutating request.
pub(crate) fn check_child_worktree_access_with_config_dir(
    workspace_root: Option<&Path>,
    config_dir: Option<&Path>,
    hook: Option<&ChildWorktreeAccessHook>,
    request: &PermissionRequest,
) -> ChildWorktreeAccess {
    if !request_is_mutating(request) {
        return ChildWorktreeAccess::NotOwned;
    }
    let (Some(ws), Some(hook), Some(raw_path)) =
        (workspace_root, hook, request_target_path(request))
    else {
        return ChildWorktreeAccess::NotOwned;
    };
    if let Some(child_id) = resolve_child_worktree_id_with_config_dir(ws, config_dir, raw_path) {
        return hook(&child_id);
    }
    // Even when confinement refuses to grant the `.loom` exemption, still
    // resolve the canonical target so a symlink pointing into a running child
    // worktree cannot downgrade `ConflictRunning` to Ask/Allow.
    if let Some(canonical_child_id) = canonical_child_worktree_id(ws, config_dir, raw_path)
        && let conflict @ ChildWorktreeAccess::ConflictRunning { .. } = hook(&canonical_child_id)
    {
        return conflict;
    }
    ChildWorktreeAccess::NotOwned
}

pub(crate) fn worktree_conflict_denial(child_session_id: &str) -> PermissionDecision {
    PermissionDecision::deny(format!(
        "cannot write to child worktree `{child_session_id}` while child is running"
    ))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn evaluate_child_worktree_overlay(
    workspace_root: &Path,
    config_dir: Option<&Path>,
    hook: &ChildWorktreeAccessHook,
    mode: &PermissionMode,
    rules: &[PermissionRule],
    protected_paths: &[String],
    request: &PermissionRequest,
    base: PermissionDecision,
) -> PermissionDecision {
    match check_child_worktree_access_with_config_dir(
        Some(workspace_root),
        config_dir,
        Some(hook),
        request,
    ) {
        ChildWorktreeAccess::ConflictRunning { child_session_id } => {
            worktree_conflict_denial(&child_session_id)
        }
        ChildWorktreeAccess::Allowed { .. } => evaluate_protected_without_loom_with_config_dir(
            mode,
            rules,
            Some(workspace_root),
            config_dir,
            protected_paths,
            request,
            false,
        ),
        ChildWorktreeAccess::NotOwned => base,
    }
}

pub(crate) fn evaluate_protected_without_loom_with_config_dir(
    mode: &PermissionMode,
    rules: &[PermissionRule],
    workspace_root: Option<&Path>,
    config_dir: Option<&Path>,
    protected_paths: &[String],
    request: &PermissionRequest,
    snapshot: bool,
) -> PermissionDecision {
    let filtered: Vec<String> = protected_paths
        .iter()
        .filter(|pattern| !is_loom_state_pattern_for(pattern, workspace_root, config_dir))
        .cloned()
        .collect();
    // When child worktrees live outside the parent workspace (under the user
    // config dir's state tree), evaluate the policy against the child worktree
    // root so accept-edits treats writes inside the owned worktree as in-root
    // rather than rejecting them as outside the parent workspace.
    let policy_root: Option<PathBuf> = workspace_root.map(|ws| {
        if let Some(raw_path) = request_target_path(request)
            && let Some(child_id) =
                resolve_child_worktree_id_with_config_dir(ws, config_dir, raw_path)
        {
            let wt_dir = crate::config::workspace_layout_for(ws, config_dir)
                .state_dir()
                .join("worktrees")
                .join(child_id);
            if !wt_dir.starts_with(ws) && Path::new(raw_path).is_absolute() {
                return wt_dir;
            }
        }
        ws.to_path_buf()
    });
    if snapshot {
        let mut policy = PolicySnapshot::new(mode.clone(), rules.to_vec());
        if let Some(root) = policy_root {
            policy = policy.with_workspace_root(root);
        }
        policy = policy.with_protected_paths(filtered);
        policy.evaluate(request)
    } else {
        let mut engine = PolicyEngine::with_rules(mode.clone(), rules.to_vec());
        if let Some(root) = policy_root {
            engine = engine.with_workspace_root(root);
        }
        engine = engine.with_protected_paths(filtered);
        engine.evaluate(request)
    }
}

fn absolutize(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    }
}

/// Lexical normalization only: paths may not exist yet, and resolving symlinks
/// could make a path under the plan directory point outside it.
fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => out.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                let can_pop = matches!(out.components().next_back(), Some(Component::Normal(_)));
                if can_pop {
                    out.pop();
                } else if !out.has_root() {
                    out.push("..");
                }
            }
            Component::Normal(part) => out.push(part),
        }
    }
    out
}

/// Per-session plan file and planning-mode flag. The state is shared with the
/// plan tools and the permission policy so a tool toggle is observed by the
/// policy without rebuilding the agent on entry.
#[derive(Clone)]
pub struct PlanModeState {
    active: Arc<AtomicBool>,
    workspace: PathBuf,
    config_dir: Option<PathBuf>,
    state_dir: PathBuf,
    plan_dir: PathBuf,
    default_plan_path: Arc<RwLock<PathBuf>>,
    plan_path: Arc<RwLock<PathBuf>>,
}

impl PlanModeState {
    pub fn new(workspace: impl AsRef<Path>, session_id: &str) -> Self {
        Self::with_config_dir(workspace, session_id, None)
    }

    pub fn with_config_dir(
        workspace: impl AsRef<Path>,
        session_id: &str,
        config_dir: Option<&Path>,
    ) -> Self {
        let workspace = normalize_lexical(&absolutize(workspace.as_ref()));
        let config_dir = config_dir.map(|dir| normalize_lexical(&absolutize(dir)));
        let state_dir = normalize_lexical(&absolutize(
            &crate::config::workspace_layout_for(&workspace, config_dir.as_deref()).state_dir(),
        ));
        let plan_dir = state_dir.join("plans");
        let plan_path = plan_dir.join(format!("{session_id}.md"));
        Self {
            active: Arc::new(AtomicBool::new(false)),
            workspace,
            config_dir,
            state_dir,
            plan_dir,
            default_plan_path: Arc::new(RwLock::new(plan_path.clone())),
            plan_path: Arc::new(RwLock::new(plan_path)),
        }
    }

    pub fn config_dir(&self) -> Option<&Path> {
        self.config_dir.as_deref()
    }

    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    /// Point this shared plan state at a new session log id and clear the
    /// active flag, matching a fresh per-session plan state.
    pub(crate) fn reset_for_session(&self, session_id: &str) {
        let path = self.plan_dir.join(format!("{session_id}.md"));
        let confined = resolve_argument_path(&self.workspace, &path.to_string_lossy());
        let next = if self.is_valid_plan_file_path(&confined) {
            confined
        } else {
            self.default_plan_path
                .read()
                .unwrap_or_else(|error| error.into_inner())
                .clone()
        };
        *self
            .default_plan_path
            .write()
            .unwrap_or_else(|error| error.into_inner()) = next.clone();
        let mut slot = self
            .plan_path
            .write()
            .unwrap_or_else(|error| error.into_inner());
        if *slot != next {
            *slot = next;
        }
        drop(slot);
        self.set_active(false);
    }

    /// Reset the plan file path back to this session's default plan file.
    pub(crate) fn reset_to_default_path(&self) {
        let default = self
            .default_plan_path
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        let mut slot = self
            .plan_path
            .write()
            .unwrap_or_else(|error| error.into_inner());
        if *slot != default {
            *slot = default;
        }
    }

    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::SeqCst)
    }

    pub fn set_active(&self, active: bool) {
        self.active.store(active, Ordering::SeqCst);
    }

    pub fn plan_path(&self) -> PathBuf {
        self.plan_path
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub fn plan_dir(&self) -> &Path {
        &self.plan_dir
    }

    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    fn is_valid_plan_file_path(&self, resolved: &Path) -> bool {
        if resolved == self.plan_dir {
            return false;
        }
        let Ok(relative) = resolved.strip_prefix(&self.plan_dir) else {
            return false;
        };
        let mut count = 0usize;
        for component in relative.components() {
            match component {
                Component::Normal(_) => count += 1,
                _ => return false,
            }
        }
        count > 0
            && resolved
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
    }

    fn confinement_root(&self) -> &Path {
        if self.plan_dir.starts_with(&self.workspace) {
            &self.workspace
        } else {
            &self.state_dir
        }
    }

    fn unnormalized_is_canonically_in_plan_dir(&self, raw_path: &str) -> bool {
        let unnormalized = unnormalized_argument_path(&self.workspace, raw_path);
        let Ok(canonical_target) = loom_policy::try_resolve_path_with_symlinks(&unnormalized)
        else {
            return false;
        };
        let Ok(canonical_plan_dir) = loom_policy::try_resolve_path_with_symlinks(&self.plan_dir)
        else {
            return false;
        };
        canonical_target.starts_with(&canonical_plan_dir)
    }

    /// Update the plan file path if `raw_path` resolves to a `.md` file
    /// strictly inside the confined plans directory without symlinks.
    pub(crate) fn set_plan_file_if_confined(&self, raw_path: &str) -> bool {
        let resolved = resolve_argument_path(&self.workspace, raw_path);
        let root = self.confinement_root();
        if !self.is_valid_plan_file_path(&resolved)
            || is_symlink_entry(&self.state_dir)
            || is_symlink_entry(&self.plan_dir)
            || raw_path_contains_symlink(root, &self.workspace, raw_path)
            || path_contains_symlink(root, &resolved)
            || !self.unnormalized_is_canonically_in_plan_dir(raw_path)
        {
            return false;
        }
        let mut slot = self
            .plan_path
            .write()
            .unwrap_or_else(|error| error.into_inner());
        if *slot != resolved {
            *slot = resolved;
        }
        true
    }

    /// Non-empty plan file contents, or `None` when no plan has been written.
    /// Applies the same path confinement and symlink checks as plan writes,
    /// requires a regular file, and refuses files larger than `PLAN_MAX_BYTES`.
    pub fn plan_contents(&self) -> Option<String> {
        let path = self.plan_path();
        if !path.starts_with(&self.plan_dir)
            || is_symlink_entry(&self.state_dir)
            || is_symlink_entry(&self.plan_dir)
            || path_contains_symlink(self.confinement_root(), &path)
        {
            return None;
        }
        let mut opts = std::fs::OpenOptions::new();
        opts.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
        }
        let file = opts.open(&path).ok()?;
        let metadata = file.metadata().ok()?;
        if !metadata.is_file() || metadata.len() > PLAN_MAX_BYTES as u64 {
            return None;
        }
        let mut bytes = Vec::new();
        file.take(PLAN_MAX_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        if bytes.len() > PLAN_MAX_BYTES {
            return None;
        }
        let contents = String::from_utf8(bytes).ok()?;
        if contents.trim().is_empty() {
            None
        } else {
            Some(contents)
        }
    }

    /// True when `raw_path` resolves lexically and canonically inside the plan
    /// directory and no existing component (before or after `..` normalization)
    /// is a symlink.
    pub fn allows_write_path(&self, raw_path: &str) -> bool {
        let resolved = resolve_argument_path(&self.workspace, raw_path);
        let root = self.confinement_root();
        resolved.starts_with(&self.plan_dir)
            && !is_symlink_entry(&self.state_dir)
            && !is_symlink_entry(&self.plan_dir)
            && !raw_path_contains_symlink(root, &self.workspace, raw_path)
            && !path_contains_symlink(root, &resolved)
            && self.unnormalized_is_canonically_in_plan_dir(raw_path)
    }

    /// True when the fixed plan file path has no symlinked component.
    pub fn plan_path_is_confined(&self) -> bool {
        let path = self.plan_path();
        path.starts_with(&self.plan_dir)
            && !is_symlink_entry(&self.state_dir)
            && !is_symlink_entry(&self.plan_dir)
            && !path_contains_symlink(self.confinement_root(), &path)
    }

    /// Write `bytes` to the session's confined plan file, refusing symlinked
    /// path components both before and after `create_dir_all`, opening with
    /// `O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC` on Unix, and verifying the opened
    /// target is a regular file.
    pub(crate) fn write_plan_file_confined(&self, bytes: &[u8]) -> Result<PathBuf, String> {
        if !self.plan_path_is_confined() {
            return Err(format!(
                "refusing to write plan through a symlinked path: {}",
                self.plan_path().display()
            ));
        }
        std::fs::create_dir_all(self.plan_dir()).map_err(|err| {
            format!(
                "failed to create plan directory {}: {err}",
                self.plan_dir().display()
            )
        })?;
        if !self.plan_path_is_confined() {
            return Err(format!(
                "refusing to write plan through a symlinked path: {}",
                self.plan_path().display()
            ));
        }
        let path = self.plan_path();
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
        }
        let mut file = opts
            .open(&path)
            .map_err(|err| format!("failed to write plan {}: {err}", path.display()))?;
        let meta = file
            .metadata()
            .map_err(|err| format!("failed to inspect plan {}: {err}", path.display()))?;
        if !meta.is_file() {
            return Err(format!(
                "refusing to write plan to non-regular file: {}",
                path.display()
            ));
        }
        file.set_len(0)
            .map_err(|err| format!("failed to truncate plan {}: {err}", path.display()))?;
        file.write_all(bytes)
            .map_err(|err| format!("failed to write plan {}: {err}", path.display()))?;
        Ok(path)
    }

    /// Plan-mode restriction overlay applied on top of a base permission
    /// decision. Explicit deny/ask rules keep precedence; while active,
    /// `exit_plan_mode` intersects with `Ask`, read-only calls intersect with
    /// `Allow`, plan path writes exempt only standard mode-fallback `Ask`, and
    /// other mutating calls are denied.
    pub(crate) fn overlay_permission(
        &self,
        base: PermissionDecision,
        base_has_matching_rule: bool,
        request: &PermissionRequest,
    ) -> PermissionDecision {
        if !self.is_active() {
            return base;
        }
        // Explicit ordered rules from the base policy always win, including
        // deny/ask. Intersecting non-allow base decisions prevents plan mode
        // from widening workspace-escape asks, UserOnce prompts, or dont-ask
        // denials.
        if base_has_matching_rule && !matches!(base, PermissionDecision::Allow) {
            return base;
        }
        if request.tool_name == "exit_plan_mode" {
            let plan_decision = PermissionDecision::ask("approve plan before leaving plan mode");
            return intersect_decisions(base, plan_decision);
        }
        if request.is_read_only
            && request.annotations.read_only_hint
            && !request.annotations.destructive_hint
        {
            return intersect_decisions(base, PermissionDecision::allow());
        }
        if request.annotations.file_edit_hint && !request.annotations.destructive_hint {
            let path_key = request.annotations.path_arg.as_deref().unwrap_or("path");
            let Some(raw_path) = request
                .arguments
                .get(path_key)
                .and_then(|value| value.as_str())
            else {
                return PermissionDecision::deny(PLAN_WRITE_DENIED);
            };
            if self.allows_write_path(raw_path) {
                return match base {
                    PermissionDecision::Allow => PermissionDecision::allow(),
                    PermissionDecision::Ask {
                        approval_mode: loom_core::ApprovalMode::Standard,
                        ..
                    } if !base_has_matching_rule => PermissionDecision::allow(),
                    other => other,
                };
            }
            return PermissionDecision::deny(PLAN_WRITE_DENIED);
        }
        PermissionDecision::deny(format!(
            "plan mode is read-only; tool `{}` is unavailable until the plan is approved",
            request.tool_name
        ))
    }
}

fn is_symlink_entry(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_symlink())
}

/// Walk raw un-normalized path prefix components before any `..` collapse so
/// traversals like `.loom/plans/symlink_dir/../escaped.md` or `..` climbing
/// above the base root are rejected.
fn raw_path_contains_symlink(root: &Path, workspace: &Path, raw: &str) -> bool {
    if is_symlink_entry(root) {
        return true;
    }
    let candidate = Path::new(raw);
    let (mut current, tail) = if candidate.is_absolute() {
        let Ok(rel) = candidate.strip_prefix(root) else {
            return true;
        };
        (root.to_path_buf(), rel)
    } else {
        if is_symlink_entry(workspace) {
            return true;
        }
        (workspace.to_path_buf(), candidate)
    };
    let mut depth = 0usize;
    for component in tail.components() {
        match component {
            Component::Normal(part) => {
                current.push(part);
                if is_symlink_entry(&current) {
                    return true;
                }
                depth += 1;
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if depth == 0 {
                    return true;
                }
                depth -= 1;
                current.pop();
            }
            Component::Prefix(_) | Component::RootDir => return true,
        }
    }
    false
}

/// Walk `root` and existing components below `root` and report any symlink or
/// canonical containment escape, so a lexical containment check cannot be
/// bypassed by a symlinked root directory or plan/worktree path.
fn path_contains_symlink(root: &Path, resolved: &Path) -> bool {
    if is_symlink_entry(root) {
        return true;
    }
    let Ok(relative) = resolved.strip_prefix(root) else {
        return true;
    };
    let mut current = root.to_path_buf();
    for component in relative.components() {
        match component {
            Component::Normal(part) => {
                current.push(part);
                if is_symlink_entry(&current) {
                    return true;
                }
            }
            Component::CurDir => {}
            _ => return true,
        }
    }
    let Ok(canonical_root) = loom_policy::try_resolve_path_with_symlinks(root) else {
        return true;
    };
    let Ok(canonical_resolved) = loom_policy::try_resolve_path_with_symlinks(resolved) else {
        return true;
    };
    !canonical_resolved.starts_with(&canonical_root)
}

fn unnormalized_argument_path(workspace: &Path, raw: &str) -> PathBuf {
    let candidate = Path::new(raw);
    if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        workspace.join(candidate)
    }
}

fn resolve_argument_path(workspace: &Path, raw: &str) -> PathBuf {
    normalize_lexical(&unnormalized_argument_path(workspace, raw))
}

/// Plan-mode restriction overlay applied on top of a base permission decision.
fn apply_plan_overlay(
    base: PermissionDecision,
    base_has_matching_rule: bool,
    plan: &PlanModeState,
    request: &PermissionRequest,
) -> PermissionDecision {
    plan.overlay_permission(base, base_has_matching_rule, request)
}

/// Coding-agent policy: plan mode is a restriction overlay on the configured
/// base policy. Base deny/ask decisions always win, and `exit_plan_mode`
/// always needs user approval while plan mode is active so leaving read-only
/// planning is an explicit user decision.
pub struct CodingPermissionPolicy {
    base: PolicyEngine,
    plan: PlanModeState,
    child_worktree_hook: Option<ChildWorktreeAccessHook>,
}

impl CodingPermissionPolicy {
    pub fn new(base: PolicyEngine, plan: PlanModeState) -> Self {
        Self {
            base,
            plan,
            child_worktree_hook: None,
        }
    }

    pub fn with_child_worktree_hook(mut self, hook: ChildWorktreeAccessHook) -> Self {
        self.child_worktree_hook = Some(hook);
        self
    }
}

impl PermissionPolicy for CodingPermissionPolicy {
    fn evaluate(&self, request: &PermissionRequest) -> PermissionDecision {
        let ws = self.base.workspace_root().or(Some(self.plan.workspace()));
        let config_dir = self.plan.config_dir();
        let access = check_child_worktree_access_with_config_dir(
            ws,
            config_dir,
            self.child_worktree_hook.as_ref(),
            request,
        );
        let base = match &access {
            ChildWorktreeAccess::ConflictRunning { child_session_id } => {
                return worktree_conflict_denial(child_session_id);
            }
            ChildWorktreeAccess::Allowed { child_session_id } => {
                let eval_root = ws.map(|root| {
                    let wt_dir = self
                        .plan
                        .state_dir()
                        .join("worktrees")
                        .join(child_session_id);
                    if wt_dir.starts_with(root) {
                        root.to_path_buf()
                    } else {
                        wt_dir
                    }
                });
                evaluate_protected_without_loom_with_config_dir(
                    self.base.mode(),
                    self.base.rules(),
                    eval_root.as_deref(),
                    config_dir,
                    self.base.protected_paths(),
                    request,
                    false,
                )
            }
            ChildWorktreeAccess::NotOwned => self.base.evaluate(request),
        };
        apply_plan_overlay(
            base,
            self.base.has_matching_rule(request),
            &self.plan,
            request,
        )
    }
}

/// Immutable snapshot of the parent's effective coding permission policy,
/// shared with subagent runs. The base snapshot never widens an `Ask` into an
/// `Allow`, and the shared plan flag propagates plan-mode toggles live.
#[derive(Clone)]
pub struct CodingPermissionSnapshot {
    base: PolicySnapshot,
    plan: PlanModeState,
    restrictions: Vec<Arc<dyn PermissionPolicy>>,
    restricted_modes: Vec<PermissionMode>,
    live_source: Option<loom_runtime::LivePermissionSource>,
    mode: PermissionMode,
    child_worktree_hook: Option<ChildWorktreeAccessHook>,
}

pub(crate) fn mode_restrictiveness(mode: &PermissionMode) -> u8 {
    match mode.as_str() {
        PermissionMode::BYPASS => 0,
        PermissionMode::GUARDED => 1,
        PermissionMode::ACCEPT_EDITS => 2,
        PermissionMode::DEFAULT => 3,
        PermissionMode::DONT_ASK => 4,
        // Unknown modes fail closed when composing effective metadata.
        _ => 4,
    }
}

impl CodingPermissionSnapshot {
    pub fn new(mode: PermissionMode, rules: Vec<PermissionRule>, plan: PlanModeState) -> Self {
        let base =
            PolicySnapshot::new(mode, rules).with_workspace_root(plan.workspace().to_path_buf());
        let mode = base.mode().clone();
        Self {
            base,
            plan,
            restrictions: Vec::new(),
            restricted_modes: Vec::new(),
            live_source: None,
            mode,
            child_worktree_hook: None,
        }
    }

    /// Bind this snapshot to the parent session's live permission source so
    /// newly spawned subagents immediately inherit mid-turn mode switches,
    /// `Session` grants, and newly persisted rules without waiting for the
    /// next `run_turn`.
    pub fn with_live_source(mut self, source: loom_runtime::LivePermissionSource) -> Self {
        self.mode = source.mode();
        self.live_source = Some(source);
        self
    }

    pub fn with_child_worktree_hook(mut self, hook: ChildWorktreeAccessHook) -> Self {
        self.child_worktree_hook = Some(hook);
        self
    }

    pub fn with_workspace_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.base = self.base.with_workspace_root(root);
        self
    }

    pub fn with_protected_paths(
        mut self,
        paths: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.base = self.base.with_protected_paths(paths);
        self
    }

    pub fn workspace_root(&self) -> Option<&Path> {
        self.base.workspace_root()
    }

    pub fn protected_paths(&self) -> &[String] {
        self.base.protected_paths()
    }

    pub fn mode(&self) -> &PermissionMode {
        &self.mode
    }

    /// Effective mode after applying the live parent mode (when bound) and
    /// any narrower child definition modes.
    pub fn effective_mode(&self) -> PermissionMode {
        let mut current = self
            .live_source
            .as_ref()
            .map(loom_runtime::LivePermissionSource::mode)
            .unwrap_or_else(|| self.mode.clone());
        for restricted in &self.restricted_modes {
            if mode_restrictiveness(restricted) > mode_restrictiveness(&current) {
                current = restricted.clone();
            }
        }
        current
    }

    /// Whether the plan-mode flag shared with the parent is active.
    pub fn is_plan_mode(&self) -> bool {
        self.plan.is_active()
    }

    /// Narrow this snapshot for a child policy. The restriction can add
    /// further restrictions but can never widen the parent snapshot.
    pub fn narrowed(&self, restriction: Option<Arc<dyn PermissionPolicy>>) -> NarrowedPolicy {
        let narrowed = NarrowedPolicy::new(Arc::new(self.clone()), restriction);
        match self.base.workspace_root() {
            Some(root) => narrowed.with_workspace_root(root.to_path_buf()),
            None => narrowed,
        }
    }

    /// Compose a definition's permission mode onto this already-narrowed
    /// snapshot. The mode restriction keeps the parent's explicit rules so
    /// user-configured allow rules survive mode narrowing, while unmatched
    /// tools fall back to the child mode. Intersecting with the parent
    /// snapshot still prevents widening.
    pub fn narrowed_by_mode(&self, mode: Option<&PermissionMode>) -> Self {
        let mut narrowed = self.clone();
        if self.live_source.is_some() {
            if let Some(mode) = mode {
                narrowed.restricted_modes.push(mode.clone());
            }
            narrowed.mode = narrowed.effective_mode();
            return narrowed;
        }
        let Some(mode) = mode else {
            return narrowed;
        };
        let mut engine = PolicyEngine::with_rules(mode.clone(), self.base.rules().to_vec());
        if let Some(root) = self.base.workspace_root() {
            engine = engine.with_workspace_root(root.to_path_buf());
        }
        if !self.base.protected_paths().is_empty() {
            engine = engine.with_protected_paths(self.base.protected_paths().iter().cloned());
        }
        narrowed.restrictions.push(Arc::new(engine));
        if mode_restrictiveness(mode) > mode_restrictiveness(&self.mode) {
            narrowed.mode = mode.clone();
        }
        narrowed
    }
}

impl PermissionPolicy for CodingPermissionSnapshot {
    fn evaluate(&self, request: &PermissionRequest) -> PermissionDecision {
        let ws = self.base.workspace_root().or(Some(self.plan.workspace()));
        let config_dir = self.plan.config_dir();
        let access = check_child_worktree_access_with_config_dir(
            ws,
            config_dir,
            self.child_worktree_hook.as_ref(),
            request,
        );
        let (base, has_matching_rule) = if let Some(source) = &self.live_source {
            let live_mode = source.mode();
            let live_rules = source.rules();
            let base = match &access {
                ChildWorktreeAccess::ConflictRunning { child_session_id } => {
                    return worktree_conflict_denial(child_session_id);
                }
                ChildWorktreeAccess::Allowed { child_session_id } => {
                    let eval_root = ws.map(|root| {
                        let wt_dir = self
                            .plan
                            .state_dir()
                            .join("worktrees")
                            .join(child_session_id);
                        if wt_dir.starts_with(root) {
                            root.to_path_buf()
                        } else {
                            wt_dir
                        }
                    });
                    evaluate_protected_without_loom_with_config_dir(
                        &live_mode,
                        &live_rules,
                        eval_root.as_deref(),
                        config_dir,
                        self.base.protected_paths(),
                        request,
                        true,
                    )
                }
                ChildWorktreeAccess::NotOwned => source.evaluate_in_mode(&live_mode, request),
            };
            (base, source.has_matching_rule(request))
        } else {
            let base = match &access {
                ChildWorktreeAccess::ConflictRunning { child_session_id } => {
                    return worktree_conflict_denial(child_session_id);
                }
                ChildWorktreeAccess::Allowed { child_session_id } => {
                    let eval_root = ws.map(|root| {
                        let wt_dir = self
                            .plan
                            .state_dir()
                            .join("worktrees")
                            .join(child_session_id);
                        if wt_dir.starts_with(root) {
                            root.to_path_buf()
                        } else {
                            wt_dir
                        }
                    });
                    evaluate_protected_without_loom_with_config_dir(
                        self.base.mode(),
                        self.base.rules(),
                        eval_root.as_deref(),
                        config_dir,
                        self.base.protected_paths(),
                        request,
                        true,
                    )
                }
                ChildWorktreeAccess::NotOwned => self.base.evaluate(request),
            };
            (base, self.base.has_matching_rule(request))
        };
        let mut decision = apply_plan_overlay(base, has_matching_rule, &self.plan, request);
        if let Some(source) = &self.live_source {
            for mode in &self.restricted_modes {
                decision = intersect_decisions(decision, source.evaluate_in_mode(mode, request));
            }
        }
        for restriction in &self.restrictions {
            decision = intersect_decisions(decision, restriction.evaluate(request));
        }
        decision
    }
}

#[cfg(test)]
#[path = "permission_tests.rs"]
mod tests;
