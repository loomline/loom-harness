//! Coding-agent `/shell` and `/shell-local` command handlers.
//!
//! `/shell` executes a command in the workspace and records the command and its
//! output into the session context without immediately triggering a model turn.
//! `/shell-local` executes the command and displays its output without adding
//! anything to session context.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use loom_core::{
    CancellationToken, ErrorKind, LoomError, Message, PermissionBroker, PermissionDecision,
    PermissionMode, PermissionPolicy, PermissionRequest, ToolAnnotations,
};
use loom_policy::{PermissionRule, PolicyEngine, dangerous_command_reason, is_protected_path};
use loom_protocol::results::CommandOutputAction;
use loom_runtime::{
    CommandContext, CommandExecutionOutcome, PermissionOverlay, RuntimeCommandHandler,
};
use loom_session::EntryKind;
use loom_tools::shell::{ShellBackend, ShellExecOutput, ShellExecRequest};

use super::state::CodingHostState;

const SHELL_COMMAND_TIMEOUT: Duration = Duration::from_secs(60);

pub(crate) struct ShellCommandHandler {
    pub(crate) state: CodingHostState,
    pub(crate) record_in_context: bool,
}

enum ShellPermissionOutcome {
    Allow,
    Deny(LoomError),
    Ask {
        reason: String,
        request: Box<PermissionRequest>,
    },
}

struct ShellPermissionInputs<'a> {
    mode: &'a PermissionMode,
    rules: &'a [PermissionRule],
    plan_active: bool,
    workspace: &'a std::path::Path,
    protected_paths: &'a [String],
    overlay: Option<&'a dyn PermissionOverlay>,
    command: &'a str,
}

/// Extract path-like tokens from a shell command (handling quoted segments with
/// spaces as well as unquoted shell separators and `key=value` assignments) and
/// return the first token matching a protected path pattern.
fn command_references_protected_path(
    command: &str,
    workspace: &std::path::Path,
    protected_paths: &[String],
) -> Option<String> {
    let mut quoted_segments: Vec<&str> = Vec::new();
    let mut quote: Option<char> = None;
    let mut seg_start = 0usize;
    for (idx, ch) in command.char_indices() {
        match quote {
            Some(q) if ch == q => {
                quoted_segments.push(&command[seg_start..idx]);
                quote = None;
            }
            Some(_) => {}
            None if ch == '\'' || ch == '"' => {
                quote = Some(ch);
                seg_start = idx + ch.len_utf8();
            }
            None => {}
        }
    }
    for segment in quoted_segments {
        let trimmed = segment.trim();
        if !trimmed.is_empty()
            && !trimmed.starts_with('-')
            && is_protected_path(trimmed, Some(workspace), protected_paths)
        {
            return Some(trimmed.to_string());
        }
    }
    for part in command.split(|c: char| {
        c.is_whitespace() || matches!(c, ';' | '|' | '&' | '>' | '<' | '(' | ')' | '`' | '$')
    }) {
        let trimmed = part.trim_matches(|c: char| matches!(c, '\'' | '"' | ',' | ':'));
        if trimmed.is_empty() {
            continue;
        }
        if let Some((_, value)) = trimmed.split_once('=') {
            let val = value.trim_matches(|c: char| matches!(c, '\'' | '"'));
            if !val.is_empty() && is_protected_path(val, Some(workspace), protected_paths) {
                return Some(val.to_string());
            }
        }
        if !trimmed.starts_with('-') && is_protected_path(trimmed, Some(workspace), protected_paths)
        {
            return Some(trimmed.to_string());
        }
    }
    None
}

fn evaluate_shell_permission(inputs: ShellPermissionInputs<'_>) -> ShellPermissionOutcome {
    let trimmed = inputs.command.trim();
    if trimmed.is_empty() {
        return ShellPermissionOutcome::Deny(LoomError::new(
            ErrorKind::InvalidRequest,
            "shell command must not be empty",
        ));
    }
    if inputs.plan_active {
        return ShellPermissionOutcome::Deny(LoomError::new(
            ErrorKind::Permission,
            "shell commands are disabled while plan mode is active",
        ));
    }
    if let Some(path) =
        command_references_protected_path(trimmed, inputs.workspace, inputs.protected_paths)
    {
        return ShellPermissionOutcome::Deny(LoomError::new(
            ErrorKind::Permission,
            format!("shell command targets protected path `{path}`"),
        ));
    }
    let engine = PolicyEngine::with_rules(inputs.mode.clone(), inputs.rules.to_vec())
        .with_workspace_root(inputs.workspace.to_path_buf())
        .with_protected_paths(inputs.protected_paths.iter().cloned());
    let request = PermissionRequest::new(
        "command:shell",
        "bash",
        serde_json::json!({ "command": trimmed }),
        inputs.mode.clone(),
        false,
    )
    .with_annotations(ToolAnnotations::default().with_shell_command_arg("command"));
    let base_decision = engine.evaluate(&request);
    let has_matching_rule = engine.has_matching_rule(&request);
    let effective = match inputs.overlay {
        Some(overlay) => overlay.overlay(&request, base_decision.clone(), has_matching_rule),
        None => base_decision.clone(),
    };
    match effective {
        PermissionDecision::Allow => ShellPermissionOutcome::Allow,
        PermissionDecision::Deny { reason }
        | PermissionDecision::UserRejected { reason }
        | PermissionDecision::TimedOut { reason } => {
            ShellPermissionOutcome::Deny(LoomError::new(ErrorKind::Permission, reason))
        }
        PermissionDecision::Ask { reason } => {
            if inputs.mode.as_str() == PermissionMode::DONT_ASK {
                return ShellPermissionOutcome::Deny(LoomError::new(ErrorKind::Permission, reason));
            }
            let explicit_ask_rule = inputs.rules.iter().any(|rule| {
                matches!(rule.decision, PermissionDecision::Ask { .. })
                    && rule.matches_in_workspace(&request, Some(inputs.workspace))
            });
            let dangerous = dangerous_command_reason(&request.arguments).is_some();
            let overlay_escalated = inputs.overlay.is_some()
                && PermissionDecision::Ask {
                    reason: reason.clone(),
                } != base_decision;
            if explicit_ask_rule || dangerous || overlay_escalated {
                ShellPermissionOutcome::Ask {
                    reason,
                    request: Box::new(request),
                }
            } else {
                // Human-typed `/shell` commands in default/accept-edits mode
                // bypass the generic tool-call mode fallback unless an explicit
                // Ask rule, danger heuristic, or host overlay escalated them.
                ShellPermissionOutcome::Allow
            }
        }
    }
}

async fn authorize_shell_command(
    inputs: ShellPermissionInputs<'_>,
    broker: Option<Arc<dyn PermissionBroker>>,
    cancel: &CancellationToken,
) -> Result<(), LoomError> {
    match evaluate_shell_permission(inputs) {
        ShellPermissionOutcome::Allow => Ok(()),
        ShellPermissionOutcome::Deny(err) => Err(err),
        ShellPermissionOutcome::Ask { reason, request } => {
            if cancel.is_cancelled() {
                return Err(LoomError::new(
                    ErrorKind::Cancelled,
                    "shell command cancelled",
                ));
            }
            let Some(broker) = broker else {
                return Err(LoomError::new(
                    ErrorKind::Permission,
                    format!(
                        "shell command requires approval but no permission broker is available: {reason}"
                    ),
                ));
            };
            let decision = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    return Err(LoomError::new(
                        ErrorKind::Cancelled,
                        "shell command cancelled",
                    ));
                }
                decision = broker.request_approval(&request) => decision,
            };
            match decision {
                PermissionDecision::Allow => Ok(()),
                PermissionDecision::Deny { reason }
                | PermissionDecision::UserRejected { reason }
                | PermissionDecision::TimedOut { reason } => {
                    Err(LoomError::new(ErrorKind::Permission, reason))
                }
                PermissionDecision::Ask { reason } => Err(LoomError::new(
                    ErrorKind::Permission,
                    format!("shell command approval unresolved: {reason}"),
                )),
            }
        }
    }
}

async fn run_shell_command(
    backend: &dyn ShellBackend,
    workspace: &std::path::Path,
    command: &str,
    cancel: CancellationToken,
) -> Result<String, LoomError> {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return Err(LoomError::new(
            ErrorKind::InvalidRequest,
            "shell command must not be empty",
        ));
    }
    let request = ShellExecRequest {
        command: trimmed.to_string(),
        workdir: workspace.to_path_buf(),
        timeout: Some(SHELL_COMMAND_TIMEOUT),
    };
    let mut noop = |_stream, _chunk: &str| {};
    let outcome = backend
        .exec(request, cancel, &mut noop)
        .await
        .map_err(|message| LoomError::new(ErrorKind::Internal, message))?;
    Ok(format_shell_outcome(trimmed, outcome))
}

fn format_shell_outcome(command: &str, outcome: ShellExecOutput) -> String {
    match outcome {
        ShellExecOutput::Exited {
            output,
            exit_code,
            signal,
        } => {
            let status = if let Some(sig) = signal {
                format!(" [exit {}]", 128 + sig)
            } else if let Some(code) = exit_code
                && code != 0
            {
                format!(" [exit {code}]")
            } else {
                String::new()
            };
            if output.trim().is_empty() {
                format!("$ {command}{status}\n(no output)")
            } else {
                format!("$ {command}{status}\n{output}")
            }
        }
        ShellExecOutput::TimedOut {
            partial_output,
            timeout,
        } => {
            let secs = timeout.as_secs();
            if partial_output.trim().is_empty() {
                format!("$ {command} [timed out after {secs}s]")
            } else {
                format!("$ {command} [timed out after {secs}s]\n{partial_output}")
            }
        }
        ShellExecOutput::Cancelled { partial_output } => {
            if partial_output.trim().is_empty() {
                format!("$ {command} [cancelled]")
            } else {
                format!("$ {command} [cancelled]\n{partial_output}")
            }
        }
    }
}

#[async_trait]
impl RuntimeCommandHandler for ShellCommandHandler {
    async fn handle(
        &self,
        ctx: &mut CommandContext<'_>,
        args: &str,
    ) -> Result<CommandExecutionOutcome, LoomError> {
        let session_protected = ctx.session().protected_paths();
        let protected_paths = if session_protected.is_empty() {
            crate::permission::coding_protected_paths(ctx.config_dir())
        } else {
            session_protected.to_vec()
        };
        let overlay = ctx.session().permission_overlay();
        let broker = ctx.session().permission_broker();
        let cancel = ctx.cancel_token().clone();
        authorize_shell_command(
            ShellPermissionInputs {
                mode: ctx.permission_mode(),
                rules: ctx.session().permission_rules(),
                plan_active: self.state.plan_ref().is_active(),
                workspace: ctx.workspace(),
                protected_paths: &protected_paths,
                overlay: overlay.as_deref(),
                command: args,
            },
            broker,
            &cancel,
        )
        .await?;
        let backend = self.state.services().shell_backend();
        let formatted = run_shell_command(backend.as_ref(), ctx.workspace(), args, cancel).await?;
        if self.record_in_context {
            ctx.session().store().append(
                ctx.session_id(),
                EntryKind::Message {
                    message: Message::user(formatted.clone()),
                },
            )?;
        }
        Ok(
            CommandExecutionOutcome::new(formatted)
                .with_output_action(CommandOutputAction::Display),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use loom_tools::shell::LocalShellBackend;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct StaticBroker {
        decision: PermissionDecision,
        calls: AtomicUsize,
    }

    impl StaticBroker {
        fn new(decision: PermissionDecision) -> Self {
            Self {
                decision,
                calls: AtomicUsize::new(0),
            }
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl PermissionBroker for StaticBroker {
        async fn request_approval(&self, _request: &PermissionRequest) -> PermissionDecision {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.decision.clone()
        }
    }

    struct DenyOverlay;

    impl PermissionOverlay for DenyOverlay {
        fn overlay(
            &self,
            _request: &PermissionRequest,
            _base: PermissionDecision,
            _base_has_matching_rule: bool,
        ) -> PermissionDecision {
            PermissionDecision::deny("overlay denied")
        }
    }

    struct AskOverlay;

    impl PermissionOverlay for AskOverlay {
        fn overlay(
            &self,
            _request: &PermissionRequest,
            _base: PermissionDecision,
            _base_has_matching_rule: bool,
        ) -> PermissionDecision {
            PermissionDecision::ask("overlay requested approval")
        }
    }

    #[tokio::test]
    async fn empty_shell_command_is_rejected() {
        let dir = tempfile::tempdir().expect("tempdir");
        let backend = LocalShellBackend::new();
        let err = run_shell_command(&backend, dir.path(), "   ", CancellationToken::new())
            .await
            .unwrap_err();
        assert_eq!(err.kind, ErrorKind::InvalidRequest);
    }

    #[tokio::test]
    async fn ordinary_command_in_default_mode_runs_without_prompting_broker() {
        let dir = tempfile::tempdir().expect("tempdir");
        let broker = Arc::new(StaticBroker::new(PermissionDecision::deny(
            "should not ask",
        )));
        let protected = crate::permission::coding_protected_paths(None);
        authorize_shell_command(
            ShellPermissionInputs {
                mode: &PermissionMode::new(PermissionMode::DEFAULT),
                rules: &[],
                plan_active: false,
                workspace: dir.path(),
                protected_paths: &protected,
                overlay: None,
                command: "ls",
            },
            Some(broker.clone()),
            &CancellationToken::new(),
        )
        .await
        .expect("ordinary command allowed");
        assert_eq!(broker.calls(), 0);
    }

    #[tokio::test]
    async fn shell_permission_rejects_dont_ask_plan_mode_deny_rules_and_protected_paths() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg_dir = tempfile::tempdir().expect("cfg");
        let ws = dir.path();
        let protected = crate::permission::coding_protected_paths(Some(cfg_dir.path()));
        let cancel = CancellationToken::new();

        // dont-ask rejects unmatched commands directly.
        let err = authorize_shell_command(
            ShellPermissionInputs {
                mode: &PermissionMode::new(PermissionMode::DONT_ASK),
                rules: &[],
                plan_active: false,
                workspace: ws,
                protected_paths: &protected,
                overlay: None,
                command: "echo hi",
            },
            None,
            &cancel,
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind, ErrorKind::Permission);

        // dont-ask permits an explicit non-dangerous allow rule.
        let allow_rule =
            PermissionRule::new("bash", PermissionDecision::allow()).with_command("echo ok");
        authorize_shell_command(
            ShellPermissionInputs {
                mode: &PermissionMode::new(PermissionMode::DONT_ASK),
                rules: &[allow_rule],
                plan_active: false,
                workspace: ws,
                protected_paths: &protected,
                overlay: None,
                command: "echo ok",
            },
            None,
            &cancel,
        )
        .await
        .expect("explicit allow permitted in dont-ask");

        // plan_active rejects even in bypass mode.
        let err = authorize_shell_command(
            ShellPermissionInputs {
                mode: &PermissionMode::new(PermissionMode::BYPASS),
                rules: &[],
                plan_active: true,
                workspace: ws,
                protected_paths: &protected,
                overlay: None,
                command: "echo hi",
            },
            None,
            &cancel,
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind, ErrorKind::Permission);

        // Explicit Deny rule rejects even in bypass mode.
        let deny_rule = PermissionRule::new("bash", PermissionDecision::deny("blocked by rule"))
            .with_command("echo blocked*");
        let err = authorize_shell_command(
            ShellPermissionInputs {
                mode: &PermissionMode::new(PermissionMode::BYPASS),
                rules: std::slice::from_ref(&deny_rule),
                plan_active: false,
                workspace: ws,
                protected_paths: &protected,
                overlay: None,
                command: "echo blocked-secret",
            },
            None,
            &cancel,
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind, ErrorKind::Permission);

        // Non-matching command remains allowed in bypass mode when plan mode is off.
        authorize_shell_command(
            ShellPermissionInputs {
                mode: &PermissionMode::new(PermissionMode::BYPASS),
                rules: &[deny_rule],
                plan_active: false,
                workspace: ws,
                protected_paths: &protected,
                overlay: None,
                command: "echo safe",
            },
            None,
            &cancel,
        )
        .await
        .expect("non-matching safe command allowed");

        // Protected paths (.git, .loom, config_dir) reject directly without prompting.
        let broker = Arc::new(StaticBroker::new(PermissionDecision::allow()));
        for cmd in [
            "cat .git/HEAD",
            "echo x > .loom/config.toml",
            &format!("cat {}/credentials.toml", cfg_dir.path().display()),
        ] {
            let err = authorize_shell_command(
                ShellPermissionInputs {
                    mode: &PermissionMode::new(PermissionMode::BYPASS),
                    rules: &[],
                    plan_active: false,
                    workspace: ws,
                    protected_paths: &protected,
                    overlay: None,
                    command: cmd,
                },
                Some(broker.clone()),
                &cancel,
            )
            .await
            .unwrap_err();
            assert_eq!(err.kind, ErrorKind::Permission, "command: {cmd}");
        }
        assert_eq!(broker.calls(), 0);
    }

    #[tokio::test]
    async fn explicit_ask_danger_and_overlay_prompt_broker_and_fail_closed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ws = dir.path();
        let protected = crate::permission::coding_protected_paths(None);
        let cancel = CancellationToken::new();
        let ask_rule = PermissionRule::new("bash", PermissionDecision::ask("confirm push"))
            .with_command("git push*");

        // Explicit Ask rule: fail-closed when broker is absent.
        let err = authorize_shell_command(
            ShellPermissionInputs {
                mode: &PermissionMode::new(PermissionMode::DEFAULT),
                rules: std::slice::from_ref(&ask_rule),
                plan_active: false,
                workspace: ws,
                protected_paths: &protected,
                overlay: None,
                command: "git push origin main",
            },
            None,
            &cancel,
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind, ErrorKind::Permission);

        // Explicit Ask rule: broker allows.
        let allow_broker = Arc::new(StaticBroker::new(PermissionDecision::allow()));
        authorize_shell_command(
            ShellPermissionInputs {
                mode: &PermissionMode::new(PermissionMode::DEFAULT),
                rules: std::slice::from_ref(&ask_rule),
                plan_active: false,
                workspace: ws,
                protected_paths: &protected,
                overlay: None,
                command: "git push origin main",
            },
            Some(allow_broker.clone()),
            &cancel,
        )
        .await
        .expect("broker approved explicit ask");
        assert_eq!(allow_broker.calls(), 1);

        // Explicit Ask rule: broker denies.
        let deny_broker = Arc::new(StaticBroker::new(PermissionDecision::user_rejected("no")));
        let err = authorize_shell_command(
            ShellPermissionInputs {
                mode: &PermissionMode::new(PermissionMode::DEFAULT),
                rules: std::slice::from_ref(&ask_rule),
                plan_active: false,
                workspace: ws,
                protected_paths: &protected,
                overlay: None,
                command: "git push origin main",
            },
            Some(deny_broker.clone()),
            &cancel,
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind, ErrorKind::Permission);
        assert_eq!(deny_broker.calls(), 1);

        // Dangerous command: fail-closed without broker, allowed/denied with broker.
        let err = authorize_shell_command(
            ShellPermissionInputs {
                mode: &PermissionMode::new(PermissionMode::DEFAULT),
                rules: &[],
                plan_active: false,
                workspace: ws,
                protected_paths: &protected,
                overlay: None,
                command: "sudo id",
            },
            None,
            &cancel,
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind, ErrorKind::Permission);

        let danger_allow = Arc::new(StaticBroker::new(PermissionDecision::allow()));
        authorize_shell_command(
            ShellPermissionInputs {
                mode: &PermissionMode::new(PermissionMode::DEFAULT),
                rules: &[],
                plan_active: false,
                workspace: ws,
                protected_paths: &protected,
                overlay: None,
                command: "sudo id",
            },
            Some(danger_allow.clone()),
            &cancel,
        )
        .await
        .expect("broker approved dangerous command");
        assert_eq!(danger_allow.calls(), 1);

        // Overlay deny rejects directly; overlay ask prompts broker.
        let err = authorize_shell_command(
            ShellPermissionInputs {
                mode: &PermissionMode::new(PermissionMode::DEFAULT),
                rules: &[],
                plan_active: false,
                workspace: ws,
                protected_paths: &protected,
                overlay: Some(&DenyOverlay),
                command: "ls",
            },
            Some(allow_broker.clone()),
            &cancel,
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind, ErrorKind::Permission);
        assert_eq!(allow_broker.calls(), 1);

        let overlay_broker = Arc::new(StaticBroker::new(PermissionDecision::allow()));
        authorize_shell_command(
            ShellPermissionInputs {
                mode: &PermissionMode::new(PermissionMode::DEFAULT),
                rules: &[],
                plan_active: false,
                workspace: ws,
                protected_paths: &protected,
                overlay: Some(&AskOverlay),
                command: "ls",
            },
            Some(overlay_broker.clone()),
            &cancel,
        )
        .await
        .expect("overlay ask approved by broker");
        assert_eq!(overlay_broker.calls(), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shell_command_executes_in_workspace_and_formats_output() {
        let dir = tempfile::tempdir().expect("tempdir");
        let backend = LocalShellBackend::new();
        let output = run_shell_command(
            &backend,
            dir.path(),
            "echo hello-shell",
            CancellationToken::new(),
        )
        .await
        .expect("shell run");
        assert!(output.starts_with("$ echo hello-shell\n"));
        assert!(output.contains("hello-shell"));

        let nonzero = run_shell_command(
            &backend,
            dir.path(),
            "echo boom; exit 7",
            CancellationToken::new(),
        )
        .await
        .expect("shell nonzero");
        assert!(nonzero.contains("[exit 7]"));
        assert!(nonzero.contains("boom"));
    }
}
