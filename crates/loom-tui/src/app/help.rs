//! Categorized keybinding and slash-command help text builder.

use crate::action::Action;
use crate::input::KeyStroke;
use crate::keymap::{Context, KeyMap};
use crate::keymap_config::{key_label, sanitize_single_line};
use crate::slash::SlashCommand;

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

pub(super) fn help_text(keymap: &KeyMap, commands: &[SlashCommand]) -> String {
    const CATEGORIES: &[(&str, &[(Action, &str)])] = &[
        (
            "Navigation & views",
            &[
                (Action::OpenTranscriptPager, "Open full transcript viewer"),
                (Action::FindInTranscript, "Search transcript"),
                (Action::ScrollUp, "Scroll transcript up"),
                (Action::ScrollDown, "Scroll transcript down"),
                (
                    Action::ScrollTop,
                    "Cursor home; transcript top when input is empty",
                ),
                (
                    Action::ScrollBottom,
                    "Cursor end; transcript bottom when input is empty",
                ),
                (Action::ToggleTools, "Toggle expanded tool output"),
                (
                    Action::ToggleFocusedCell,
                    "Toggle focused or latest collapsible block",
                ),
                (
                    Action::InspectToolArtifact,
                    "Inspect truncated tool output artifact",
                ),
                (Action::ToggleThinking, "Toggle thinking blocks"),
                (Action::EnterSelectMode, "Enter select mode (fullscreen)"),
                (Action::CopySelection, "Copy selection (fullscreen)"),
            ],
        ),
        (
            "Editing & prompts",
            &[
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
                (Action::Complete, "Complete slash command"),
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
                (Action::ToggleVim, "Toggle Vim modal editing"),
                (
                    Action::OpenExternalEditor,
                    "Edit composer in $VISUAL/$EDITOR",
                ),
            ],
        ),
        (
            "Tabs & agents",
            &[
                (Action::NewTab, "New tab on the active connection"),
                (Action::CloseTab, "Close the active tab"),
                (Action::PreviousTab, "Previous tab"),
                (Action::NextTab, "Next tab"),
                (Action::ToggleChildPanel, "Toggle side panel"),
                (Action::PromoteSidePanel, "Promote side panel to tab"),
                (
                    Action::JumpPendingApproval,
                    "Jump to pending child approval",
                ),
                (Action::ToggleAgentStrip, "Focus bottom agent strip"),
                (Action::OpenTasks, "Inspect background tasks"),
            ],
        ),
        (
            "Session & system",
            &[
                (Action::Cancel, "Cancel the active turn or close a dialog"),
                (Action::ClearOrQuit, "Clear input; press twice to quit"),
                (Action::Quit, "Quit"),
                (Action::Suspend, "Undo input; suspend when input is empty"),
                (Action::Help, "Show help (? when input is empty)"),
            ],
        ),
    ];

    let mut sections: Vec<(&str, Vec<(String, &'static str)>)> = Vec::new();
    let mut key_width = 15usize;
    for (title, actions) in CATEGORIES {
        let mut rows = Vec::new();
        for (action, description) in *actions {
            if let Some(keys) = format_action_keys(keymap, action.clone()) {
                key_width = key_width.max(keys.len());
                rows.push((keys, *description));
            }
        }
        if *title == "Editing & prompts" {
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
                    key_width = key_width.max(label.len());
                    rows.push((label.to_string(), description));
                }
            }
        }
        if !rows.is_empty() {
            sections.push((*title, rows));
        }
    }

    let mut out = String::from("Keybindings:\n");
    for (idx, (title, rows)) in sections.into_iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        out.push_str(&format!("{title}:\n"));
        for (keys, description) in rows {
            out.push_str(&format!("  {keys:<key_width$} {description}\n"));
        }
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
