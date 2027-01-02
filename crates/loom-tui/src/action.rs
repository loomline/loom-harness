//! Named semantic actions with stable string ids for keymap resolution.
//!
//! The ids are the user-facing vocabulary for future keybinding config; they
//! must stay stable even if variants or default bindings change.

use std::fmt;

/// Semantic action produced by resolving a key stroke through a [`crate::keymap::KeyMap`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Action {
    /// Submit the current composer content.
    Submit,
    /// Queue a follow-up message while an agent turn is active.
    FollowUp,
    /// Dequeue the last queued prompt back into the composer for editing.
    DequeueLastInput,
    /// Insert a newline in the composer without submitting.
    Newline,
    /// Cancel the active turn or dismiss a transient overlay.
    Cancel,
    /// Clear composer input, or quit when the composer is empty.
    ClearOrQuit,
    /// Quit the application.
    Quit,
    /// Scroll the transcript up.
    ScrollUp,
    /// Scroll the transcript down.
    ScrollDown,
    /// Scroll to the top of the transcript.
    ScrollTop,
    /// Scroll to the bottom of the transcript.
    ScrollBottom,
    /// Recall the previous composer history entry.
    HistoryPrev,
    /// Recall the next composer history entry.
    HistoryNext,
    /// Open incremental reverse prompt-history search.
    HistorySearch,
    /// Remove the last pending attachment chip without clearing the draft.
    RemoveLastAttachment,
    /// Read an image from the clipboard and attach it to the next prompt.
    PasteClipboardImage,
    /// Complete the current token or path.
    Complete,
    /// Cycle to the next `cycle_eligible` permission mode.
    CyclePermissionMode,
    /// Toggle tool output visibility.
    ToggleTools,
    /// Toggle expansion of the focused or most recent collapsible cell.
    ToggleFocusedCell,
    /// Open the artifact preview modal for truncated tool output.
    InspectToolArtifact,
    /// Open the full transcript viewer (temporary alt-screen in inline mode).
    OpenTranscriptPager,
    /// Toggle thinking block visibility.
    ToggleThinking,
    /// Show keybinding help.
    Help,
    /// Toggle the read-only side panel for the active tab.
    ToggleChildPanel,
    /// Promote the child session shown in the side panel into a full tab.
    PromoteSidePanel,
    /// Jump to the next pending approval belonging to a child session.
    JumpPendingApproval,
    /// Focus the bottom vertical agent strip (or open subsessions modal when empty).
    ToggleAgentStrip,
    /// Open the inspector directly on the background tasks tab.
    OpenTasks,
    /// Suspend the TUI and hand control back to the shell.
    Suspend,
    /// Toggle composer-local Vim modal editing.
    ToggleVim,
    /// Edit the composer text in the external editor.
    OpenExternalEditor,
    /// Move the palette selection up.
    PalettePrev,
    /// Move the palette selection down.
    PaletteNext,
    /// Complete the selected palette entry.
    PaletteAccept,
    /// Dismiss the palette without changing composer text.
    PaletteDismiss,
    /// Cancel or go back one step in the topmost modal.
    ModalCancel,
    /// Confirm the current modal choice or input.
    ModalConfirm,
    /// Insert a newline in a multiline modal input.
    ModalNewline,
    /// Move selection or cursor to the previous modal item.
    ModalPrev,
    /// Move selection or cursor to the next modal item.
    ModalNext,
    /// Move modal selection or scroll one row up.
    ModalUp,
    /// Move modal selection or scroll one row down.
    ModalDown,
    /// Scroll a modal view up by one page.
    ModalPageUp,
    /// Scroll a modal view down by one page.
    ModalPageDown,
    /// Jump a modal view to the top.
    ModalTop,
    /// Jump a modal view to the bottom.
    ModalBottom,
    /// Open fullscreen transcript search.
    FindInTranscript,
    /// Select the next search match.
    FindNext,
    /// Select the previous search match.
    FindPrevious,
    /// Enter fullscreen transcript keyboard select mode.
    EnterSelectMode,
    /// Copy the current transcript selection to the clipboard.
    CopySelection,
    /// Insert the current fullscreen transcript selection as a Markdown quote.
    QuoteSelection,
    /// Open a new session in a new tab on the active connection.
    NewTab,
    /// Close the active tab, confirming first if its session is busy.
    CloseTab,
    /// Focus the next tab in tab order.
    NextTab,
    /// Focus the previous tab in tab order.
    PreviousTab,
    /// Focus the tab at the given zero-based index (`Alt+1`..`Alt+9`).
    SelectTab(usize),
    /// Jump to the previous user prompt in the transcript.
    JumpPrevPrompt,
    /// Jump to the next user prompt in the transcript.
    JumpNextPrompt,
    /// Dispatch a named slash command triggered by an advisory extension
    /// keybinding hint.
    RunCommand(String),
}

impl Action {
    /// Every action variant in declaration order.
    pub const ALL: &'static [Action] = &[
        Self::Submit,
        Self::FollowUp,
        Self::DequeueLastInput,
        Self::Newline,
        Self::Cancel,
        Self::ClearOrQuit,
        Self::Quit,
        Self::ScrollUp,
        Self::ScrollDown,
        Self::ScrollTop,
        Self::ScrollBottom,
        Self::HistoryPrev,
        Self::HistoryNext,
        Self::HistorySearch,
        Self::RemoveLastAttachment,
        Self::PasteClipboardImage,
        Self::Complete,
        Self::CyclePermissionMode,
        Self::ToggleTools,
        Self::ToggleFocusedCell,
        Self::InspectToolArtifact,
        Self::OpenTranscriptPager,
        Self::ToggleThinking,
        Self::Help,
        Self::ToggleChildPanel,
        Self::PromoteSidePanel,
        Self::JumpPendingApproval,
        Self::ToggleAgentStrip,
        Self::OpenTasks,
        Self::Suspend,
        Self::ToggleVim,
        Self::OpenExternalEditor,
        Self::PalettePrev,
        Self::PaletteNext,
        Self::PaletteAccept,
        Self::PaletteDismiss,
        Self::ModalCancel,
        Self::ModalConfirm,
        Self::ModalNewline,
        Self::ModalPrev,
        Self::ModalNext,
        Self::ModalUp,
        Self::ModalDown,
        Self::ModalPageUp,
        Self::ModalPageDown,
        Self::ModalTop,
        Self::ModalBottom,
        Self::FindInTranscript,
        Self::FindNext,
        Self::FindPrevious,
        Self::EnterSelectMode,
        Self::CopySelection,
        Self::QuoteSelection,
        Self::NewTab,
        Self::CloseTab,
        Self::NextTab,
        Self::PreviousTab,
        Self::JumpPrevPrompt,
        Self::JumpNextPrompt,
    ];

    /// Stable string id used by future keybinding configuration.
    pub fn id(&self) -> &'static str {
        match self {
            Self::Submit => "submit",
            Self::FollowUp => "follow_up",
            Self::DequeueLastInput => "dequeue_last_input",
            Self::Newline => "newline",
            Self::Cancel => "cancel",
            Self::ClearOrQuit => "clear_or_quit",
            Self::Quit => "quit",
            Self::ScrollUp => "scroll_up",
            Self::ScrollDown => "scroll_down",
            Self::ScrollTop => "scroll_top",
            Self::ScrollBottom => "scroll_bottom",
            Self::HistoryPrev => "history_prev",
            Self::HistoryNext => "history_next",
            Self::HistorySearch => "history_search",
            Self::RemoveLastAttachment => "remove_last_attachment",
            Self::PasteClipboardImage => "paste_clipboard_image",
            Self::Complete => "complete",
            Self::CyclePermissionMode => "cycle_permission_mode",
            Self::ToggleTools => "toggle_tools",
            Self::ToggleFocusedCell => "toggle_focused_cell",
            Self::InspectToolArtifact => "inspect_tool_artifact",
            Self::OpenTranscriptPager => "open_transcript_pager",
            Self::ToggleThinking => "toggle_thinking",
            Self::Help => "help",
            Self::ToggleChildPanel => "toggle_child_panel",
            Self::PromoteSidePanel => "promote_side_panel",
            Self::JumpPendingApproval => "jump_pending_approval",
            Self::ToggleAgentStrip => "toggle_agent_strip",
            Self::OpenTasks => "open_tasks",
            Self::Suspend => "suspend",
            Self::ToggleVim => "toggle_vim",
            Self::OpenExternalEditor => "open_external_editor",
            Self::PalettePrev => "palette_prev",
            Self::PaletteNext => "palette_next",
            Self::PaletteAccept => "palette_accept",
            Self::PaletteDismiss => "palette_dismiss",
            Self::ModalCancel => "modal_cancel",
            Self::ModalConfirm => "modal_confirm",
            Self::ModalNewline => "modal_newline",
            Self::ModalPrev => "modal_prev",
            Self::ModalNext => "modal_next",
            Self::ModalUp => "modal_up",
            Self::ModalDown => "modal_down",
            Self::ModalPageUp => "modal_page_up",
            Self::ModalPageDown => "modal_page_down",
            Self::ModalTop => "modal_top",
            Self::ModalBottom => "modal_bottom",
            Self::FindInTranscript => "find_in_transcript",
            Self::FindNext => "find_next",
            Self::FindPrevious => "find_previous",
            Self::EnterSelectMode => "enter_select_mode",
            Self::CopySelection => "copy_selection",
            Self::QuoteSelection => "quote_selection",
            Self::NewTab => "new_tab",
            Self::CloseTab => "close_tab",
            Self::NextTab => "next_tab",
            Self::PreviousTab => "previous_tab",
            Self::SelectTab(_) => "select_tab",
            Self::JumpPrevPrompt => "jump_prev_prompt",
            Self::JumpNextPrompt => "jump_next_prompt",
            Self::RunCommand(_) => "run_command",
        }
    }

    /// Parse an action from its stable string id.
    pub fn from_id(id: &str) -> Option<Self> {
        if let Some(rest) = id.strip_prefix("select_tab_")
            && let Ok(num) = rest.parse::<usize>()
            && (1..=9).contains(&num)
        {
            return Some(Self::SelectTab(num - 1));
        }
        if id == "select_tab" {
            return Some(Self::SelectTab(0));
        }
        if let Some(cmd) = id.strip_prefix("run_command:")
            && !cmd.is_empty()
        {
            return Some(Self::RunCommand(cmd.to_string()));
        }
        if id == "run_command" {
            return Some(Self::RunCommand(String::new()));
        }
        Self::ALL.iter().find(|action| action.id() == id).cloned()
    }
}

/// Modal-scoped semantic action returned by [`crate::keymap::KeyMap::resolve_modal`].
///
/// Using a separate enum for `Context::Modal` guarantees at compile time that
/// modal key handlers can never accidentally match global/composer actions such
/// as `Action::Cancel` or `Action::Submit`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ModalAction {
    /// Cancel or go back one step in the topmost modal.
    Cancel,
    /// Confirm the current modal choice or input.
    Confirm,
    /// Insert a newline in a multiline modal input.
    Newline,
    /// Move selection or cursor to the previous modal item.
    Prev,
    /// Move selection or cursor to the next modal item.
    Next,
    /// Move modal selection or scroll one row up.
    Up,
    /// Move modal selection or scroll one row down.
    Down,
    /// Scroll a modal view up by one page.
    PageUp,
    /// Scroll a modal view down by one page.
    PageDown,
    /// Jump a modal view to the top.
    Top,
    /// Jump a modal view to the bottom.
    Bottom,
}

impl ModalAction {
    /// Convert a generic [`Action`] into a [`ModalAction`] if it belongs to
    /// `Context::Modal`.
    pub const fn from_action(action: &Action) -> Option<Self> {
        match action {
            Action::ModalCancel => Some(Self::Cancel),
            Action::ModalConfirm => Some(Self::Confirm),
            Action::ModalNewline => Some(Self::Newline),
            Action::ModalPrev => Some(Self::Prev),
            Action::ModalNext => Some(Self::Next),
            Action::ModalUp => Some(Self::Up),
            Action::ModalDown => Some(Self::Down),
            Action::ModalPageUp => Some(Self::PageUp),
            Action::ModalPageDown => Some(Self::PageDown),
            Action::ModalTop => Some(Self::Top),
            Action::ModalBottom => Some(Self::Bottom),
            _ => None,
        }
    }
}

impl fmt::Display for Action {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.id())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_id_and_keymap_report_cover_parameterized_actions() {
        assert_eq!(Action::from_id("select_tab"), Some(Action::SelectTab(0)));
        assert_eq!(Action::from_id("select_tab_3"), Some(Action::SelectTab(2)));
        assert_eq!(
            Action::from_id("run_command"),
            Some(Action::RunCommand(String::new()))
        );
        assert_eq!(
            Action::from_id("run_command:demo"),
            Some(Action::RunCommand("demo".to_string()))
        );
        let report = crate::keymap_config::keymap_report(&crate::keymap::default_keymap());
        assert!(report.contains("select_tab_1: Alt+1"), "report:\n{report}");
        assert!(report.contains("select_tab_9: Alt+9"), "report:\n{report}");
    }
}
