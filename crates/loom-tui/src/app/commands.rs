//! Prompt submission and slash-command dispatch.

use std::collections::BTreeSet;
use std::path::PathBuf;

use loom_app_client::methods;
use loom_app_client::{
    ClientError, CommandAction, CommandActionKind, CommandOutputAction, CommandRunResult,
    PromptContent,
};

use crate::action::Action;
use crate::editor::Composer;
use crate::input::KeyStroke;
use crate::keymap::{Context, KeyMap};
use crate::keymap_config::{key_label, keymap_report, sanitize_single_line};
use crate::slash::{SlashCommand, parse_slash};
use crate::term::TerminalMode;
use crate::transcript::NoticeLevel;

use super::effects::{Effect, ForkChoice, SessionTarget};
use super::modals::{Modal, PickerMode, model_matches_current};
use super::state::{AppState, PendingPrompt, PendingPromptDraft};

impl AppState {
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
            if outcome.output.trim().is_empty() {
                return Vec::new();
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
            return vec![Effect::Prompt {
                prompt_id,
                content: vec![PromptContent::Text {
                    text: outcome.output,
                }],
                behavior,
            }];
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
        let search_effects = self.file_search.reset();
        self.triggers.reset();
        self.command_completion.reset();

        let invocation = if self.attachments.is_empty() {
            parse_slash(&text)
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

        if self.attachments.is_empty()
            && let Some((spec, rest)) =
                crate::input_prefix::match_input_prefix(&self.input_prefixes, &text)
            && !rest.trim().is_empty()
        {
            let name = spec.command.clone();
            let arguments = rest.trim().to_string();
            self.composer.push_history(&text);
            self.composer.set_text("");
            self.vim.after_submit();
            self.palette.reset();
            let mut effects = search_effects;
            effects.push(Effect::RunCommand { name, arguments });
            return effects;
        }

        if self.read_only {
            let label = self.read_only_label().unwrap_or("read-only");
            self.status_hint = Some(format!("session is {label}; prompt submission disabled"));
            return search_effects;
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
            self.composer.push_history(&text);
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
        let is_local_name = matches!(
            name.as_str(),
            "display"
                | "keymap"
                | "vim"
                | "verbose"
                | "reveal"
                | "diff"
                | "theme"
                | "dequeue"
                | "tasks"
                | "help"
                | "quit"
        );
        // Check merged visible commands first so local commands stay protected
        // unless a server descriptor explicitly set `overrides_local: true`.
        if let Some(command) = self
            .commands
            .iter()
            .find(|command| command.name.eq_ignore_ascii_case(&name))
            .cloned()
        {
            if command.local {
                return self.dispatch_local_slash(&name, original_name, arguments);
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
        if is_local_name {
            return self.dispatch_local_slash(&name, original_name, arguments);
        }
        if self.commands.iter().any(|command| {
            command.local
                && command
                    .aliases
                    .iter()
                    .any(|alias| alias.eq_ignore_ascii_case(&name))
        }) {
            return self.dispatch_local_slash(&name, original_name, arguments);
        }
        if self.method_supported(methods::COMMAND_RUN) {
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
        vec![Effect::RunCommand {
            name: command.name,
            arguments: arguments.to_string(),
        }]
    }

    fn dispatch_local_slash(
        &mut self,
        name: &str,
        original_name: &str,
        arguments: &str,
    ) -> Vec<Effect> {
        match name {
            "display" => {
                let trimmed = arguments.trim();
                let requested = if trimmed.is_empty() {
                    Some(match self.terminal_mode {
                        TerminalMode::Fullscreen => TerminalMode::Inline,
                        TerminalMode::Inline => TerminalMode::Fullscreen,
                    })
                } else {
                    TerminalMode::parse(trimmed)
                };
                match requested {
                    Some(mode) => vec![Effect::SetTerminalMode(mode)],
                    None => {
                        self.transcript
                            .push_error("usage: /display [fullscreen|inline]".to_string());
                        Vec::new()
                    }
                }
            }
            "keymap" => {
                self.open_info("Keymap".to_string(), keymap_report(&self.keymap));
                Vec::new()
            }
            "vim" => {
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
                self.status_hint = Some(format!("vim: {}", if enabled { "on" } else { "off" }));
                Vec::new()
            }
            "verbose" => {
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
                self.status_hint = Some(if enable_verbose {
                    "view: verbose (thinking & tools expanded)".to_string()
                } else {
                    "view: compact (Ctrl+T thinking · Ctrl+O tools)".to_string()
                });
                Vec::new()
            }
            "reveal" => {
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
                self.status_hint = Some(format!("streaming reveal: {}", mode.as_str()));
                Vec::new()
            }
            "diff" => {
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
                self.status_hint = Some(format!("diff layout: {}", layout.as_str()));
                Vec::new()
            }
            "theme" => {
                let themes = super::theme_picker::effective_theme_list(&self.themes);
                let trimmed = arguments.trim();
                if !trimmed.is_empty() {
                    if let Some(found) =
                        themes.iter().find(|t| t.name.eq_ignore_ascii_case(trimmed))
                    {
                        self.set_theme_name(Some(found.name.clone()));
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
            "dequeue" => self.request_dequeue_last_input(),
            "tasks" => self.open_tasks_modal(),
            "diagnostics" | "warnings" => self.open_diagnostics_modal(),
            "help" => {
                self.open_help();
                Vec::new()
            }
            "quit" => {
                self.quit = true;
                vec![Effect::Quit]
            }
            _ => {
                self.transcript
                    .push_error(format!("unknown command: /{original_name}"));
                Vec::new()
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
                self.modals.push(Modal::SessionPicker {
                    entries: Vec::new(),
                    loading,
                    filter,
                    selected: 0,
                    mode: PickerMode::Browse,
                    current_session: Some(self.session_id.clone()),
                });
                if loading {
                    vec![Effect::LoadSessions]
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
                    self.modals.push(Modal::TreePicker {
                        tree: None,
                        selected: 0,
                        collapsed: BTreeSet::new(),
                        filter_mode: super::tree::TreeFilterMode::default(),
                        filter: Composer::new(),
                        searching: false,
                        error: None,
                    });
                    if self.method_supported(methods::SESSION_TREE) {
                        vec![Effect::LoadTree]
                    } else {
                        Vec::new()
                    }
                } else {
                    self.transcript.push_error(usage(hint));
                    Vec::new()
                }
            }
            CommandActionKind::Attach => {
                if trimmed.is_empty() {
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
                if !trimmed.is_empty() {
                    return vec![Effect::SetPermissionMode(trimmed.to_string())];
                }
                if self.capabilities.permission_modes.is_empty() {
                    self.transcript
                        .push_notice("no permission modes available", NoticeLevel::Warning);
                    return Vec::new();
                }
                let modes = self.capabilities.permission_modes.clone();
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
        let body = help_text(&self.keymap, &self.commands);
        self.open_info("Help".to_string(), body);
    }

    fn open_info(&mut self, title: String, body: String) {
        self.modals.push(Modal::Info {
            title,
            body,
            scroll: 0,
        });
    }

    fn usage_report_text(&self) -> String {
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
        }
        lines.join("\n")
    }
}

fn format_action_keys(keymap: &KeyMap, action: Action) -> Option<String> {
    let mut keys: Vec<String> = keymap
        .bindings_for_action(action)
        .filter(|binding| {
            matches!(
                binding.context,
                Context::Composer | Context::Transcript | Context::Global
            )
        })
        .map(|binding| key_label(binding.key))
        .collect();
    keys.sort();
    keys.dedup();
    (!keys.is_empty()).then(|| keys.join(" / "))
}

fn help_text(keymap: &KeyMap, commands: &[SlashCommand]) -> String {
    const ACTION_DOCS: &[(Action, &str)] = &[
        (
            Action::Submit,
            "Submit prompt (steer while a turn is running)",
        ),
        (Action::FollowUp, "Queue follow-up while a turn is running"),
        (
            Action::DequeueLastInput,
            "Restore last queued prompt into composer",
        ),
        (Action::Newline, "Insert newline in composer"),
        (Action::Cancel, "Cancel the active turn or close a dialog"),
        (Action::ClearOrQuit, "Clear input; press twice to quit"),
        (Action::Quit, "Quit"),
        (Action::Suspend, "Undo input; suspend when input is empty"),
        (Action::ToggleTools, "Toggle expanded tool output"),
        (
            Action::ToggleFocusedCell,
            "Toggle focused or latest collapsible block",
        ),
        (
            Action::InspectToolArtifact,
            "Inspect truncated tool output artifact",
        ),
        (Action::ToggleChildPanel, "Toggle side panel"),
        (Action::PromoteSidePanel, "Promote side panel to tab"),
        (
            Action::JumpPendingApproval,
            "Jump to pending child approval",
        ),
        (Action::ToggleAgentStrip, "Focus bottom agent strip"),
        (Action::OpenTasks, "Inspect background tasks"),
        (Action::ToggleThinking, "Toggle thinking blocks"),
        (Action::FindInTranscript, "Search transcript (fullscreen)"),
        (Action::NewTab, "New tab on the active connection"),
        (Action::CloseTab, "Close the active tab"),
        (Action::PreviousTab, "Previous tab"),
        (Action::NextTab, "Next tab"),
        (Action::Help, "Show help"),
        (Action::ScrollUp, "Scroll transcript up"),
        (Action::ScrollDown, "Scroll transcript down"),
        (
            Action::HistoryPrev,
            "History previous when input is empty; cursor up otherwise",
        ),
        (
            Action::HistoryNext,
            "History next when input is empty; cursor down otherwise",
        ),
        (Action::HistorySearch, "Reverse-search prompt history"),
        (
            Action::RemoveLastAttachment,
            "Remove last pending attachment chip",
        ),
        (
            Action::PasteClipboardImage,
            "Paste image from clipboard as attachment",
        ),
        (
            Action::ScrollTop,
            "Cursor home; transcript top when input is empty",
        ),
        (
            Action::ScrollBottom,
            "Cursor end; transcript bottom when input is empty",
        ),
        (Action::EnterSelectMode, "Enter select mode (fullscreen)"),
        (Action::CopySelection, "Copy selection (fullscreen)"),
        (Action::Complete, "Complete slash command"),
        (Action::ToggleVim, "Toggle Vim modal editing"),
        (
            Action::OpenExternalEditor,
            "Edit composer in $VISUAL/$EDITOR",
        ),
    ];
    let mut rows: Vec<(String, &'static str)> = Vec::new();
    for (action, description) in ACTION_DOCS {
        if let Some(keys) = format_action_keys(keymap, action.clone()) {
            rows.push((keys, *description));
        }
    }
    for (ch, label, description) in [
        ('k', "Ctrl+K", "Kill to end of line"),
        ('u', "Ctrl+U", "Kill to start of line"),
        ('w', "Ctrl+W", "Kill previous word"),
        ('y', "Ctrl+Y", "Yank killed text"),
    ] {
        let key = KeyStroke::ctrl(ch);
        let shadowed = keymap.action(Context::Composer, key).is_some()
            || keymap.action(Context::Global, key).is_some();
        if !shadowed {
            rows.push((label.to_string(), description));
        }
    }
    let key_width = rows
        .iter()
        .map(|(keys, _)| keys.len())
        .max()
        .unwrap_or(15)
        .max(15);

    let mut out = String::from("Keybindings:\n");
    for (keys, description) in rows {
        out.push_str(&format!("  {keys:<key_width$} {description}\n"));
    }

    let hints = keymap.extension_hints();
    if !hints.is_empty() {
        out.push_str("\nExtension keybindings (advisory):\n");
        let hint_width = hints
            .iter()
            .map(|hint| key_label(hint.key).len())
            .max()
            .unwrap_or(key_width)
            .max(15);
        for hint in hints {
            let chord = key_label(hint.key);
            let command = sanitize_single_line(&hint.command);
            match hint.description.as_deref() {
                Some(description) => {
                    let description = sanitize_single_line(description);
                    out.push_str(&format!(
                        "  {chord:<hint_width$} /{command} - {description}\n"
                    ));
                }
                None => out.push_str(&format!("  {chord:<hint_width$} /{command}\n")),
            }
        }
    }

    out.push_str(
        "\n\
Vim mode (enabled with /vim or [ui] vim = true):\n\
  Normal Enter submits, Insert Enter inserts a newline; Esc returns to Normal.\n\
  Motions and operators are fixed in the composer state machine.\n\n\
Slash commands:\n",
    );
    for command in commands {
        if command.hidden {
            continue;
        }
        let name = match command.argument_hint.as_deref() {
            Some(hint) if !hint.is_empty() => format!("{} {}", command.name, hint),
            _ => command.name.clone(),
        };
        out.push_str(&format!("  /{:<14} {}\n", name, command.description));
    }
    out.trim_end().to_string()
}
