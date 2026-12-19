//! Prompt submission and slash-command dispatch.

use std::collections::BTreeSet;
use std::path::PathBuf;

use loom_protocol::{PromptContent, StreamingBehavior};

use crate::editor::Composer;
use crate::keymap_config::keymap_report;
use crate::slash::{SlashCommand, parse_slash};
use crate::term::TerminalMode;

use super::effects::{Effect, ForkChoice, SessionTarget};
use super::modals::{Modal, PickerMode, THINKING_LEVELS};
use super::state::AppState;

/// Prompt used by `/init` to seed or refresh workspace `AGENTS.md`.
///
/// Mirrors `loom_coding_agent::frontend::repl::INIT_PROMPT`; duplicated because
/// the terminal library does not depend on the coding agent crate.
pub const INIT_PROMPT: &str = "Inspect this workspace with the available tools and create or update \
AGENTS.md at the workspace root. Describe the build, test, and lint commands, the architecture and \
layout, coding conventions, and known gotchas. Keep it concise and only document what you verified \
from the repository.";

impl AppState {
    /// Submit the composer contents (or run a slash command).
    ///
    /// `follow_up` is true for Alt+Enter: the prompt is always sent with
    /// [`StreamingBehavior::FollowUp`]. Plain Enter sends [`StreamingBehavior::Steer`]
    /// while a turn is running and `FollowUp` otherwise.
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

        let mut content = Vec::new();
        if !text_is_blank {
            content.push(PromptContent::Text { text: text.clone() });
        }
        for chip in self.attachments.drain(..) {
            content.push(PromptContent::Attachment {
                attachment: chip.attachment,
            });
        }
        let behavior = if follow_up {
            StreamingBehavior::FollowUp
        } else if self.running {
            StreamingBehavior::Steer
        } else {
            StreamingBehavior::FollowUp
        };
        if !text_is_blank {
            self.composer.push_history(&text);
        }
        self.composer.set_text("");
        self.vim.after_submit();
        self.palette.reset();
        let mut effects = search_effects;
        effects.push(Effect::Prompt { content, behavior });
        effects
    }

    fn dispatch_slash(&mut self, original_name: &str, arguments: &str) -> Vec<Effect> {
        let name = original_name.to_ascii_lowercase();
        match name.as_str() {
            "quit" => {
                self.quit = true;
                vec![Effect::Quit]
            }
            "model" => {
                if !arguments.is_empty() {
                    return vec![Effect::SetModel(arguments.to_string())];
                }
                let current = self.info.model.clone();
                let selected = current
                    .as_ref()
                    .and_then(|model| self.models.iter().position(|entry| &entry.id == model))
                    .unwrap_or(0);
                let mut effects = Vec::new();
                if self.models.is_empty() {
                    effects.push(Effect::LoadModels);
                }
                self.modals.push(Modal::ModelPicker {
                    models: self.models.clone(),
                    selected,
                    filter: Composer::new(),
                    current,
                });
                effects
            }
            "thinking" => {
                if !arguments.is_empty() {
                    return vec![Effect::SetThinking(arguments.to_string())];
                }
                let current = self.info.thinking_level.clone();
                let selected = current
                    .as_deref()
                    .and_then(|level| {
                        THINKING_LEVELS
                            .iter()
                            .position(|candidate| candidate.eq_ignore_ascii_case(level))
                    })
                    .unwrap_or(0);
                self.modals
                    .push(Modal::ThinkingPicker { current, selected });
                Vec::new()
            }
            "mode" => {
                if !arguments.is_empty() {
                    return vec![Effect::SetPermissionMode(arguments.to_string())];
                }
                let modes: Vec<String> = loom_core::PermissionMode::BUILTIN_MODES
                    .iter()
                    .map(|mode| (*mode).to_string())
                    .collect();
                let current = self.info.permission_mode.clone();
                let selected = current
                    .as_deref()
                    .and_then(|mode| modes.iter().position(|candidate| candidate == mode))
                    .unwrap_or(0);
                self.modals.push(Modal::PermissionModePicker {
                    modes,
                    current,
                    selected,
                });
                Vec::new()
            }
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
            "plan" => match arguments.to_ascii_lowercase().as_str() {
                "" => {
                    self.modals.push(Modal::PlanView {
                        contents: self
                            .info
                            .plan
                            .as_ref()
                            .and_then(|plan| plan.contents.clone()),
                        scroll: 0,
                    });
                    Vec::new()
                }
                "on" => vec![Effect::SetPlan(Some(true))],
                "off" => vec![Effect::SetPlan(Some(false))],
                _ => {
                    self.transcript
                        .push_error("usage: /plan [on|off]".to_string());
                    Vec::new()
                }
            },
            "sessions" => {
                self.modals.push(Modal::SessionPicker {
                    entries: Vec::new(),
                    filter: Composer::new(),
                    selected: 0,
                    mode: PickerMode::Browse,
                    current_session: Some(self.session_id.clone()),
                });
                vec![Effect::LoadSessions]
            }
            "new" => vec![Effect::OpenSession {
                target: SessionTarget::New { model: None },
            }],
            "rename" => {
                let trimmed = arguments.trim();
                if trimmed.is_empty() {
                    self.transcript
                        .push_error("usage: /rename <name>".to_string());
                    Vec::new()
                } else {
                    vec![Effect::Rename {
                        session_id: self.session_id.clone(),
                        name: trimmed.to_string(),
                    }]
                }
            }
            "fork" => {
                if arguments.is_empty() {
                    self.open_fork_picker();
                    Vec::new()
                } else {
                    vec![Effect::Fork(Some(arguments.to_string()))]
                }
            }
            // `/tree` uses the entry-tree picker; `/fork` keeps its fork-point
            // picker for choosing a fork target from snapshot user messages.
            "tree" => {
                if arguments.trim().is_empty() {
                    self.modals.push(Modal::TreePicker {
                        tree: None,
                        selected: 0,
                        collapsed: BTreeSet::new(),
                        error: None,
                    });
                    vec![Effect::LoadTree]
                } else {
                    self.transcript.push_error("usage: /tree".to_string());
                    Vec::new()
                }
            }
            "compact" => vec![Effect::Compact],
            "cost" => {
                self.open_info("Cost".to_string(), self.cost_report_text());
                Vec::new()
            }
            "init" => vec![Effect::Prompt {
                content: vec![PromptContent::Text {
                    text: INIT_PROMPT.to_string(),
                }],
                behavior: StreamingBehavior::FollowUp,
            }],
            "mcp" => vec![Effect::RunCommand {
                name: "mcp".to_string(),
                arguments: arguments.to_string(),
            }],
            "ext" => match arguments.trim().to_ascii_lowercase().as_str() {
                "" => vec![Effect::ListExtensions],
                "reload" => vec![Effect::ReloadExtensions],
                _ => {
                    self.transcript.push_error(
                        "usage: /ext [reload] (install, update, or remove packages with `loom ext`)"
                            .to_string(),
                    );
                    Vec::new()
                }
            },
            "attach" => {
                let trimmed = arguments.trim();
                if trimmed.is_empty() {
                    self.transcript
                        .push_error("usage: /attach <path>".to_string());
                    Vec::new()
                } else {
                    vec![Effect::AttachFile {
                        path: PathBuf::from(trimmed),
                    }]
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
            "help" => {
                self.open_help();
                Vec::new()
            }
            _ => {
                let server_name = self
                    .commands
                    .iter()
                    .find(|command| command.name.eq_ignore_ascii_case(&name))
                    .map(|command| command.name.clone());
                if let Some(server_name) = server_name {
                    vec![Effect::RunCommand {
                        name: server_name,
                        arguments: arguments.to_string(),
                    }]
                } else {
                    self.transcript
                        .push_error(format!("unknown command: /{original_name}"));
                    Vec::new()
                }
            }
        }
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
        let body = help_text(&self.commands);
        self.open_info("Help".to_string(), body);
    }

    fn open_info(&mut self, title: String, body: String) {
        self.modals.push(Modal::Info {
            title,
            body,
            scroll: 0,
        });
    }

    fn cost_report_text(&self) -> String {
        let mut lines = vec![format!("session: {}", self.session_id)];
        if let Some(name) = &self.info.name {
            lines.push(format!("name: {name}"));
        }
        lines.push(format!(
            "model: {}",
            self.info.model.as_deref().unwrap_or("unknown")
        ));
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

fn help_text(commands: &[SlashCommand]) -> String {
    let mut out = String::from(
        "Keybindings:\n\
  Enter          Submit prompt (steer while a turn is running)\n\
  Alt+Enter      Queue follow-up while a turn is running\n\
  Esc            Cancel the active turn or close a dialog\n\
  Ctrl+C         Clear input; press twice to quit\n\
  Ctrl+D         Quit\n\
  Ctrl+Z         Undo input; suspend when input is empty\n\
  Ctrl+O         Toggle expanded tool output\n\
  Alt+O          Toggle subagent side panel\n\
  Ctrl+T         Toggle thinking blocks\n\
  Ctrl+F         Search transcript (fullscreen)\n\
  Ctrl+N         New tab on the active connection\n\
  Ctrl+W         Close the active tab\n\
  Alt+Left/Right Previous / next tab\n\
  F1 / Ctrl+?    Show help\n\
  PgUp / PgDn    Scroll transcript\n\
  Up / Down      History when input is empty; cursor rows otherwise\n\
  Home / End     Cursor home/end; transcript top/bottom when input is empty\n\
  Tab            Complete slash command\n\
  Alt+V          Toggle Vim modal editing\n\
  Ctrl+G         Edit composer in $VISUAL/$EDITOR\n\
  Ctrl+K/U/W/Y   Kill to end/start/word and yank\n\
\n\
Vim mode (enabled with /vim or [ui] vim = true):\n\
  Normal Enter submits, Insert Enter inserts a newline; Esc returns to Normal.\n\
  Motions and operators are fixed in the composer state machine.\n\n\
Slash commands:\n",
    );
    for command in commands {
        out.push_str(&format!(
            "  /{:<14} {}\n",
            command.name, command.description
        ));
    }
    out.trim_end().to_string()
}
