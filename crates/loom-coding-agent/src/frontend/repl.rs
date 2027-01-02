use std::cell::RefCell;
use std::io::{BufRead, IsTerminal, Write};
use std::rc::Rc;
use std::sync::Arc;

use futures::StreamExt;
use loom_core::{CancellationToken, ErrorKind, LoomError, PermissionDecision};
use loom_packages::Consent;
use loom_policy::PermissionRule;
use loom_protocol::results::{CommandActionKind, CommandOutputAction};
use loom_session::EntryKind;

use crate::approval::{ApprovalRequest, UserInputRequest};
use crate::attachments::try_build_input;
use crate::ext_commands::{self, OpOutcome};
use crate::frontend::render::Renderer;
use crate::frontend::repl_ui::{self, ReplUiPump, UiCommand};
use crate::permission::scoped_always_allow_rules_checked;
use crate::session::CodingSession;

use crate::frontend::cli_args::command_names;
pub use crate::frontend::cli_args::{CliArgs, parse_cli_args, usage};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandAction {
    Output(String),
    /// Command completed without printing any output line.
    Silent,
    Quit,
    /// Send the text as a normal user turn (prompt templates and `/init`).
    Input(String),
}

pub use crate::commands::INIT_PROMPT;

fn format_cost_report(report: &crate::cost::CostReport) -> String {
    if report.models.is_empty() {
        return "no usage recorded".to_string();
    }
    let mut lines = Vec::with_capacity(report.models.len() + 1);
    for model in &report.models {
        let name = model.model.as_deref().unwrap_or("unknown");
        let cost = match model.cost_usd {
            Some(cost) => format!("${cost:.6}"),
            None => "unpriced".to_string(),
        };
        lines.push(format!(
            "{name}: input={} output={} cache_read={} cache_write={} cost={cost}",
            model.input_tokens,
            model.output_tokens,
            model.cache_read_input_tokens,
            model.cache_creation_input_tokens,
        ));
    }
    if report.priced {
        lines.push(format!("total: ${:.6}", report.total_usd));
    } else {
        lines.push("total: unpriced".to_string());
    }
    lines.join("\n")
}

/// A trimmed line starts with `/`.
pub fn is_command(line: &str) -> bool {
    line.trim().starts_with('/')
}

async fn run_ext_interactive<W: Write, S: futures::Stream<Item = String> + Unpin>(
    session: &mut CodingSession,
    arg: &str,
    lines: &mut S,
    out: &Rc<RefCell<W>>,
) -> Result<(), LoomError> {
    let request = ext_commands::parse_repl_request(arg)
        .map_err(|message| LoomError::new(ErrorKind::InvalidRequest, message))?;
    let Some(request) = request else {
        writeln_out(out, &ext_commands::repl_usage());
        return Ok(());
    };
    let is_mutation = request.is_mutation();
    let manager = session.package_manager()?;
    let (added, request) =
        match ext_commands::execute_request(&manager, request, Consent::new()).await? {
            OpOutcome::Done(text) => {
                writeln_out(out, &text);
                if is_mutation {
                    session.reload_extensions();
                }
                return Ok(());
            }
            OpOutcome::ConsentRequired { added, request } => {
                writeln_out(
                    out,
                    &format!("new capabilities require consent: {}", added.join(", ")),
                );
                write_out(out, "approve? [y/N] ");
                let approved = lines.next().await.is_some_and(|line| {
                    matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
                });
                if !approved {
                    writeln_out(out, "aborted: capability consent declined; nothing changed");
                    return Ok(());
                }
                (added, request)
            }
        };
    match ext_commands::execute_request(
        &manager,
        request,
        Consent::new().approve(added.iter().cloned()),
    )
    .await?
    {
        OpOutcome::Done(text) => {
            writeln_out(out, &text);
            if is_mutation {
                session.reload_extensions();
            }
            Ok(())
        }
        OpOutcome::ConsentRequired { added, .. } => Err(LoomError::new(
            ErrorKind::Permission,
            format!(
                "new capabilities still require consent: {}",
                added.join(", ")
            ),
        )),
    }
}

/// Dispatch a [`CommandActionKind`] advertised by a built-in command
/// descriptor that has a REPL-local implementation. Returns `None` for action
/// kinds backed by server-side handlers (such as `PickPermissionMode`) or
/// TUI-only pickers so they continue through `session.run_command_outcome`.
async fn handle_repl_action(
    session: &mut CodingSession,
    kind: CommandActionKind,
    arg: &str,
) -> Option<Result<CommandAction, LoomError>> {
    match kind {
        CommandActionKind::PickModel => Some(if arg.is_empty() {
            Ok(CommandAction::Output(format!(
                "model: {} ({})",
                session.model(),
                session.provider_name()
            )))
        } else {
            session.switch_model(arg).map(|()| {
                CommandAction::Output(format!(
                    "model switched to {arg} ({})",
                    session.provider_name()
                ))
            })
        }),
        CommandActionKind::NewSession => Some(
            session
                .new_session()
                .map(|id| CommandAction::Output(format!("new session: {id}"))),
        ),
        CommandActionKind::PickSession => Some(session.sessions().map(|sessions| {
            if sessions.is_empty() {
                CommandAction::Output("no sessions".to_string())
            } else {
                let current = session.session_id();
                let lines = sessions
                    .iter()
                    .map(|summary| {
                        let prefix = if summary.id == current { "*" } else { " " };
                        let leaf = summary.leaf.as_deref().unwrap_or("none");
                        format!(
                            "{prefix} {}  messages={} entries={} leaf={leaf}",
                            summary.id, summary.message_count, summary.entry_count
                        )
                    })
                    .collect::<Vec<_>>();
                CommandAction::Output(lines.join("\n"))
            }
        })),
        CommandActionKind::PickFork => Some(if arg.is_empty() {
            Ok(CommandAction::Output("usage: /fork <entry-id>".to_string()))
        } else {
            session.fork(arg).await.map(|summary| match summary {
                Some(_) => {
                    CommandAction::Output(format!("forked at {arg} (branch summary written)"))
                }
                None => CommandAction::Output(format!("forked at {arg} (current leaf)")),
            })
        }),
        CommandActionKind::Compact => Some(session.compact(true).await.map(|entry| match entry {
            Some(entry) => {
                let summary = match &entry.kind {
                    EntryKind::Compaction { summary, .. } => summary.as_str(),
                    _ => "",
                };
                let preview: String = summary.chars().take(80).collect();
                CommandAction::Output(format!("compacted session: {preview}"))
            }
            None => CommandAction::Output("nothing to compact".to_string()),
        })),
        CommandActionKind::PickThinking => Some(if arg.is_empty() {
            let level = session.thinking_level().unwrap_or("unset");
            let state = match session.thinking_config() {
                Some(config) if config.enabled => match config.budget_tokens {
                    Some(budget) => format!("enabled, budget {budget} tokens"),
                    None => "enabled".to_string(),
                },
                _ => "disabled".to_string(),
            };
            Ok(CommandAction::Output(format!(
                "thinking: {level} ({state})"
            )))
        } else {
            session
                .set_thinking_level(arg)
                .map(|()| CommandAction::Output(format!("thinking set to {}", arg.trim())))
        }),
        CommandActionKind::ShowUsage => Some(
            session
                .cost_report()
                .map(|report| CommandAction::Output(format_cost_report(&report))),
        ),
        CommandActionKind::ListExtensions => {
            let (generation, extensions) = session.extension_infos();
            Some(Ok(CommandAction::Output(
                crate::host::commands::format_extensions_report(generation, &extensions),
            )))
        }
        CommandActionKind::ReloadExtensions => {
            Some(session.try_reload_extensions().map(|reloaded| {
                if reloaded {
                    CommandAction::Output("extensions reloaded".to_string())
                } else {
                    CommandAction::Output("extensions unchanged".to_string())
                }
            }))
        }
        CommandActionKind::ReloadResources => Some(session.reload_resources().map(|report| {
            CommandAction::Output(format!(
                "reloaded resources (added={}, updated={}, removed={}, invalid={})",
                report.added.len(),
                report.updated.len(),
                report.removed.len(),
                report.invalid.len()
            ))
        })),
        CommandActionKind::ContinueSession => {
            let note = if arg.is_empty() {
                "Previous execution was interrupted. Inspect current state before repeating any action that may already have completed."
            } else {
                arg
            };
            Some(Ok(CommandAction::Input(note.to_string())))
        }
        _ => None,
    }
}

/// Handle one slash command line (e.g. "/model gpt-4o").
pub async fn handle_command(
    session: &mut CodingSession,
    line: &str,
) -> Result<CommandAction, LoomError> {
    let trimmed = line.trim();
    let without_slash = trimmed.strip_prefix('/').unwrap_or(trimmed);
    let (name, arg) = match without_slash.split_once(char::is_whitespace) {
        Some((name, rest)) => (name, rest.trim()),
        None => (without_slash, ""),
    };

    if name == "quit" {
        return Ok(CommandAction::Quit);
    }

    // Consult the host CommandRegistry descriptor before executing server-side
    // so disabled built-ins, extension overrides, and aliases all behave
    // identically to the TUI and app-server frontends.
    if let Some(info) = session.resolve_command_info(name)
        && info.source.as_deref() == Some("builtin")
        && let Some(action) = info.action
        && let Some(result) = handle_repl_action(session, action.kind, arg).await
    {
        return result;
    }

    match session.run_command_outcome(name, arg).await {
        Ok(outcome) => match outcome.output_action {
            CommandOutputAction::SubmitToModel => {
                if outcome.output.trim().is_empty() {
                    Ok(CommandAction::Output(String::new()))
                } else {
                    Ok(CommandAction::Input(outcome.output))
                }
            }
            CommandOutputAction::Silent => Ok(CommandAction::Silent),
            CommandOutputAction::Display | _ => Ok(CommandAction::Output(outcome.output)),
        },
        Err(error) if error.kind == ErrorKind::NotFound => {
            if loom_runtime::is_reserved_skill_prefix(name)
                || session.resolve_command_info(name).is_some()
            {
                return Err(error);
            }
            Ok(CommandAction::Output(format!(
                "unknown command: /{name}; commands: {}; prompt templates are also available as /<name> [args]",
                command_names()
            )))
        }
        Err(error) => Err(error),
    }
}

/// Writer wrapper that shares a writer across the REPL loop and the renderer.
struct SharedWriter<W: Write>(Rc<RefCell<W>>);

impl<W: Write> Write for SharedWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.borrow_mut().write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.borrow_mut().flush()
    }
}

fn write_out<W: Write>(out: &Rc<RefCell<W>>, text: &str) {
    let mut guard = out.borrow_mut();
    let _ = guard.write_all(text.as_bytes());
    let _ = guard.flush();
}

fn writeln_out<W: Write>(out: &Rc<RefCell<W>>, text: &str) {
    let mut guard = out.borrow_mut();
    let _ = guard.write_all(text.as_bytes());
    let _ = guard.write_all(b"\n");
    let _ = guard.flush();
}

fn drain_ui_commands(
    ui: &mut ReplUiPump,
    ui_rx: &mut tokio::sync::mpsc::UnboundedReceiver<UiCommand>,
    ui_rx_open: &mut bool,
    write: &dyn Fn(&str),
) {
    while *ui_rx_open {
        match ui_rx.try_recv() {
            Ok(command) => ui.handle_command(command, write),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty) => break,
            Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                *ui_rx_open = false;
                break;
            }
        }
    }
}

fn approval_prompt(approval: &ApprovalRequest) -> String {
    let arguments = serde_json::to_string(&approval.request.arguments)
        .unwrap_or_else(|_| approval.request.arguments.to_string());
    format!(
        "approve tool {} {}? [y/N/a]",
        approval.request.tool_name, arguments
    )
}

fn answer_approval(
    out: &Rc<RefCell<impl Write>>,
    approval: ApprovalRequest,
    answer: &str,
    workspace: &std::path::Path,
    protected_paths: &[String],
) -> Vec<PermissionRule> {
    let normalized = answer.trim().to_ascii_lowercase();
    if normalized.starts_with('y') {
        let _ = approval.respond_to.send(PermissionDecision::allow());
        writeln_out(out, "(approved)");
        Vec::new()
    } else if normalized == "a" || normalized == "always" {
        if approval.request.approval_mode == loom_core::ApprovalMode::UserOnce {
            let _ = approval.respond_to.send(PermissionDecision::allow());
            writeln_out(
                out,
                "(approved once; single-use approval cannot create a reusable rule)",
            );
            return Vec::new();
        }
        let rules =
            scoped_always_allow_rules_checked(&approval.request, Some(workspace), protected_paths);
        let _ = approval.respond_to.send(PermissionDecision::allow());
        match rules {
            Ok(rules) if !rules.is_empty() => {
                writeln_out(out, &format!("(approved; saved {} rule(s))", rules.len()));
                rules
            }
            Ok(_) => {
                writeln_out(
                    out,
                    "(approved once; no scoped always-allow rule available)",
                );
                Vec::new()
            }
            Err(reason) => {
                writeln_out(
                    out,
                    &format!("(approved once; no scoped always-allow rule: {reason})"),
                );
                Vec::new()
            }
        }
    } else {
        let _ = approval
            .respond_to
            .send(PermissionDecision::deny("denied by user"));
        writeln_out(out, "(denied)");
        Vec::new()
    }
}

#[allow(clippy::too_many_arguments)]
fn should_auto_approve_same_turn(
    request: &loom_core::PermissionRequest,
    new_rules: &[PermissionRule],
    mode: &loom_core::PermissionMode,
    base_rules: &[PermissionRule],
    workspace: &std::path::Path,
    protected_paths: &[String],
    plan: &crate::permission::PlanModeState,
    overlays: &[Arc<dyn loom_runtime::PermissionOverlay>],
) -> bool {
    if new_rules.is_empty() || request.approval_mode == loom_core::ApprovalMode::UserOnce {
        return false;
    }
    let mut rules = base_rules.to_vec();
    for rule in new_rules {
        if !rules.contains(rule) {
            rules.push(rule.clone());
        }
    }
    let engine = loom_policy::PolicyEngine::with_rules(mode.clone(), rules)
        .with_workspace_root(workspace.to_path_buf())
        .with_protected_paths(protected_paths.to_vec());
    let has_matching_rule = engine.has_matching_rule(request);
    let policy = crate::permission::CodingPermissionPolicy::new(engine, plan.clone());
    let mut decision = loom_core::PermissionPolicy::evaluate(&policy, request);
    for overlay in overlays {
        decision = overlay.overlay(request, decision, has_matching_rule);
    }
    matches!(decision, PermissionDecision::Allow)
}

enum PendingPrompt {
    Approval(Box<ApprovalRequest>),
    UserInput(UserInputRequest),
}

/// Interactive line REPL reading from stdin.
pub async fn run_repl(session: CodingSession) -> Result<(), LoomError> {
    // Only an interactive terminal treats typed lines as steering input during a
    // turn; piped scripts must run their lines strictly in order.
    let steer_during_turn = std::io::stdin().is_terminal();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        for line in stdin.lock().lines() {
            match line {
                Ok(line) => {
                    if tx.send(line).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });
    let lines = futures::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|line| (line, rx))
    });
    run_repl_with_lines_mode(session, lines, std::io::stdout(), steer_during_turn).await
}

/// Testable REPL loop driven by a stream of input lines and a writer.
pub async fn run_repl_with_lines<W: Write>(
    session: CodingSession,
    lines: impl futures::Stream<Item = String>,
    out: W,
) -> Result<(), LoomError> {
    run_repl_with_lines_mode(session, lines, out, true).await
}

/// Like [`run_repl_with_lines`], with explicit control over whether lines
/// arriving during a running turn are treated as steering input.
pub async fn run_repl_with_lines_mode<W: Write>(
    mut session: CodingSession,
    lines: impl futures::Stream<Item = String>,
    out: W,
    steer_during_turn: bool,
) -> Result<(), LoomError> {
    let mut lines = std::pin::pin!(lines);
    let out = Rc::new(RefCell::new(out));
    let mut approval_rx = session.install_interactive_broker();
    let mut user_input_rx = session.install_interactive_user_input();
    let (ui_broker, mut ui_rx) = repl_ui::channel();
    let broker: Arc<dyn loom_app_server::ExtensionUiBroker> = Arc::new(ui_broker.clone());
    session.set_extension_ui_broker(Some(broker));
    let mut ui = ReplUiPump::new(ui_broker);
    let mut ui_rx_open = true;
    let write_ui = |text: &str| write_out(&out, text);
    let workspace = session.workspace().to_path_buf();
    let blob_store = session.blob_store();

    writeln_out(
        &out,
        &format!(
            "loom — session {} — model {} ({})  (/quit to exit)",
            session.session_id(),
            session.model(),
            session.provider_name()
        ),
    );
    for line in session.take_extension_errors() {
        writeln_out(&out, &format!("extension error: {line}"));
    }

    loop {
        if ui.wants_line() {
            tokio::select! {
                maybe_cmd = ui_rx.recv(), if ui_rx_open => match maybe_cmd {
                    Some(command) => ui.handle_command(command, &write_ui),
                    None => ui_rx_open = false,
                },
                maybe_line = lines.next() => match maybe_line {
                    Some(line) => ui.handle_line(&line, &write_ui),
                    None => {
                        ui.handle_eof(&write_ui);
                        write_out(&out, "\n");
                        break;
                    }
                },
            }
            continue;
        }
        write_out(&out, "> ");
        let Some(line) = lines.next().await else {
            write_out(&out, "\n");
            break;
        };
        session.reload_extensions();
        for line in session.take_extension_errors() {
            writeln_out(&out, &format!("extension error: {line}"));
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("/ext")
            && rest.starts_with(char::is_whitespace)
            && !rest.trim().is_empty()
            && !rest.trim().eq_ignore_ascii_case("reload")
            && session
                .resolve_command_info("ext")
                .is_some_and(|info| info.source.as_deref() == Some("builtin"))
        {
            if let Err(error) =
                run_ext_interactive(&mut session, rest.trim(), &mut lines, &out).await
            {
                writeln_out(&out, &format!("error: {error}"));
            }
            continue;
        }
        let turn_text = if is_command(trimmed) {
            let command = handle_command(&mut session, trimmed);
            futures::pin_mut!(command);
            let mut command_lines_open = true;
            let outcome = loop {
                let wants_line = ui.wants_line() && command_lines_open;
                tokio::select! {
                    outcome = &mut command => break outcome,
                    maybe_cmd = ui_rx.recv(), if ui_rx_open => match maybe_cmd {
                        Some(command) => ui.handle_command(command, &write_ui),
                        None => ui_rx_open = false,
                    },
                    maybe_line = lines.next(), if wants_line => match maybe_line {
                        Some(line) => ui.handle_line(&line, &write_ui),
                        None => {
                            ui.handle_eof(&write_ui);
                            command_lines_open = false;
                        }
                    },
                }
            };
            drain_ui_commands(&mut ui, &mut ui_rx, &mut ui_rx_open, &write_ui);
            match outcome {
                Ok(CommandAction::Output(text)) => {
                    writeln_out(&out, &text);
                    continue;
                }
                Ok(CommandAction::Silent) => continue,
                Ok(CommandAction::Quit) => break,
                Ok(CommandAction::Input(text)) => text,
                Err(error) => {
                    writeln_out(&out, &format!("error: {error}"));
                    continue;
                }
            }
        } else {
            trimmed.to_string()
        };

        let input = match try_build_input(&turn_text, &workspace, blob_store.as_ref()).await {
            Ok(input) => input,
            Err(error) => {
                writeln_out(&out, &format!("error: {error}"));
                continue;
            }
        };
        let mut new_rules: Vec<PermissionRule> = Vec::new();
        let protected_paths = session.protected_paths();
        let plan_state = session.plan_state();
        let overlays = session.services().permission_overlays().to_vec();
        let live_permissions = session.live_permission_source();
        let fallback_mode = session.permission_mode().clone();
        let fallback_rules = session.permission_rules();
        let turn_result = {
            let cancel = CancellationToken::new();
            let steer = steer_during_turn.then(|| session.prepare_turn_steering());
            let mut renderer = Renderer::new(SharedWriter(Rc::clone(&out)));
            let mut on_event = |event: &loom_core::AgentEvent| renderer.render(event);
            let turn_fut = session.run_turn(input, cancel.clone(), &mut on_event);
            futures::pin_mut!(turn_fut);
            let mut lines_open = true;
            let mut pending_prompts: std::collections::VecDeque<PendingPrompt> =
                std::collections::VecDeque::new();
            loop {
                let ui_wants_line = ui.wants_line();
                tokio::select! {
                    result = &mut turn_fut => break result,
                    maybe_cmd = ui_rx.recv(), if ui_rx_open => match maybe_cmd {
                        Some(command) => ui.handle_command(command, &write_ui),
                        None => ui_rx_open = false,
                    },
                    Some(approval) = approval_rx.recv() => {
                        let (eval_mode, eval_rules) = match &live_permissions {
                            Some(source) => (source.mode(), source.rules()),
                            None => (fallback_mode.clone(), fallback_rules.clone()),
                        };
                        let auto_allowed = should_auto_approve_same_turn(
                            &approval.request,
                            &new_rules,
                            &eval_mode,
                            &eval_rules,
                            &workspace,
                            &protected_paths,
                            &plan_state,
                            &overlays,
                        );
                        if auto_allowed {
                            let _ = approval.respond_to.send(PermissionDecision::allow());
                            writeln_out(&out, "(approved)");
                        } else if lines_open {
                            writeln_out(&out, &approval_prompt(&approval));
                            pending_prompts.push_back(PendingPrompt::Approval(Box::new(approval)));
                        } else {
                            let _ = approval
                                .respond_to
                                .send(PermissionDecision::deny("no input available for approval"));
                        }
                    }
                    Some(request) = user_input_rx.recv() => {
                        if lines_open {
                            write_out(&out, &format!("{}\n> ", request.prompt));
                            pending_prompts.push_back(PendingPrompt::UserInput(request));
                        } else {
                            let _ = request
                                .respond_to
                                .send(Err("no input available".to_string()));
                        }
                    }
                    maybe_line = lines.next(), if lines_open && (ui_wants_line || steer_during_turn || !pending_prompts.is_empty()) => {
                        match maybe_line {
                            Some(line) => {
                                if ui.wants_line() {
                                    ui.handle_line(&line, &write_ui);
                                } else {
                                match pending_prompts.pop_front() {
                                    Some(PendingPrompt::Approval(approval)) => {
                                        new_rules.extend(answer_approval(
                                            &out,
                                            *approval,
                                            &line,
                                            &workspace,
                                            &protected_paths,
                                        ));
                                    }
                                    Some(PendingPrompt::UserInput(request)) => {
                                        let _ = request.respond_to.send(Ok(line));
                                    }
                                    None => {
                                        let trimmed = line.trim();
                                        if trimmed == "/quit" {
                                            cancel.cancel();
                                        } else if !trimmed.is_empty()
                                            && let Some(steer) = &steer
                                        {
                                            match try_build_input(
                                                trimmed,
                                                &workspace,
                                                blob_store.as_ref(),
                                            )
                                            .await
                                            {
                                                Ok(input) => {
                                                    steer.steer(input);
                                                    writeln_out(
                                                        &out,
                                                        "(queued steering input)",
                                                    );
                                                }
                                                Err(error) => writeln_out(
                                                    &out,
                                                    &format!("error: {error}"),
                                                ),
                                            }
                                        }
                                    }
                                }
                                }
                            }
                            None => {
                                ui.handle_eof(&write_ui);
                                // No client input can answer pending prompts: fail closed.
                                while let Some(prompt) = pending_prompts.pop_front() {
                                    match prompt {
                                        PendingPrompt::Approval(approval) => {
                                            let _ = approval.respond_to.send(PermissionDecision::deny(
                                                "no input available for approval",
                                            ));
                                        }
                                        PendingPrompt::UserInput(request) => {
                                            let _ = request
                                                .respond_to
                                                .send(Err("no input available".to_string()));
                                        }
                                    }
                                }
                                lines_open = false;
                            }
                        }
                    }
                    _ = tokio::signal::ctrl_c() => {
                        cancel.cancel();
                        writeln_out(&out, "\n[cancelling...]");
                    }
                }
            }
        };
        drain_ui_commands(&mut ui, &mut ui_rx, &mut ui_rx_open, &write_ui);
        for rule in new_rules {
            if let Err(error) = session.add_permission_rule(rule) {
                writeln_out(
                    &out,
                    &format!("(failed to persist permission rule: {error})"),
                );
            }
        }
        if let Err(error) = turn_result {
            writeln_out(&out, &format!("error: {error}"));
        }
        for line in session.take_extension_errors() {
            writeln_out(&out, &format!("extension error: {line}"));
        }
    }
    session.set_extension_ui_broker(None);
    ui.shutdown("line REPL closed");
    session.shutdown_async().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use loom_testing::ScriptedProvider;

    fn test_config() -> Config {
        Config {
            model: Some("test-model".to_string()),
            provider: Some("openai".to_string()),
            ..Config::default()
        }
    }

    #[tokio::test]
    async fn disabled_builtin_action_command_is_not_dispatched_by_repl() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = test_config();
        config.builtins.disabled = vec!["command:cost".to_string()];
        let provider = Arc::new(ScriptedProvider::new(vec![]));
        let mut session = CodingSession::builder(dir.path())
            .config(config)
            .provider(provider)
            .build()
            .unwrap();

        assert!(session.resolve_command_info("cost").is_none());
        let action = handle_command(&mut session, "/cost").await.unwrap();
        match action {
            CommandAction::Output(text) => {
                assert!(
                    text.contains("unknown command: /cost"),
                    "expected unknown command for disabled /cost, got: {text}"
                );
            }
            other => panic!("expected Output, got {other:?}"),
        }
    }

    #[cfg(feature = "scripting")]
    #[tokio::test]
    async fn extension_override_takes_precedence_over_repl_builtin_action() {
        let dir = tempfile::tempdir().unwrap();
        let ext_dir = dir.path().join(".loom/extensions");
        std::fs::create_dir_all(&ext_dir).unwrap();
        std::fs::write(
            ext_dir.join("cost_override.lua"),
            r#"
loom.register_command{
  name = "cost",
  description = "Custom cost report",
  execute = function(args) return "custom-cost:" .. args end,
}
"#,
        )
        .unwrap();
        let mut config = test_config();
        config.trust_project = true;
        let provider = Arc::new(ScriptedProvider::new(vec![]));
        let mut session = CodingSession::builder(dir.path())
            .config(config)
            .provider(provider)
            .build()
            .unwrap();

        let action = handle_command(&mut session, "/cost summary").await.unwrap();
        assert_eq!(
            action,
            CommandAction::Output("custom-cost:summary".to_string())
        );
    }

    #[tokio::test]
    async fn descriptor_action_commands_and_quit_still_dispatch() {
        let dir = tempfile::tempdir().unwrap();
        let provider = Arc::new(ScriptedProvider::new(vec![]));
        let mut session = CodingSession::builder(dir.path())
            .config(test_config())
            .provider(provider)
            .build()
            .unwrap();

        assert_eq!(
            handle_command(&mut session, "/quit").await.unwrap(),
            CommandAction::Quit
        );
        match handle_command(&mut session, "/cost").await.unwrap() {
            CommandAction::Output(text) => assert_eq!(text, "no usage recorded"),
            other => panic!("expected Output, got {other:?}"),
        }
        match handle_command(&mut session, "/MODEL").await.unwrap() {
            CommandAction::Output(text) => assert!(text.starts_with("model: "), "{text}"),
            other => panic!("expected Output, got {other:?}"),
        }
    }

    #[test]
    fn same_turn_auto_approval_enforces_user_once_protected_paths_base_deny_and_overlays() {
        use loom_core::{ApprovalMode, PermissionMode, PermissionRequest};

        struct DenyAllOverlay;
        impl loom_runtime::PermissionOverlay for DenyAllOverlay {
            fn overlay(
                &self,
                _request: &PermissionRequest,
                _base: PermissionDecision,
                _base_has_matching_rule: bool,
            ) -> PermissionDecision {
                PermissionDecision::deny("blocked by overlay")
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let cfg_dir = dir.path().join("cfg");
        let protected = crate::permission::coding_protected_paths(Some(&cfg_dir));
        let plan = crate::permission::PlanModeState::new(&ws, "sess-repl");
        let allow_rule = PermissionRule::new("write", PermissionDecision::allow());

        let mut normal = PermissionRequest::new(
            "r1",
            "write",
            serde_json::json!({ "path": "src/lib.rs" }),
            PermissionMode::default(),
            false,
        );
        normal.annotations.file_edit_hint = true;
        normal.annotations.path_arg = Some("path".to_string());

        assert!(should_auto_approve_same_turn(
            &normal,
            std::slice::from_ref(&allow_rule),
            &PermissionMode::default(),
            &[],
            &ws,
            &protected,
            &plan,
            &[],
        ));

        // ApprovalMode::UserOnce must NEVER auto-approve from remembered rules.
        let mut once = normal.clone();
        once.approval_mode = ApprovalMode::UserOnce;
        assert!(!should_auto_approve_same_turn(
            &once,
            std::slice::from_ref(&allow_rule),
            &PermissionMode::default(),
            &[],
            &ws,
            &protected,
            &plan,
            &[],
        ));

        // Protected paths must NOT auto-approve even when a matching rule exists.
        let mut protected_req = normal.clone();
        protected_req.arguments = serde_json::json!({ "path": ".git/config" });
        assert!(!should_auto_approve_same_turn(
            &protected_req,
            std::slice::from_ref(&allow_rule),
            &PermissionMode::default(),
            &[],
            &ws,
            &protected,
            &plan,
            &[],
        ));

        // Explicit deny rule in base_rules keeps precedence over same-turn allow rule.
        assert!(!should_auto_approve_same_turn(
            &normal,
            std::slice::from_ref(&allow_rule),
            &PermissionMode::default(),
            &[PermissionRule::new(
                "write",
                PermissionDecision::deny("explicit deny"),
            )],
            &ws,
            &protected,
            &plan,
            &[],
        ));

        // Overlays can block same-turn auto-approval.
        let overlays: Vec<Arc<dyn loom_runtime::PermissionOverlay>> =
            vec![Arc::new(DenyAllOverlay)];
        assert!(!should_auto_approve_same_turn(
            &normal,
            std::slice::from_ref(&allow_rule),
            &PermissionMode::default(),
            &[],
            &ws,
            &protected,
            &plan,
            &overlays,
        ));
    }

    #[test]
    fn answer_approval_always_refuses_rule_derivation_for_protected_path() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let protected = crate::permission::coding_protected_paths(Some(&dir.path().join("cfg")));
        let mut req = loom_core::PermissionRequest::new(
            "r-prot",
            "write",
            serde_json::json!({ "path": ".git/hooks/pre-commit" }),
            loom_core::PermissionMode::default(),
            false,
        );
        req.annotations.file_edit_hint = true;
        req.annotations.path_arg = Some("path".to_string());
        let (tx, _rx) = tokio::sync::oneshot::channel();
        let approval = ApprovalRequest {
            interaction_id: "i-prot".to_string(),
            request: req,
            respond_to: tx,
        };
        let out = Rc::new(RefCell::new(Vec::<u8>::new()));
        let rules = answer_approval(&out, approval, "always", &ws, &protected);
        assert!(
            rules.is_empty(),
            "protected path must not derive always-allow rules: {rules:?}"
        );
    }
}
