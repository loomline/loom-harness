//! Prompt submission and slash-command dispatch.

use std::collections::BTreeSet;
use std::path::PathBuf;

use loom_app_client::methods;
use loom_app_client::{
    ClientError, CommandAction, CommandActionKind, CommandOutputAction, CommandRunResult,
    PromptContent,
};

use crate::editor::Composer;
use crate::slash::{
    LocalCommandId, SlashCommand, SlashInvocation, lookup_local_command, parse_slash,
};
use crate::term::TerminalMode;
use crate::transcript::NoticeLevel;

use super::effects::{Effect, ForkChoice, SessionTarget};
use super::modals::{Modal, PickerMode, model_matches_current};
use super::state::{AppState, PendingPrompt, PendingPromptDraft};

impl AppState {
    /// Emit a warning notice and status hint when a mutating command or prompt
    /// is attempted on a read-only tab.
    pub(super) fn reject_read_only(&mut self, action: &str) -> Vec<Effect> {
        let label = self.read_only_label().unwrap_or("read-only");
        let message = format!("session is {label}; {action} disabled");
        self.status_hint = Some(message.clone());
        self.transcript.push_notice(message, NoticeLevel::Warning);
        Vec::new()
    }

    /// Apply a `command/run` result for the session it was queued against.
    ///
    /// A command queued while a session switch was in flight can complete
    /// after the tab already shows another session. Its output belongs to the
    /// originating session: a submit-to-model result must never be prompted
    /// into the new session, and display output or errors must not appear in
    /// the new session's transcript, so only a status hint records the drop.
    pub(crate) fn apply_command_run_outcome(
        &mut self,
        session_id: &str,
        name: &str,
        result: Result<CommandRunResult, ClientError>,
    ) -> Vec<Effect> {
        if session_id != self.session_id {
            self.status_hint = Some(format!(
                "/{name} finished in session {session_id}; result not shown"
            ));
            return Vec::new();
        }
        let outcome = match result {
            Ok(outcome) => outcome,
            Err(error) => {
                self.report_error(&format!("/{name}"), &error);
                return Vec::new();
            }
        };
        if outcome.output_action == CommandOutputAction::SubmitToModel {
            if self.read_only {
                return self.reject_read_only(&format!("/{name}"));
            }
            if outcome.output.trim().is_empty() {
                return self.command_refresh_effects();
            }
            self.transcript.scroll_bottom();
            let behavior = self.streaming_behavior(false, self.running);
            let prompt_id = self.allocate_prompt_id();
            self.pending_prompts.insert(
                prompt_id,
                PendingPrompt {
                    session_id: self.session_id.clone(),
                    draft: None,
                },
            );
            let mut effects = vec![Effect::Prompt {
                prompt_id,
                content: vec![PromptContent::Text {
                    text: outcome.output,
                }],
                behavior,
                record_history: false,
            }];
            effects.extend(self.command_refresh_effects());
            return effects;
        }
        if outcome.output_action == CommandOutputAction::Silent {
            return self.command_refresh_effects();
        }
        let text = if outcome.output.is_empty() {
            "command completed".to_string()
        } else {
            outcome.output
        };
        self.transcript.push_notice(text, NoticeLevel::Dim);
        self.command_refresh_effects()
    }

    /// Effects queued after a display or silent server command completes so
    /// header metadata, palette commands, and model listings stay current.
    fn command_refresh_effects(&self) -> Vec<Effect> {
        let mut effects = vec![Effect::RefreshSnapshot];
        if self.method_supported(methods::COMMAND_LIST) {
            effects.push(Effect::RefreshCommands);
        }
        if self.method_supported(methods::MODEL_LIST) {
            effects.push(Effect::LoadModels);
        }
        effects
    }

    /// Submit the composer contents (or run a slash command).
    ///
    /// `follow_up` is true for Alt+Enter: the prompt is always sent with
    /// [`StreamingBehavior::FollowUp`]. Plain Enter sends [`StreamingBehavior::Steer`]
    /// while a turn is running when the server advertises steering, and
    /// `FollowUp` otherwise.
    ///
    /// Slash commands clear the composer and palette, are not pushed to input
    /// history, and require an empty attachment list. Normal prompts push
    /// their expanded text to history when the text is not whitespace-only.
    pub(crate) fn submit(&mut self, follow_up: bool) -> Vec<Effect> {
        let text = self.composer.expanded_text();
        let text_is_blank = text.trim().is_empty();
        if text_is_blank && self.attachments.is_empty() {
            return Vec::new();
        }
        let search_effects = self.reset_file_search();
        self.triggers.reset();
        self.command_completion.reset();

        let invocation = if self.attachments.is_empty() {
            slash_invocation_from_typed_atoms(&self.composer, &text)
        } else {
            None
        };
        if let Some(invocation) = invocation {
            self.composer.set_text("");
            self.vim.after_submit();
            self.palette.reset();
            self.attachments.clear();
            let mut effects = search_effects;
            effects.extend(self.dispatch_slash(&invocation.name, &invocation.arguments));
            return effects;
        }

        if self.read_only {
            let label = self.read_only_label().unwrap_or("read-only");
            self.status_hint = Some(format!("session is {label}; prompt submission disabled"));
            return search_effects;
        }

        let typed_prefix = self.composer.leading_typed_text();
        if !self.composer.starts_with_paste_atom()
            && let Some((spec, rest)) =
                crate::input_prefix::match_input_prefix(&self.input_prefixes, &text)
            && typed_prefix.starts_with(spec.prefix.as_str())
            && !rest.trim().is_empty()
        {
            if !self.attachments.is_empty() {
                let message = format!(
                    "cannot run {} command with pending attachments; remove attachments first",
                    spec.prefix
                );
                self.status_hint = Some(message.clone());
                self.transcript.push_notice(message, NoticeLevel::Warning);
                return search_effects;
            }
            let name = spec.command.clone();
            let arguments = rest.trim().to_string();
            self.composer
                .push_history_atoms(self.composer.atoms().to_vec());
            self.composer.set_text("");
            self.vim.after_submit();
            self.palette.reset();
            let mut effects = search_effects;
            effects.push(Effect::RunCommand { name, arguments });
            return effects;
        }

        if let Some(mut dm_effects) = self.try_route_dm_submit(follow_up) {
            let mut effects = search_effects;
            effects.append(&mut dm_effects);
            return effects;
        }

        let mut content = Vec::new();
        let saved_atoms = if !text_is_blank {
            content.push(PromptContent::Text { text: text.clone() });
            self.composer.atoms().to_vec()
        } else {
            Vec::new()
        };
        let saved_attachments: Vec<_> = self.attachments.drain(..).collect();
        for chip in &saved_attachments {
            content.push(PromptContent::Attachment {
                attachment: chip.attachment.clone(),
            });
        }
        let behavior = self.streaming_behavior(follow_up, self.running);
        if !text_is_blank {
            self.composer.push_history_atoms(saved_atoms.clone());
        }
        let prompt_id = self.allocate_prompt_id();
        self.pending_prompts.insert(
            prompt_id,
            PendingPrompt {
                session_id: self.session_id.clone(),
                draft: Some(PendingPromptDraft {
                    atoms: saved_atoms,
                    attachments: saved_attachments,
                }),
            },
        );
        self.composer.set_text("");
        self.vim.after_submit();
        self.palette.reset();
        self.transcript.scroll_bottom();
        let mut effects = search_effects;
        effects.push(Effect::Prompt {
            prompt_id,
            content,
            behavior,
            record_history: true,
        });
        effects
    }

    /// Dispatch a slash command string programmatically without modifying
    /// composer text or input history.
    pub(crate) fn submit_command(&mut self, raw: &str) -> Vec<Effect> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Vec::new();
        }
        if let Some(invocation) = parse_slash(trimmed) {
            return self.dispatch_slash(&invocation.name, &invocation.arguments);
        }
        let split = trimmed.find(char::is_whitespace).unwrap_or(trimmed.len());
        let name = &trimmed[..split];
        let arguments = trimmed[split..].trim();
        self.dispatch_slash(name, arguments)
    }

    pub(super) fn dispatch_slash(&mut self, original_name: &str, arguments: &str) -> Vec<Effect> {
        let name = original_name.to_ascii_lowercase();
        let local_def = lookup_local_command(&name);
        let is_local_name = local_def.is_some();
        // Check merged visible commands first so local commands stay protected
        // unless a server descriptor explicitly set `overrides_local: true`.
        if let Some(command) = self
            .commands
            .iter()
            .find(|command| command.name.eq_ignore_ascii_case(&name))
            .cloned()
        {
            if command.local {
                if let Some(def) = local_def {
                    return self.dispatch_local_slash(def.id, arguments);
                }
                self.transcript
                    .push_error(format!("unknown command: /{original_name}"));
                return Vec::new();
            }
            return self.dispatch_server_command(command, arguments);
        }
        // Hidden server commands are omitted from `self.commands` but remain
        // dispatchable by canonical name (still protecting local UI commands
        // unless `overrides_local: true`).
        if let Some(server) = self
            .server_commands
            .iter()
            .find(|command| {
                command.hidden
                    && (!is_local_name || command.overrides_local)
                    && command.name.eq_ignore_ascii_case(&name)
            })
            .cloned()
        {
            return self.dispatch_server_command(server, arguments);
        }
        // Surviving aliases on merged server commands (local-colliding aliases
        // without `overrides_local` were already stripped by `merge_commands`).
        if let Some(command) = self
            .commands
            .iter()
            .find(|command| {
                !command.local
                    && command
                        .aliases
                        .iter()
                        .any(|alias| alias.eq_ignore_ascii_case(&name))
            })
            .cloned()
        {
            return self.dispatch_server_command(command, arguments);
        }
        if let Some(server) = self
            .server_commands
            .iter()
            .find(|command| {
                command.hidden
                    && (!is_local_name || command.overrides_local)
                    && command
                        .aliases
                        .iter()
                        .any(|alias| alias.eq_ignore_ascii_case(&name))
            })
            .cloned()
        {
            return self.dispatch_server_command(server, arguments);
        }
        if let Some(def) = local_def {
            return self.dispatch_local_slash(def.id, arguments);
        }
        if self.commands.iter().any(|command| {
            command.local
                && command
                    .aliases
                    .iter()
                    .any(|alias| alias.eq_ignore_ascii_case(&name))
        }) && let Some(def) = lookup_local_command(&name)
        {
            return self.dispatch_local_slash(def.id, arguments);
        }
        if self.method_supported(methods::COMMAND_RUN) {
            if self.read_only {
                return self.reject_read_only(&format!("/{original_name}"));
            }
            return vec![Effect::RunCommand {
                name: original_name.to_string(),
                arguments: arguments.to_string(),
            }];
        }
        self.transcript
            .push_error(format!("unknown command: /{original_name}"));
        Vec::new()
    }

    fn dispatch_server_command(&mut self, command: SlashCommand, arguments: &str) -> Vec<Effect> {
        if let Some(action) = command.action {
            return self.dispatch_action(
                &command.name,
                &action,
                command.argument_hint.as_deref(),
                arguments,
            );
        }
        if self.read_only {
            return self.reject_read_only(&format!("/{}", command.name));
        }
        vec![Effect::RunCommand {
            name: command.name,
            arguments: arguments.to_string(),
        }]
    }

    fn dispatch_local_slash(&mut self, id: LocalCommandId, arguments: &str) -> Vec<Effect> {
        match id {
            LocalCommandId::Settings => self.open_settings_modal(),
            LocalCommandId::Display => {
                let trimmed = arguments.trim();
                let mut parts = trimmed.split_whitespace();
                if parts
                    .next()
                    .is_some_and(|w| w.eq_ignore_ascii_case("reflow"))
                {
                    let arg = parts.next();
                    if parts.next().is_some() {
                        self.transcript
                            .push_error("usage: /display reflow [off|nonmux|always]".to_string());
                        return Vec::new();
                    }
                    let next = match arg {
                        None => match self.inline_reflow_mode {
                            crate::term::InlineReflowMode::Off => {
                                crate::term::InlineReflowMode::NonMux
                            }
                            crate::term::InlineReflowMode::NonMux => {
                                crate::term::InlineReflowMode::Always
                            }
                            crate::term::InlineReflowMode::Always => {
                                crate::term::InlineReflowMode::Off
                            }
                        },
                        Some(val) => match crate::term::InlineReflowMode::parse(val) {
                            Some(mode) => mode,
                            None => {
                                self.transcript.push_error(
                                    "usage: /display reflow [off|nonmux|always]".to_string(),
                                );
                                return Vec::new();
                            }
                        },
                    };
                    self.inline_reflow_mode = next;
                    self.mark_preferences_dirty();
                    self.status_hint = Some(format!("inline reflow: {}", next.as_str()));
                    return Vec::new();
                }
                let requested = if trimmed.is_empty() {
                    Some(match self.terminal_mode {
                        TerminalMode::Fullscreen => TerminalMode::Inline,
                        TerminalMode::Inline => TerminalMode::Fullscreen,
                    })
                } else {
                    TerminalMode::parse(trimmed)
                };
                match requested {
                    Some(mode) => {
                        self.mark_preferences_dirty();
                        vec![Effect::SetTerminalMode(mode)]
                    }
                    None => {
                        self.transcript.push_error(
                            "usage: /display [fullscreen|inline|reflow [off|nonmux|always]]"
                                .to_string(),
                        );
                        Vec::new()
                    }
                }
            }
            LocalCommandId::Transcript => self.toggle_transcript_pager(),
            LocalCommandId::Keymap => {
                self.open_info(
                    "Keymap".to_string(),
                    crate::keymap_config::keymap_report(&self.keymap),
                );
                Vec::new()
            }
            LocalCommandId::Vim => {
                let trimmed = arguments.trim();
                let enabled = match trimmed.to_ascii_lowercase().as_str() {
                    "" => !self.vim.enabled(),
                    "on" => true,
                    "off" => false,
                    _ => {
                        self.transcript
                            .push_error("usage: /vim [on|off]".to_string());
                        return Vec::new();
                    }
                };
                self.vim.set_enabled(enabled);
                self.vim.reconcile(self.composer.editor_mut());
                self.mark_preferences_dirty();
                self.status_hint = Some(format!("vim: {}", if enabled { "on" } else { "off" }));
                Vec::new()
            }
            LocalCommandId::Verbose => {
                let trimmed = arguments.trim();
                let enable_verbose = match trimmed.to_ascii_lowercase().as_str() {
                    "" | "toggle" => {
                        !(self.options.thinking_visible && self.options.tools_expanded)
                    }
                    "on" | "verbose" => true,
                    "off" | "compact" => false,
                    _ => {
                        self.transcript
                            .push_error("usage: /verbose [on|off|compact]".to_string());
                        return Vec::new();
                    }
                };
                self.options.thinking_visible = enable_verbose;
                self.options.tools_expanded = enable_verbose;
                self.mark_preferences_dirty();
                self.status_hint = Some(if enable_verbose {
                    "view: verbose (thinking & tools expanded)".to_string()
                } else {
                    "view: compact (Ctrl+T thinking · Ctrl+O tools)".to_string()
                });
                Vec::new()
            }
            LocalCommandId::Reveal => {
                let trimmed = arguments.trim();
                let mode = if trimmed.is_empty() {
                    match self.transcript.reveal_mode() {
                        crate::transcript::StreamingRevealMode::Smooth => {
                            crate::transcript::StreamingRevealMode::Instant
                        }
                        crate::transcript::StreamingRevealMode::Instant => {
                            crate::transcript::StreamingRevealMode::Smooth
                        }
                    }
                } else if let Some(mode) = crate::transcript::StreamingRevealMode::parse(trimmed) {
                    mode
                } else {
                    self.transcript
                        .push_error("usage: /reveal [smooth|instant]".to_string());
                    return Vec::new();
                };
                self.transcript.set_reveal_mode(mode);
                self.mark_preferences_dirty();
                self.status_hint = Some(format!("streaming reveal: {}", mode.as_str()));
                Vec::new()
            }
            LocalCommandId::Diff => {
                let trimmed = arguments.trim();
                let layout = if trimmed.is_empty() {
                    match self.options.diff_layout {
                        crate::diff::DiffLayout::Auto => crate::diff::DiffLayout::Unified,
                        crate::diff::DiffLayout::Unified => crate::diff::DiffLayout::Split,
                        crate::diff::DiffLayout::Split => crate::diff::DiffLayout::Auto,
                    }
                } else if let Some(layout) = crate::diff::DiffLayout::parse(trimmed) {
                    layout
                } else {
                    self.transcript
                        .push_error("usage: /diff [auto|unified|split]".to_string());
                    return Vec::new();
                };
                if self.options.diff_layout != layout {
                    self.options.diff_layout = layout;
                    self.transcript.invalidate_all();
                }
                self.mark_preferences_dirty();
                self.status_hint = Some(format!("diff layout: {}", layout.as_str()));
                Vec::new()
            }
            LocalCommandId::Theme => {
                let themes = super::theme_picker::effective_theme_list(&self.themes);
                let trimmed = arguments.trim();
                if !trimmed.is_empty() {
                    if let Some(found) =
                        themes.iter().find(|t| t.name.eq_ignore_ascii_case(trimmed))
                    {
                        self.set_theme_name(Some(found.name.clone()));
                        self.mark_preferences_dirty();
                        self.status_hint = Some(format!("theme: {}", found.name));
                    } else {
                        self.transcript
                            .push_error(format!("unknown theme: {trimmed}"));
                    }
                    return Vec::new();
                }
                let original_theme = self.theme_name.clone();
                let selected = original_theme
                    .as_deref()
                    .and_then(|name| {
                        themes
                            .iter()
                            .position(|t| t.name.eq_ignore_ascii_case(name))
                    })
                    .unwrap_or(0);
                self.modals.push(Modal::ThemePicker {
                    themes,
                    selected,
                    original_theme,
                });
                Vec::new()
            }
            LocalCommandId::Dequeue => {
                if self.read_only {
                    return self.reject_read_only("dequeue");
                }
                self.request_dequeue_last_input()
            }
            LocalCommandId::Tasks => {
                let args: Vec<&str> = arguments.split_whitespace().collect();
                match args.as_slice() {
                    [] => self.open_tasks_modal(),
                    [verb] if verb.eq_ignore_ascii_case("list") => self.open_tasks_modal(),
                    [verb, task_id] if verb.eq_ignore_ascii_case("stop") => {
                        if self.read_only {
                            return self.reject_read_only("stop task");
                        }
                        if !self.method_supported(methods::TASK_STOP) {
                            self.transcript.push_notice(
                                "task stop is not supported by this server",
                                NoticeLevel::Warning,
                            );
                            return Vec::new();
                        }
                        vec![Effect::TaskStop {
                            session_id: self.session_id.clone(),
                            task_id: (*task_id).to_string(),
                            reason: None,
                        }]
                    }
                    _ => {
                        self.transcript
                            .push_error("usage: /tasks [list|stop <task_id>]".to_string());
                        Vec::new()
                    }
                }
            }
            LocalCommandId::Diagnostics => self.open_diagnostics_modal(),
            LocalCommandId::Help => {
                self.open_help();
                Vec::new()
            }
            LocalCommandId::Quit => {
                self.quit = true;
                vec![Effect::Quit]
            }
        }
    }

    fn dispatch_action(
        &mut self,
        name: &str,
        action: &CommandAction,
        hint: Option<&str>,
        arguments: &str,
    ) -> Vec<Effect> {
        let usage = |hint: Option<&str>| match hint {
            Some(hint) if !hint.is_empty() => format!("usage: /{name} {hint}"),
            _ => format!("usage: /{name}"),
        };
        let trimmed = arguments.trim();
        if self.read_only
            && matches!(
                action.kind,
                CommandActionKind::PickModel
                    | CommandActionKind::PickThinking
                    | CommandActionKind::PickFork
                    | CommandActionKind::Attach
                    | CommandActionKind::NewSession
                    | CommandActionKind::RenameSession
                    | CommandActionKind::Compact
                    | CommandActionKind::PickPermissionMode
                    | CommandActionKind::ReloadExtensions
                    | CommandActionKind::ReloadResources
                    | CommandActionKind::ContinueSession
            )
        {
            return self.reject_read_only(&format!("/{name}"));
        }
        match action.kind {
            CommandActionKind::PickModel => {
                if !trimmed.is_empty() {
                    return vec![Effect::SetModel {
                        model: trimmed.to_string(),
                        provider: None,
                    }];
                }
                let current = self.info.model.clone();
                let current_provider = self.info.provider.clone();
                let selected = self
                    .models
                    .iter()
                    .position(|entry| {
                        model_matches_current(
                            entry,
                            current.as_deref(),
                            current_provider.as_deref(),
                        )
                    })
                    .unwrap_or(0);
                let mut effects = Vec::new();
                if self.method_supported(methods::MODEL_LIST) {
                    effects.push(Effect::LoadModels);
                }
                self.modals.push(Modal::ModelPicker {
                    models: self.models.clone(),
                    selected,
                    filter: Composer::new(),
                    current,
                    current_provider,
                });
                effects
            }
            CommandActionKind::PickSession => {
                let mut filter = Composer::new();
                if !trimmed.is_empty() {
                    filter.set_text(trimmed);
                }
                let loading = self.method_supported(methods::SESSION_LIST);
                let load_id = if loading { self.allocate_modal_id() } else { 0 };
                self.modals.push(Modal::SessionPicker {
                    entries: Vec::new(),
                    loading,
                    load_id,
                    filter,
                    selected: 0,
                    mode: PickerMode::Browse,
                    current_session: Some(self.session_id.clone()),
                });
                if loading {
                    vec![Effect::LoadSessions {
                        request_id: load_id,
                    }]
                } else {
                    Vec::new()
                }
            }
            CommandActionKind::PickThinking => {
                if !trimmed.is_empty() {
                    return vec![Effect::SetThinking(trimmed.to_string())];
                }
                let options = self.thinking_options(action);
                let current = self.info.thinking_level.clone();
                let selected = current
                    .as_deref()
                    .and_then(|level| {
                        options
                            .iter()
                            .position(|candidate| candidate.eq_ignore_ascii_case(level))
                    })
                    .unwrap_or(0);
                self.modals.push(Modal::ThinkingPicker {
                    current,
                    selected,
                    options,
                });
                Vec::new()
            }
            CommandActionKind::PickFork => {
                if trimmed.is_empty() {
                    self.open_fork_picker();
                    Vec::new()
                } else {
                    vec![Effect::Fork(Some(trimmed.to_string()))]
                }
            }
            CommandActionKind::PickTree => {
                if trimmed.is_empty() {
                    if !self.method_supported(methods::SESSION_TREE) {
                        self.transcript.push_notice(
                            "session tree is not supported by this server",
                            NoticeLevel::Warning,
                        );
                        return Vec::new();
                    }
                    self.modals.push(Modal::TreePicker {
                        tree: None,
                        selected: 0,
                        collapsed: BTreeSet::new(),
                        filter_mode: self.tree_default_filter,
                        filter: Composer::new(),
                        searching: false,
                        error: None,
                    });
                    vec![Effect::LoadTree]
                } else {
                    self.transcript.push_error(usage(hint));
                    Vec::new()
                }
            }
            CommandActionKind::Attach => {
                if !self.capabilities.attachments || self.capabilities.media.is_empty() {
                    self.transcript
                        .push_error("attachments are not supported by this server".to_string());
                    Vec::new()
                } else if trimmed.is_empty() {
                    self.transcript.push_error(usage(hint));
                    Vec::new()
                } else {
                    vec![Effect::AttachFile {
                        path: PathBuf::from(trimmed),
                    }]
                }
            }
            CommandActionKind::ShowUsage => {
                self.open_info("Usage".to_string(), self.usage_report_text());
                Vec::new()
            }
            CommandActionKind::NewSession => vec![Effect::OpenSession {
                target: SessionTarget::New { model: None },
            }],
            CommandActionKind::RenameSession => {
                if trimmed.is_empty() {
                    self.transcript.push_error(usage(hint));
                    Vec::new()
                } else {
                    vec![Effect::Rename {
                        session_id: self.session_id.clone(),
                        name: trimmed.to_string(),
                    }]
                }
            }
            CommandActionKind::Compact => vec![Effect::Compact {
                instructions: (!trimmed.is_empty()).then(|| trimmed.to_string()),
            }],
            CommandActionKind::InspectSubsessions => self.open_subsessions_modal(),
            CommandActionKind::JumpPendingApproval => self.jump_pending_approval(None),
            CommandActionKind::InspectBoard => {
                let board_id = (!trimmed.is_empty()).then(|| trimmed.to_string());
                self.open_board_modal(board_id)
            }
            CommandActionKind::InspectArtifacts => {
                let scope_id = (!trimmed.is_empty()).then(|| trimmed.to_string());
                self.open_artifact_modal(scope_id)
            }
            CommandActionKind::PickPermissionMode => {
                if !self.method_supported(methods::SESSION_SET_PERMISSION_MODE) {
                    self.transcript.push_notice(
                        "permission mode switching is not supported by this server",
                        NoticeLevel::Warning,
                    );
                    return Vec::new();
                }
                let effective_modes =
                    super::permission_modes::effective_mode_ids(&self.capabilities);
                if !trimmed.is_empty() {
                    let Some(target_id) =
                        super::permission_modes::resolve_mode_id(&self.capabilities, trimmed)
                    else {
                        let available = if !effective_modes.is_empty() {
                            effective_modes.join(", ")
                        } else {
                            "none".to_string()
                        };
                        self.transcript.push_error(format!(
                            "unknown permission mode: {trimmed} (expected: {available})"
                        ));
                        return Vec::new();
                    };
                    if let Some(desc) = super::permission_modes::resolve_mode_descriptor(
                        &self.capabilities,
                        &target_id,
                    ) {
                        if let Some(disabled) = &desc.disabled_reason {
                            self.transcript.push_notice(
                                format!("permission mode `{}` is disabled: {disabled}", desc.id),
                                NoticeLevel::Warning,
                            );
                            return Vec::new();
                        }
                        if desc.risk == Some(loom_app_client::PermissionModeRisk::High)
                            && self.info.permission_mode.as_deref() != Some(desc.id.as_str())
                        {
                            self.modals.push(
                                super::permission_modes::high_risk_confirmation_modal(
                                    &self.capabilities,
                                    self.info.permission_mode.clone(),
                                    &desc.id,
                                ),
                            );
                            return Vec::new();
                        }
                    }
                    return vec![Effect::SetPermissionMode {
                        mode: target_id,
                        quick_switch_id: None,
                    }];
                }
                if effective_modes.is_empty() {
                    self.transcript
                        .push_notice("no permission modes available", NoticeLevel::Warning);
                    return Vec::new();
                }
                let modes = effective_modes;
                let descriptors = self.capabilities.permission_mode_descriptors.clone();
                let current = self.info.permission_mode.clone();
                let selected = current
                    .as_deref()
                    .and_then(|mode| modes.iter().position(|candidate| candidate == mode))
                    .unwrap_or(0);
                self.modals.push(Modal::PermissionModePicker {
                    modes,
                    descriptors,
                    current,
                    selected,
                    confirming: None,
                });
                Vec::new()
            }
            CommandActionKind::ListExtensions => {
                if !trimmed.is_empty() {
                    self.transcript.push_error(usage(hint));
                    return Vec::new();
                }
                if !self.method_supported(methods::EXTENSION_LIST) {
                    self.transcript.push_notice(
                        "extension listing is not supported by this server",
                        NoticeLevel::Warning,
                    );
                    return Vec::new();
                }
                vec![Effect::ListExtensions]
            }
            CommandActionKind::ReloadExtensions => {
                if !trimmed.is_empty() {
                    self.transcript.push_error(usage(hint));
                    return Vec::new();
                }
                if !self.method_supported(methods::EXTENSION_RELOAD) {
                    self.transcript.push_notice(
                        "extension reload is not supported by this server",
                        NoticeLevel::Warning,
                    );
                    return Vec::new();
                }
                vec![Effect::ReloadExtensions]
            }
            CommandActionKind::ReloadResources => {
                if !trimmed.is_empty() {
                    self.transcript.push_error(usage(hint));
                    return Vec::new();
                }
                if !self.method_supported(methods::RESOURCE_RELOAD) {
                    self.transcript.push_notice(
                        "resource reload is not supported by this server",
                        NoticeLevel::Warning,
                    );
                    return Vec::new();
                }
                vec![Effect::ReloadResources]
            }
            CommandActionKind::ContinueSession => {
                if !self.method_supported(methods::SESSION_CONTINUE) {
                    self.transcript.push_notice(
                        "session continuation is not supported by this server",
                        NoticeLevel::Warning,
                    );
                    return Vec::new();
                }
                if self.status == loom_app_client::SessionStatus::Killed {
                    self.transcript
                        .push_notice("cannot continue a killed session", NoticeLevel::Warning);
                    return Vec::new();
                }
                if self.running {
                    self.transcript.push_notice(
                        "cannot continue while a turn is running",
                        NoticeLevel::Warning,
                    );
                    return Vec::new();
                }
                if !self.resumable && self.pause_reason.is_none() {
                    self.transcript
                        .push_notice("session is not paused or resumable", NoticeLevel::Warning);
                    return Vec::new();
                }
                let recovery_note = (!trimmed.is_empty()).then(|| trimmed.to_string());
                vec![Effect::ContinueSession { recovery_note }]
            }
            _ => {
                self.transcript
                    .push_error(format!("unsupported command action: /{name}"));
                Vec::new()
            }
        }
    }

    fn thinking_options(&self, action: &CommandAction) -> Vec<String> {
        if !action.options.is_empty() {
            return action.options.clone();
        }
        self.info
            .metadata
            .get("thinking_levels")
            .and_then(serde_json::Value::as_array)
            .map(|values| {
                values
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    }

    fn open_fork_picker(&mut self) {
        let mut choices = self.fork_choices.clone();
        choices.push(ForkChoice {
            entry_id: None,
            label: "current leaf".to_string(),
        });
        self.modals.push(Modal::ForkPicker {
            choices,
            selected: 0,
        });
    }

    pub(crate) fn open_help(&mut self) {
        let body = super::help::help_text(&self.keymap, &self.commands);
        self.open_info("Help".to_string(), body);
    }

    fn open_info(&mut self, title: String, body: String) {
        self.modals.push(Modal::Info {
            title,
            body,
            scroll: 0,
        });
    }

    pub(crate) fn usage_report_text(&self) -> String {
        let mut lines = vec![format!("session: {}", self.session_id)];
        if let Some(name) = &self.info.name {
            lines.push(format!("name: {name}"));
        }
        if let Some(model) = &self.info.model {
            lines.push(format!("model: {model}"));
        }
        if let Some(usage) = &self.usage {
            lines.push(format!("input tokens: {}", usage.input_tokens));
            lines.push(format!("output tokens: {}", usage.output_tokens));
            lines.push(format!(
                "cache read tokens: {}",
                usage.cache_read_input_tokens
            ));
            lines.push(format!(
                "cache write tokens: {}",
                usage.cache_creation_input_tokens
            ));
            match usage.cost_usd {
                Some(cost) => lines.push(format!("cost: ${cost:.6}")),
                None => lines.push("cost: unpriced".to_string()),
            }
        } else {
            lines.push("usage: no usage recorded".to_string());
        }
        if let Some(context) = &self.context {
            lines.push(format!(
                "context: {} / {} tokens",
                context.prompt_tokens, context.context_window
            ));
            if let Some(pct) = crate::view::format::format_session_cache_hit(context) {
                lines.push(format!("session cache hit: {pct}"));
            }
            if let Some(missed) = context.session_missed_cache_tokens {
                lines.push(format!("session missed cache tokens: {missed}"));
            }
            if let Some(missed) = context.missed_cache_tokens
                && missed > 0
            {
                lines.push(format!("last call missed cache tokens: {missed}"));
            }
        }
        lines.join("\n")
    }
}

/// Parse a leading slash command only when the `/<name>` token (and its
/// separating whitespace when followed by arguments) came from typed text
/// rather than an expanded paste block.
fn slash_invocation_from_typed_atoms(composer: &Composer, text: &str) -> Option<SlashInvocation> {
    if composer.starts_with_paste_atom() {
        return None;
    }
    let invocation = parse_slash(text)?;
    let typed_prefix = composer.leading_typed_text();
    let name_end = 1 + invocation.name.len();
    if typed_prefix.len() < name_end {
        return None;
    }
    if text.len() > name_end && typed_prefix.len() == name_end {
        return None;
    }
    Some(invocation)
}

#[cfg(test)]
#[path = "commands_tests.rs"]
mod tests;
