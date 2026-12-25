use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use loom_core::{PermissionDecision, PermissionMode, PermissionPolicy, PermissionRequest};
use loom_policy::{
    NarrowedPolicy, PermissionRule, PolicyEngine, PolicySnapshot, intersect_decisions,
};

const PLAN_WRITE_DENIED: &str =
    "plan mode is read-only; only files under .loom/plans may be modified";
/// Upper bound on plan bytes embedded in the system prompt.
pub const PLAN_MAX_BYTES: usize = 64 * 1024;

pub(crate) use loom_runtime::{always_allow_rule, scoped_always_allow_rules};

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

fn is_loom_state_pattern(pattern: &str) -> bool {
    matches!(pattern, ".loom" | ".loom/**" | "**/.loom" | "**/.loom/**")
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

/// If `raw_path` lexically resolves inside `<workspace>/.loom/worktrees/<child_id>`
/// without symlinks escaping the workspace/worktree and without targeting nested
/// `.git` or `.loom` metadata inside the worktree, returns `Some(child_id)`.
pub fn resolve_child_worktree_id(workspace_root: &Path, raw_path: &str) -> Option<String> {
    let ws = normalize_lexical(&absolutize(workspace_root));
    let worktrees_dir = crate::config::workspace_layout(&ws)
        .state_dir()
        .join("worktrees");
    let resolved = resolve_argument_path(&ws, raw_path);
    let relative = resolved.strip_prefix(&worktrees_dir).ok()?;
    let mut components = relative.components();
    let child_id = match components.next()? {
        Component::Normal(part) => part.to_str()?.to_string(),
        _ => return None,
    };
    if child_id.is_empty() || path_contains_symlink(&ws, &resolved) {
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
    Some(child_id)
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
pub(crate) fn check_child_worktree_access(
    workspace_root: Option<&Path>,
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
    let Some(child_id) = resolve_child_worktree_id(ws, raw_path) else {
        return ChildWorktreeAccess::NotOwned;
    };
    hook(&child_id)
}

pub(crate) fn worktree_conflict_denial(child_session_id: &str) -> PermissionDecision {
    PermissionDecision::deny(format!(
        "cannot write to child worktree `{child_session_id}` while child is running"
    ))
}

pub(crate) fn evaluate_protected_without_loom(
    mode: &PermissionMode,
    rules: &[PermissionRule],
    workspace_root: Option<&Path>,
    protected_paths: &[String],
    request: &PermissionRequest,
    snapshot: bool,
) -> PermissionDecision {
    let filtered: Vec<String> = protected_paths
        .iter()
        .filter(|pattern| !is_loom_state_pattern(pattern))
        .cloned()
        .collect();
    if snapshot {
        let mut policy = PolicySnapshot::new(mode.clone(), rules.to_vec());
        if let Some(root) = workspace_root {
            policy = policy.with_workspace_root(root.to_path_buf());
        }
        policy = policy.with_protected_paths(filtered);
        policy.evaluate(request)
    } else {
        let mut engine = PolicyEngine::with_rules(mode.clone(), rules.to_vec());
        if let Some(root) = workspace_root {
            engine = engine.with_workspace_root(root.to_path_buf());
        }
        engine = engine.with_protected_paths(filtered);
        engine.evaluate(request)
    }
}

fn intern_plan_path(path: PathBuf) -> &'static Path {
    Box::leak(path.into_boxed_path())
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
    plan_dir: PathBuf,
    // Plan tools, the prompt hook, and the permission overlay hold clones of
    // this state across session switches; the path is an interned static so
    // `plan_path() -> &Path` stays address-stable while the session log id
    // changes. Retargets are user-driven and each leaked path is tiny.
    plan_path: Arc<Mutex<&'static Path>>,
}

impl PlanModeState {
    pub fn new(workspace: impl AsRef<Path>, session_id: &str) -> Self {
        let workspace = normalize_lexical(&absolutize(workspace.as_ref()));
        let plan_dir = crate::config::workspace_layout(&workspace)
            .state_dir()
            .join("plans");
        let plan_path = plan_dir.join(format!("{session_id}.md"));
        Self {
            active: Arc::new(AtomicBool::new(false)),
            workspace,
            plan_dir,
            plan_path: Arc::new(Mutex::new(intern_plan_path(plan_path))),
        }
    }

    /// Point this shared plan state at a new session log id and clear the
    /// active flag, matching a fresh per-session plan state.
    pub(crate) fn reset_for_session(&self, session_id: &str) {
        let path = self.plan_dir.join(format!("{session_id}.md"));
        let mut slot = self
            .plan_path
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if *slot != path.as_path() {
            *slot = intern_plan_path(path);
        }
        drop(slot);
        self.set_active(false);
    }

    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::SeqCst)
    }

    pub fn set_active(&self, active: bool) {
        self.active.store(active, Ordering::SeqCst);
    }

    pub fn plan_path(&self) -> &Path {
        *self
            .plan_path
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    pub fn plan_dir(&self) -> &Path {
        &self.plan_dir
    }

    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    /// Update the plan file path if `raw_path` resolves strictly inside the
    /// confined plans directory without symlinks.
    pub(crate) fn set_plan_file_if_confined(&self, raw_path: &str) -> bool {
        let resolved = resolve_argument_path(&self.workspace, raw_path);
        if !resolved.starts_with(&self.plan_dir)
            || path_contains_symlink(&self.workspace, &resolved)
        {
            return false;
        }
        let mut slot = self
            .plan_path
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if *slot != resolved.as_path() {
            *slot = intern_plan_path(resolved);
        }
        true
    }

    /// Non-empty plan file contents, or `None` when no plan has been written.
    /// Applies the same path confinement and symlink checks as plan writes,
    /// requires a regular file, and refuses files larger than `PLAN_MAX_BYTES`.
    pub fn plan_contents(&self) -> Option<String> {
        if !self.plan_path_is_confined() {
            return None;
        }
        let metadata = std::fs::symlink_metadata(self.plan_path()).ok()?;
        if !metadata.is_file() || metadata.len() > PLAN_MAX_BYTES as u64 {
            return None;
        }
        let file = std::fs::File::open(self.plan_path()).ok()?;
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

    /// True when `raw_path` resolves lexically inside the plan directory and
    /// no existing component from the workspace root is a symlink.
    pub fn allows_write_path(&self, raw_path: &str) -> bool {
        let resolved = resolve_argument_path(&self.workspace, raw_path);
        resolved.starts_with(&self.plan_dir) && !path_contains_symlink(&self.workspace, &resolved)
    }

    /// True when the fixed plan file path has no symlinked component.
    pub fn plan_path_is_confined(&self) -> bool {
        self.plan_path().starts_with(&self.plan_dir)
            && !path_contains_symlink(&self.workspace, self.plan_path())
    }

    /// Plan-mode restriction overlay applied on top of a base permission
    /// decision. Explicit deny/ask rules keep precedence; while active,
    /// `exit_plan_mode` asks for approval, read-only calls stay allowed, plan
    /// path writes require confinement, and other mutating calls are denied.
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
        // deny/ask. A non-allow decision produced only by the base mode
        // fallback (for example default mode asking for every write) stays
        // subject to the plan-mode restriction overlay below.
        if base_has_matching_rule && !matches!(base, PermissionDecision::Allow) {
            return base;
        }
        if request.tool_name == "exit_plan_mode" {
            return PermissionDecision::ask("approve plan before leaving plan mode");
        }
        if request.is_read_only || request.annotations.read_only_hint {
            return PermissionDecision::allow();
        }
        if request.annotations.file_edit_hint {
            let path_key = request.annotations.path_arg.as_deref().unwrap_or("path");
            let Some(raw_path) = request
                .arguments
                .get(path_key)
                .and_then(|value| value.as_str())
            else {
                return PermissionDecision::deny(PLAN_WRITE_DENIED);
            };
            if self.allows_write_path(raw_path) {
                return PermissionDecision::allow();
            }
            return PermissionDecision::deny(PLAN_WRITE_DENIED);
        }
        PermissionDecision::deny(format!(
            "plan mode is read-only; tool `{}` is unavailable until the plan is approved",
            request.tool_name
        ))
    }
}

/// Walk existing components below `workspace` and report any symlink, so a
/// lexical containment check cannot be bypassed by a symlinked plan path.
fn path_contains_symlink(workspace: &Path, resolved: &Path) -> bool {
    let Ok(relative) = resolved.strip_prefix(workspace) else {
        return true;
    };
    let mut current = workspace.to_path_buf();
    for component in relative.components() {
        match component {
            Component::Normal(part) => {
                current.push(part);
                if std::fs::symlink_metadata(&current)
                    .is_ok_and(|metadata| metadata.file_type().is_symlink())
                {
                    return true;
                }
            }
            Component::CurDir => {}
            _ => return true,
        }
    }
    false
}

fn resolve_argument_path(workspace: &Path, raw: &str) -> PathBuf {
    let candidate = Path::new(raw);
    let joined = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        workspace.join(candidate)
    };
    normalize_lexical(&joined)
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
        let access = check_child_worktree_access(ws, self.child_worktree_hook.as_ref(), request);
        let base = match &access {
            ChildWorktreeAccess::ConflictRunning { child_session_id } => {
                return worktree_conflict_denial(child_session_id);
            }
            ChildWorktreeAccess::Allowed { .. } => evaluate_protected_without_loom(
                self.base.mode(),
                self.base.rules(),
                ws,
                self.base.protected_paths(),
                request,
                false,
            ),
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
    mode: PermissionMode,
    child_worktree_hook: Option<ChildWorktreeAccessHook>,
}

pub(crate) fn mode_restrictiveness(mode: &PermissionMode) -> u8 {
    match mode.as_str() {
        PermissionMode::BYPASS => 0,
        PermissionMode::ACCEPT_EDITS => 1,
        PermissionMode::DEFAULT => 2,
        PermissionMode::DONT_ASK => 3,
        // Unknown modes fail closed when composing effective metadata.
        _ => 3,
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
            mode,
            child_worktree_hook: None,
        }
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
        let access = check_child_worktree_access(ws, self.child_worktree_hook.as_ref(), request);
        let base = match &access {
            ChildWorktreeAccess::ConflictRunning { child_session_id } => {
                return worktree_conflict_denial(child_session_id);
            }
            ChildWorktreeAccess::Allowed { .. } => evaluate_protected_without_loom(
                self.base.mode(),
                self.base.rules(),
                ws,
                self.base.protected_paths(),
                request,
                true,
            ),
            ChildWorktreeAccess::NotOwned => self.base.evaluate(request),
        };
        let mut decision = apply_plan_overlay(
            base,
            self.base.has_matching_rule(request),
            &self.plan,
            request,
        );
        for restriction in &self.restrictions {
            decision = intersect_decisions(decision, restriction.evaluate(request));
        }
        decision
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use loom_core::{PermissionMode, ToolAnnotations};
    use loom_policy::PermissionRule;
    use serde_json::json;

    fn plan_state() -> PlanModeState {
        PlanModeState::new("/tmp/loom-plan-ws", "sess1")
    }

    fn policy_with_base(mode: &str, plan: &PlanModeState) -> CodingPermissionPolicy {
        CodingPermissionPolicy::new(PolicyEngine::new(PermissionMode::new(mode)), plan.clone())
    }

    fn request(
        tool_name: &str,
        arguments: serde_json::Value,
        is_read_only: bool,
    ) -> PermissionRequest {
        let annotations = match tool_name {
            "write" | "edit" | "exit_plan_mode" => {
                ToolAnnotations::default().with_file_edit_hint(true)
            }
            "read" | "glob" | "enter_plan_mode" | "skill" | "tool_search" => ToolAnnotations {
                read_only_hint: true,
                ..ToolAnnotations::default()
            },
            "bash" => ToolAnnotations::default().with_shell_command_arg("command"),
            _ => ToolAnnotations::default(),
        };
        PermissionRequest::new(
            "call-1",
            tool_name,
            arguments,
            PermissionMode::new("default"),
            is_read_only,
        )
        .with_annotations(annotations)
    }

    #[test]
    fn plan_paths_are_lexical_and_workspace_bound() {
        let plan = plan_state();
        assert_eq!(plan.plan_dir(), Path::new("/tmp/loom-plan-ws/.loom/plans"));
        assert_eq!(
            plan.plan_path(),
            Path::new("/tmp/loom-plan-ws/.loom/plans/sess1.md")
        );
        assert!(!plan.is_active());
        plan.set_active(true);
        assert!(plan.is_active());
        plan.set_active(false);
        assert!(!plan.is_active());
    }

    #[test]
    fn exit_plan_mode_asks_only_while_active() {
        let plan = plan_state();
        let policy = policy_with_base("bypass", &plan);
        let exit = request("exit_plan_mode", json!({"plan": "p"}), false);
        assert_eq!(policy.evaluate(&exit), PermissionDecision::allow());

        plan.set_active(true);
        assert_eq!(
            policy.evaluate(&exit),
            PermissionDecision::ask("approve plan before leaving plan mode")
        );
    }

    #[test]
    fn active_plan_allows_read_only_and_meta_tools() {
        let plan = plan_state();
        plan.set_active(true);
        let policy = policy_with_base("default", &plan);
        assert_eq!(
            policy.evaluate(&request("read", json!({"path": "any.txt"}), true)),
            PermissionDecision::allow()
        );
        assert_eq!(
            policy.evaluate(&request("glob", json!({"pattern": "*"}), true)),
            PermissionDecision::allow()
        );
        for tool in ["enter_plan_mode", "skill", "tool_search"] {
            assert_eq!(
                policy.evaluate(&request(tool, json!({}), false)),
                PermissionDecision::allow(),
                "{tool}"
            );
        }
    }

    #[test]
    fn active_plan_allows_write_edit_only_inside_plan_dir() {
        let plan = plan_state();
        plan.set_active(true);
        let policy = policy_with_base("bypass", &plan);

        for tool in ["write", "edit"] {
            for allowed in [
                ".loom/plans/sess1.md",
                "./.loom/plans/sess1.md",
                ".loom/plans/sub/../sess1.md",
                "/tmp/loom-plan-ws/.loom/plans/sess1.md",
            ] {
                assert_eq!(
                    policy.evaluate(&request(tool, json!({"path": allowed}), false)),
                    PermissionDecision::allow(),
                    "{tool} {allowed}"
                );
            }
            for denied in [
                "notes.txt",
                "src/.loom/plans/sess1.md",
                "../outside.md",
                ".loom/plans/../../notes.txt",
                "/tmp/other/sess1.md",
                "/etc/passwd",
            ] {
                assert_eq!(
                    policy.evaluate(&request(tool, json!({"path": denied}), false)),
                    PermissionDecision::deny(PLAN_WRITE_DENIED),
                    "{tool} {denied}"
                );
            }
            assert_eq!(
                policy.evaluate(&request(tool, json!({}), false)),
                PermissionDecision::deny(PLAN_WRITE_DENIED),
                "{tool} missing path"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn active_plan_denies_write_through_symlinked_plan_paths() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        std::fs::create_dir_all(workspace.join(".loom")).unwrap();
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        symlink(&outside, workspace.join(".loom").join("plans")).unwrap();
        let plan = PlanModeState::new(&workspace, "sess1");
        plan.set_active(true);
        let policy = policy_with_base("bypass", &plan);
        assert_eq!(
            policy.evaluate(&request(
                "write",
                json!({"path": ".loom/plans/sess1.md"}),
                false
            )),
            PermissionDecision::deny(PLAN_WRITE_DENIED),
            "symlinked plan directory must not escape the workspace"
        );

        let workspace = dir.path().join("ws2");
        std::fs::create_dir_all(workspace.join(".loom").join("plans")).unwrap();
        let target = dir.path().join("target.txt");
        std::fs::write(&target, "keep").unwrap();
        symlink(&target, workspace.join(".loom/plans/sess1.md")).unwrap();
        let plan = PlanModeState::new(&workspace, "sess1");
        plan.set_active(true);
        let policy = policy_with_base("bypass", &plan);
        assert_eq!(
            policy.evaluate(&request(
                "edit",
                json!({"path": ".loom/plans/sess1.md"}),
                false
            )),
            PermissionDecision::deny(PLAN_WRITE_DENIED),
            "symlinked plan file must not redirect the write"
        );
    }

    #[test]
    fn active_plan_denies_other_mutating_tools() {
        let plan = plan_state();
        plan.set_active(true);
        let policy = policy_with_base("bypass", &plan);
        assert_eq!(
            policy.evaluate(&request("bash", json!({"command": "echo hi"}), false)),
            PermissionDecision::deny(
                "plan mode is read-only; tool `bash` is unavailable until the plan is approved"
            )
        );
    }

    #[cfg(unix)]
    #[test]
    fn plan_contents_ignores_symlink_target() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        let plan = PlanModeState::new(&workspace, "sess1");
        std::fs::create_dir_all(plan.plan_dir()).unwrap();
        let secret = dir.path().join("secret.txt");
        std::fs::write(&secret, "TOP SECRET").unwrap();
        symlink(&secret, plan.plan_path()).unwrap();
        assert_eq!(plan.plan_contents(), None);
    }

    #[test]
    fn plan_contents_caps_size_and_rejects_non_regular_files() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        let plan = PlanModeState::new(&workspace, "sess1");
        std::fs::create_dir_all(plan.plan_dir()).unwrap();
        std::fs::write(plan.plan_path(), "# Plan\n- step").unwrap();
        assert_eq!(plan.plan_contents().as_deref(), Some("# Plan\n- step"));

        std::fs::write(plan.plan_path(), "x".repeat(128 * 1024)).unwrap();
        assert_eq!(plan.plan_contents(), None);

        std::fs::remove_file(plan.plan_path()).unwrap();
        std::fs::create_dir(plan.plan_path()).unwrap();
        assert_eq!(plan.plan_contents(), None);
    }

    #[test]
    fn active_plan_preserves_explicit_base_deny_rules() {
        let plan = plan_state();
        plan.set_active(true);
        let base = PolicyEngine::with_rules(
            PermissionMode::new("default"),
            vec![
                PermissionRule::new("bash", PermissionDecision::deny("bash blocked")),
                PermissionRule::new("read", PermissionDecision::deny("read blocked")),
                PermissionRule::new("exit_plan_mode", PermissionDecision::deny("exit blocked")),
            ],
        );
        let policy = CodingPermissionPolicy::new(base, plan);
        assert_eq!(
            policy.evaluate(&request("bash", json!({"command": "echo hi"}), false)),
            PermissionDecision::deny("bash blocked")
        );
        assert_eq!(
            policy.evaluate(&request("read", json!({"path": "any.txt"}), true)),
            PermissionDecision::deny("read blocked")
        );
        assert_eq!(
            policy.evaluate(&request("exit_plan_mode", json!({"plan": "p"}), false)),
            PermissionDecision::deny("exit blocked")
        );
    }

    #[test]
    fn active_plan_preserves_explicit_base_ask_rules() {
        let plan = plan_state();
        plan.set_active(true);
        let base = PolicyEngine::with_rules(
            PermissionMode::new("default"),
            vec![
                PermissionRule::new("bash", PermissionDecision::ask("ask bash")),
                PermissionRule::new("read", PermissionDecision::ask("ask read")),
                PermissionRule::new("exit_plan_mode", PermissionDecision::ask("ask exit")),
            ],
        );
        let policy = CodingPermissionPolicy::new(base, plan);
        assert_eq!(
            policy.evaluate(&request("bash", json!({"command": "echo hi"}), false)),
            PermissionDecision::ask("ask bash")
        );
        assert_eq!(
            policy.evaluate(&request("read", json!({"path": "any.txt"}), true)),
            PermissionDecision::ask("ask read")
        );
        assert_eq!(
            policy.evaluate(&request("exit_plan_mode", json!({"plan": "p"}), false)),
            PermissionDecision::ask("ask exit")
        );
    }

    #[test]
    fn active_plan_ignores_mode_fallback_ask_for_plan_writes() {
        let plan = plan_state();
        plan.set_active(true);
        let policy = policy_with_base("default", &plan);
        assert_eq!(
            policy.evaluate(&request(
                "write",
                json!({"path": ".loom/plans/sess1.md"}),
                false
            )),
            PermissionDecision::allow()
        );
        assert_eq!(
            policy.evaluate(&request("write", json!({"path": "notes.txt"}), false)),
            PermissionDecision::deny(PLAN_WRITE_DENIED)
        );
    }

    #[test]
    fn inactive_plan_delegates_to_base_policy() {
        let plan = plan_state();
        let policy = policy_with_base("default", &plan);
        assert_eq!(
            policy.evaluate(&request("read", json!({"path": "x"}), true)),
            PermissionDecision::allow()
        );
        assert_eq!(
            policy.evaluate(&request("write", json!({"path": "x"}), false)),
            PermissionDecision::ask("tool `write` requires approval")
        );

        // Bypass allows everything except an explicit deny rule.
        let plan = plan_state();
        let base = PolicyEngine::with_rules(
            PermissionMode::new("bypass"),
            vec![PermissionRule::new(
                "bash",
                PermissionDecision::deny("blocked"),
            )],
        );
        let policy = CodingPermissionPolicy::new(base, plan);
        assert_eq!(
            policy.evaluate(&request("bash", json!({"command": "echo hi"}), false)),
            PermissionDecision::deny("blocked")
        );
        assert_eq!(
            policy.evaluate(&request("write", json!({"path": "x"}), false)),
            PermissionDecision::allow()
        );
    }

    #[test]
    fn permission_snapshot_composes_definition_modes_without_widening() {
        let plan = plan_state();
        let rules = vec![
            PermissionRule::new("write", PermissionDecision::allow()).with_path("allowed.txt"),
        ];
        let parent =
            CodingPermissionSnapshot::new(PermissionMode::new("bypass"), rules, plan.clone());
        let child = parent.narrowed_by_mode(Some(&PermissionMode::new("dont-ask")));
        assert_eq!(child.mode().as_str(), PermissionMode::DONT_ASK);
        let allowed_write = request("write", json!({"path": "allowed.txt"}), false);
        assert_eq!(child.evaluate(&allowed_write), PermissionDecision::allow());
        let other_write = request("write", json!({"path": "other.txt"}), false);
        assert_eq!(
            child.evaluate(&other_write),
            PermissionDecision::deny("tool `write` requires approval (dont-ask mode)")
        );
        assert_eq!(
            child.evaluate(&request("bash", json!({"command": "echo hi"}), false)),
            PermissionDecision::deny("tool `bash` requires approval (dont-ask mode)")
        );

        // A less restrictive grandchild definition cannot widen the already
        // narrowed parent snapshot, and the effective mode stays narrowed.
        let grandchild = child.narrowed_by_mode(Some(&PermissionMode::new("bypass")));
        assert_eq!(grandchild.mode().as_str(), PermissionMode::DONT_ASK);
        assert_eq!(
            grandchild.evaluate(&other_write),
            PermissionDecision::deny("tool `write` requires approval (dont-ask mode)")
        );

        // Explicit parent ask rules still beat a bypass definition mode.
        let ask_parent = CodingPermissionSnapshot::new(
            PermissionMode::new("default"),
            vec![PermissionRule::new(
                "write",
                PermissionDecision::ask("confirm write"),
            )],
            plan.clone(),
        );
        let elevated = ask_parent.narrowed_by_mode(Some(&PermissionMode::new("bypass")));
        assert_eq!(
            elevated.evaluate(&allowed_write),
            PermissionDecision::ask("confirm write")
        );
        assert_eq!(elevated.mode().as_str(), PermissionMode::DEFAULT);

        // The existing unrestricted `narrowed` path still blocks everything.
        let legacy = parent.narrowed(Some(Arc::new(PolicyEngine::new(PermissionMode::new(
            "dont-ask",
        )))));
        assert_eq!(
            legacy.evaluate(&allowed_write),
            PermissionDecision::deny("tool `write` requires approval (dont-ask mode)")
        );
    }

    #[test]
    fn always_allow_rule_scopes_by_command_path_or_tool() {
        let shell = ToolAnnotations::default().with_shell_command_arg("command");
        let bash = always_allow_rule("bash", &json!({"command": "echo hi*"}), &shell).unwrap();
        assert_eq!(
            bash,
            PermissionRule::new("bash", PermissionDecision::allow())
                .with_command("echo hi\\*")
                .with_source(loom_policy::RuleSource::Grant)
        );
        let edit = ToolAnnotations::default().with_file_edit_hint(true);
        let write = always_allow_rule("write", &json!({"path": "src/a.rs"}), &edit).unwrap();
        assert_eq!(
            write,
            PermissionRule::new("write", PermissionDecision::allow())
                .with_path("src/a.rs")
                .with_source(loom_policy::RuleSource::Grant)
        );
        // Unannotated tools and annotated shell tools without their command
        // argument never fall back to a tool-wide allow rule.
        assert!(
            always_allow_rule("custom", &json!({"other": 1}), &ToolAnnotations::default())
                .is_none()
        );
        assert!(always_allow_rule("bash", &json!({"path": "x"}), &shell).is_none());
    }

    #[test]
    fn always_allow_rule_uses_annotated_argument_keys_for_custom_tools() {
        let shell = ToolAnnotations::default().with_shell_command_arg("cmdline");
        let custom_shell = always_allow_rule("run", &json!({"cmdline": "ls *"}), &shell).unwrap();
        assert_eq!(
            custom_shell,
            PermissionRule::new("run", PermissionDecision::allow())
                .with_command("ls \\*")
                .with_source(loom_policy::RuleSource::Grant)
        );
        let edit = ToolAnnotations::default().with_file_edit_hint(true);
        let custom_edit =
            always_allow_rule("apply_patch", &json!({"path": "a b.rs"}), &edit).unwrap();
        assert_eq!(
            custom_edit,
            PermissionRule::new("apply_patch", PermissionDecision::allow())
                .with_path("a b.rs")
                .with_source(loom_policy::RuleSource::Grant)
        );
        // Unannotated tools with path args get a scoped path rule from
        // `suggest_scoped_rules_with_protected`.
        let scoped = always_allow_rule(
            "custom",
            &json!({"path": "src/a.rs"}),
            &ToolAnnotations::default(),
        );
        assert_eq!(
            scoped,
            Some(
                PermissionRule::new("custom", PermissionDecision::allow())
                    .with_path("src/a.rs")
                    .with_source(loom_policy::RuleSource::Grant)
            )
        );
    }

    #[test]
    fn active_plan_uses_annotations_for_custom_tools() {
        let plan = plan_state();
        plan.set_active(true);
        let policy = policy_with_base("bypass", &plan);
        let edit = ToolAnnotations::default().with_file_edit_hint(true);

        let allowed = request(
            "apply_patch",
            json!({"path": ".loom/plans/sess1.md"}),
            false,
        )
        .with_annotations(edit.clone());
        assert_eq!(policy.evaluate(&allowed), PermissionDecision::allow());

        let denied =
            request("apply_patch", json!({"path": "notes.txt"}), false).with_annotations(edit);
        assert!(matches!(
            policy.evaluate(&denied),
            PermissionDecision::Deny { .. }
        ));

        let read_only =
            request("inspect_state", json!({}), false).with_annotations(ToolAnnotations {
                read_only_hint: true,
                ..ToolAnnotations::default()
            });
        assert_eq!(policy.evaluate(&read_only), PermissionDecision::allow());

        let unannotated = request(
            "custom_mutate",
            json!({"path": ".loom/plans/sess1.md"}),
            false,
        );
        assert!(matches!(
            policy.evaluate(&unannotated),
            PermissionDecision::Deny { .. }
        ));
    }
}
