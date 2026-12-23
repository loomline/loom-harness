use async_trait::async_trait;
use loom_artifacts::parse_context_handle_ref;
use loom_core::{
    CancellationToken, ErrorKind, ExecutionMode, LoomError, Tool, ToolContext, ToolResult,
    parse_tool_args,
};
use loom_subagent::{
    ChildAgentRunner, ChildContextManifest, ChildFinalizeContext, ChildRunResult, ChildRunSpec,
    ChildSessionHandle, ChildSessionLauncher, ChildSessionMode, ChildSessionSpec,
    DELEGATE_TOOL_NAME, SubagentProgress, SubagentRegistry,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::subagent::{SubagentHost, status_event_sink, worktree_path_for};

#[derive(Debug, Deserialize)]
struct DelegateArgs {
    prompt: String,
    #[serde(default)]
    subagent: Option<String>,
    #[serde(default)]
    worktree: bool,
    #[serde(default)]
    run_in_background: Option<bool>,
    #[serde(default)]
    context_refs: Vec<String>,
    #[serde(default)]
    return_budget: Option<usize>,
}

pub(crate) fn delegate_description(registry: &SubagentRegistry) -> String {
    let definitions = registry
        .iter()
        .map(|definition| {
            let description = definition.description.trim();
            if description.is_empty() {
                definition.name.clone()
            } else {
                format!("{}: {description}", definition.name)
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    let definitions = if definitions.is_empty() {
        "none".to_string()
    } else {
        definitions
    };
    format!(
        "Delegate a bounded task to a fresh subagent and return its final answer.\nAvailable subagent definitions:\n{definitions}\nWhen making multiple parallel delegations into the shared workspace without worktrees, assign disjoint write sets. Set run_in_background to true to return immediately with a child session id; the parent is notified when the child finishes and can follow up with send_message."
    )
}

/// Delegate a bounded task to a fresh child session using a named definition.
pub struct DelegateTool {
    host: SubagentHost,
    depth: usize,
    parent_session_id: Option<String>,
    description: String,
}

impl DelegateTool {
    pub fn new(host: SubagentHost) -> Self {
        Self::at_depth(host, 0)
    }

    /// Build the delegation tool for a parent agent at `depth` (root is 0);
    /// each execution spawns a child at `depth + 1`.
    pub fn at_depth(host: SubagentHost, depth: usize) -> Self {
        let description = delegate_description(&host.registry());
        Self {
            host,
            depth,
            parent_session_id: None,
            description,
        }
    }

    /// Override the cached definition listing when the caller has already
    /// computed it from the candidate definitions registry for a rebuild.
    pub fn with_description(mut self, description: String) -> Self {
        self.description = description;
        self
    }

    /// Record the session id that owns this tool so nested delegations link to
    /// the immediate child session rather than the root session.
    pub fn with_parent_session(mut self, session_id: impl Into<String>) -> Self {
        self.parent_session_id = Some(session_id.into());
        self
    }
}

/// Per-call launcher carrying the coding-agent worktree flag outside the
/// generic subagent contract.
struct DelegateLauncher {
    host: SubagentHost,
    worktree: bool,
}

#[async_trait]
impl ChildSessionLauncher for DelegateLauncher {
    async fn spawn_child(&self, spec: ChildSessionSpec) -> Result<ChildSessionHandle, LoomError> {
        self.host
            .spawn_child_with_worktree(spec, self.worktree)
            .await
    }

    async fn abort_child(&self, child_session_id: &str) -> Result<(), LoomError> {
        self.host
            .abort_spawned_child(child_session_id, self.worktree);
        Ok(())
    }
}

struct DelegateRunner {
    host: SubagentHost,
    worktree: bool,
}

#[async_trait]
impl ChildAgentRunner for DelegateRunner {
    async fn run_child(
        &self,
        spec: ChildRunSpec,
        cancel: CancellationToken,
        progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        self.host
            .run_child_with_worktree_deferred(&spec, self.worktree, cancel, progress)
            .await
    }

    fn finalize_child(&self, context: ChildFinalizeContext<'_>) -> Option<String> {
        self.host.finalize_child_run(context)
    }
}

fn brief_name(prompt: &str) -> String {
    let collapsed = prompt.split_whitespace().collect::<Vec<_>>().join(" ");
    let truncated: String = collapsed.chars().take(48).collect();
    if truncated.is_empty() {
        "subagent".to_string()
    } else {
        truncated
    }
}

#[async_trait]
impl Tool for DelegateTool {
    fn name(&self) -> &str {
        DELEGATE_TOOL_NAME
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "prompt": {
                    "type": "string",
                    "description": "Bounded task for the subagent; include all context it needs."
                },
                "subagent": {
                    "type": "string",
                    "description": "Named subagent definition to run; defaults to \"default\"."
                },
                "worktree": {
                    "type": "boolean",
                    "description": "Run the subagent in an isolated git worktree at .loom/worktrees/<session>; defaults to sharing the workspace."
                },
                "run_in_background": {
                    "type": "boolean",
                    "description": "Run the subagent in the background and return immediately; the parent is notified when the child completes. Defaults to the [subagent] default_background setting."
                },
                "context_refs": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Optional canonical context handles (`blob:<sha256>` or `entry:<id>`) explicitly authorized for this child session's context_read tool."
                },
                "return_budget": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Optional stricter character cap for the child's return payload (can only narrow from the parent's return budget)."
                }
            },
            "required": ["prompt"]
        })
    }

    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Parallel
    }

    fn is_read_only(&self) -> bool {
        false
    }

    fn is_concurrency_safe(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: ToolContext) -> ToolResult {
        let args = match parse_tool_args::<DelegateArgs>(args) {
            Ok(args) => args,
            Err(err) => return err,
        };
        if args.prompt.trim().is_empty() {
            return ToolResult::error_kind(
                ErrorKind::InvalidRequest,
                "delegation prompt must not be empty",
            );
        }
        let subagent_name = args
            .subagent
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or("default");
        let definition = match self.host.resolve_definition(subagent_name) {
            Ok(definition) => definition,
            Err(error) => {
                return ToolResult::with_error(
                    error.clone(),
                    format!("delegation failed: {error}"),
                );
            }
        };
        let Some(root) = self.host.snapshot() else {
            return ToolResult::error_kind(
                ErrorKind::Internal,
                "subagent host context is not available",
            );
        };
        let depth = self.depth + 1;
        let parent_session_id = self
            .parent_session_id
            .clone()
            .unwrap_or_else(|| root.session_id.clone());
        let context = match self.host.context_for(&parent_session_id) {
            Ok(context) => context,
            Err(error) => {
                return ToolResult::with_error(
                    error.clone(),
                    format!("delegation failed: {error}"),
                );
            }
        };
        let events = status_event_sink(context.store.clone(), parent_session_id.clone());
        let mut parsed_refs = Vec::with_capacity(args.context_refs.len());
        for raw_handle in &args.context_refs {
            match parse_context_handle_ref(raw_handle) {
                Ok(parsed) => parsed_refs.push(parsed),
                Err(error) => {
                    return ToolResult::with_error(
                        error.clone(),
                        format!("delegation failed: {error}"),
                    );
                }
            }
        }
        let mut spec = ChildSessionSpec::new(parent_session_id, ChildSessionMode::Fresh)
            .with_name(brief_name(&args.prompt))
            .with_definition(definition.clone())
            .with_depth(depth);
        if !parsed_refs.is_empty() || args.return_budget.is_some() {
            let mut manifest =
                ChildContextManifest::new(&args.prompt).with_context_refs(parsed_refs);
            if let Some(budget) = args.return_budget {
                manifest = manifest.with_return_budget(budget);
            }
            spec = spec.with_context_manifest(manifest);
        }
        let updates = ctx.updates.clone();
        let progress: SubagentProgress = std::sync::Arc::new(move |update: Value| {
            if let Some(sender) = &updates {
                sender.send(update);
            }
        });
        let background = args
            .run_in_background
            .unwrap_or(context.config.subagent.resolved_default_background());
        if background {
            let handle = match self
                .host
                .delegate_background(spec, &args.prompt, args.worktree, Some(progress))
                .await
            {
                Ok(handle) => handle,
                Err(error) => {
                    return ToolResult::with_error(
                        error.clone(),
                        format!("delegation failed: {error}"),
                    );
                }
            };
            let mut parts = vec![
                format!("subagent session: {}", handle.child_session_id),
                "status: running (background)".to_string(),
            ];
            if args.worktree
                && let Ok(path) = worktree_path_for(&context.workspace, &handle.child_session_id)
            {
                parts.push(format!("worktree: {}", path.display()));
            }
            parts.push("you will be notified when it completes".to_string());
            return ToolResult::text(parts.join("\n"));
        }
        let runtime = self.host.runtime();
        if runtime.return_budget().blob_store.is_none() {
            let blob_store: std::sync::Arc<dyn loom_artifacts::BlobStore> = match &context.services
            {
                Some(services) => services.blob_store_for_workspace(&context.workspace),
                None => std::sync::Arc::new(crate::artifacts::FileBlobStore::for_layout(
                    &crate::config::workspace_layout(&context.workspace),
                )),
            };
            runtime.set_blob_store(Some(blob_store));
        }
        let launcher = DelegateLauncher {
            host: self.host.clone(),
            worktree: args.worktree,
        };
        let runner = DelegateRunner {
            host: self.host.clone(),
            worktree: args.worktree,
        };
        let outcome = runtime
            .delegate_with_definition(
                &launcher,
                &runner,
                spec,
                &args.prompt,
                &definition,
                depth,
                ctx.cancel.clone(),
                Some(progress),
                Some(events.as_ref()),
            )
            .await;
        match outcome {
            Ok(outcome) => {
                let mut parts = vec![outcome.result.final_text];
                if let Some(diff) = outcome.result.diff_summary {
                    parts.push(format!("--- subagent diff ---\n{diff}"));
                }
                parts.push(format!("subagent session: {}", outcome.child_session_id));
                ToolResult::text(parts.join("\n\n"))
            }
            Err(error) => {
                ToolResult::with_error(error.clone(), format!("delegation failed: {error}"))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::process::Command;
    use std::sync::Arc;

    use crate::config::ModelOverride;
    use crate::permission::PlanModeState;
    use crate::session::sessions_dir;
    use crate::{CodingPermissionSnapshot, SubagentContext};
    use loom_core::{HookRegistry, ModelParams, ModelProvider, PermissionMode, Toolkit};
    use loom_resources::ResourceSet;
    use loom_session::{FileSessionStore, SessionStore};
    use loom_subagent::{
        ChildAgentRunner, ChildFinalizeContext, ChildRunEndKind, ChildRunResult, ChildSessionMode,
    };
    use loom_testing::ScriptedProvider;

    fn test_config() -> crate::config::Config {
        let mut config = crate::config::Config {
            model: Some("test-model".to_string()),
            provider: Some("openai".to_string()),
            ..crate::config::Config::default()
        };
        config.models.insert(
            "test-model".to_string(),
            ModelOverride {
                provider: Some("openai".to_string()),
                context_window: None,
                max_output_tokens: None,
                ..Default::default()
            },
        );
        config
    }

    fn git_command(workspace: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .arg("-C")
            .arg(workspace)
            .args(args)
            .output()
            .expect("git runs");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    #[tokio::test]
    async fn delegate_launcher_abort_removes_worktree_and_child_session() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("repo");
        std::fs::create_dir_all(&workspace).unwrap();
        git_command(&workspace, &["init", "-q"]);
        git_command(&workspace, &["config", "user.email", "test@example.com"]);
        git_command(&workspace, &["config", "user.name", "Test User"]);
        std::fs::write(workspace.join("README.txt"), "seed").unwrap();
        git_command(&workspace, &["add", "README.txt"]);
        git_command(&workspace, &["commit", "-q", "-m", "init"]);

        let store: Arc<dyn SessionStore> =
            Arc::new(FileSessionStore::new(sessions_dir(&workspace)));
        let root = store.create().unwrap();
        let provider: Arc<dyn ModelProvider> = Arc::new(ScriptedProvider::new(vec![]));
        let context = SubagentContext {
            workspace: workspace.clone(),
            services: None,
            store: store.clone(),
            provider,
            provider_name: "openai".to_string(),
            model: "test-model".to_string(),
            params: ModelParams::default(),
            config: test_config(),
            session_id: root.id.clone(),
            permission_snapshot: CodingPermissionSnapshot::new(
                PermissionMode::new("bypass"),
                Vec::new(),
                PlanModeState::new(&workspace, &root.id),
            ),
            resources: Arc::new(ResourceSet::default()),
            toolkit: Toolkit::new(Vec::new(), Vec::new()),
            hooks: HookRegistry::new(),
            middlewares: Vec::new(),
            context_hook: None,
            provider_resolver: None,
            notifications: None,
            budget: None,
            extension_definitions: Vec::new(),
            model_info: None,
            builtin_tool_names: Default::default(),
            extension_hooks: loom_core::HookRegistry::new(),
            extension_set: None,
        };
        let host = SubagentHost::new(context).unwrap();
        let definition = host.resolve_definition("default").unwrap();
        let spec = ChildSessionSpec::new(root.id, ChildSessionMode::Fresh)
            .with_definition(definition)
            .with_depth(1);
        let launcher = DelegateLauncher {
            host,
            worktree: true,
        };
        let handle = launcher.spawn_child(spec).await.unwrap();
        let child_id = handle.child_session_id;
        let worktree = workspace.join(".loom").join("worktrees").join(&child_id);
        assert!(worktree.is_dir(), "{}", worktree.display());
        assert!(store.load(&child_id).is_ok());

        launcher.abort_child(&child_id).await.unwrap();
        assert!(!worktree.exists(), "{}", worktree.display());
        assert!(!git_command(&workspace, &["worktree", "list", "--porcelain"]).contains(&child_id));
        assert!(store.load(&child_id).is_err());
        assert_eq!(store.list().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn delegate_runner_finalizer_reports_failed_worktree_diff_and_cleans_up() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("repo");
        std::fs::create_dir_all(&workspace).unwrap();
        git_command(&workspace, &["init", "-q"]);
        git_command(&workspace, &["config", "user.email", "test@example.com"]);
        git_command(&workspace, &["config", "user.name", "Test User"]);
        std::fs::write(workspace.join("README.txt"), "seed").unwrap();
        git_command(&workspace, &["add", "README.txt"]);
        git_command(&workspace, &["commit", "-q", "-m", "init"]);

        let store: Arc<dyn SessionStore> =
            Arc::new(FileSessionStore::new(sessions_dir(&workspace)));
        let root = store.create().unwrap();
        let provider: Arc<dyn ModelProvider> = Arc::new(ScriptedProvider::new(vec![]));
        let mut config: crate::config::Config =
            toml::from_str("[subagent]\nworktree_cleanup = \"clean\"\n").unwrap();
        config.model = Some("test-model".to_string());
        config.provider = Some("openai".to_string());
        config.models.insert(
            "test-model".to_string(),
            ModelOverride {
                provider: Some("openai".to_string()),
                context_window: None,
                max_output_tokens: None,
                ..Default::default()
            },
        );
        let context = SubagentContext {
            workspace: workspace.clone(),
            services: None,
            store: store.clone(),
            provider,
            provider_name: "openai".to_string(),
            model: "test-model".to_string(),
            params: ModelParams::default(),
            config,
            session_id: root.id.clone(),
            permission_snapshot: CodingPermissionSnapshot::new(
                PermissionMode::new("bypass"),
                Vec::new(),
                PlanModeState::new(&workspace, &root.id),
            ),
            resources: Arc::new(ResourceSet::default()),
            toolkit: Toolkit::new(Vec::new(), Vec::new()),
            hooks: HookRegistry::new(),
            middlewares: Vec::new(),
            context_hook: None,
            provider_resolver: None,
            notifications: None,
            budget: None,
            extension_definitions: Vec::new(),
            model_info: None,
            builtin_tool_names: Default::default(),
            extension_hooks: loom_core::HookRegistry::new(),
            extension_set: None,
        };
        let host = SubagentHost::new(context).unwrap();
        let definition = host.resolve_definition("default").unwrap();
        let spec = ChildSessionSpec::new(root.id, ChildSessionMode::Fresh)
            .with_definition(definition.clone())
            .with_depth(1);
        let launcher = DelegateLauncher {
            host: host.clone(),
            worktree: true,
        };
        let handle = launcher.spawn_child(spec).await.unwrap();
        let child_id = handle.child_session_id;
        let worktree = workspace.join(".loom").join("worktrees").join(&child_id);
        std::fs::write(worktree.join("new.txt"), "changed").unwrap();

        let runner = DelegateRunner {
            host,
            worktree: true,
        };
        let result = ChildRunResult::default();
        let summary = runner
            .finalize_child(ChildFinalizeContext {
                child_session_id: &child_id,
                definition: &definition,
                depth: 1,
                kind: ChildRunEndKind::TimedOut,
                result: Some(&result),
            })
            .expect("failed worktree diff summary");
        assert!(summary.contains("new.txt"), "{summary}");
        assert!(!worktree.exists(), "{}", worktree.display());
        assert!(
            store.load(&child_id).is_ok(),
            "default keep policy preserves the failed child session"
        );
    }
}
