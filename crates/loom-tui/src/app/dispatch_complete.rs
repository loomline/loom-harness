//! Palette pagination, `Tab` completion dispatch, and unprefixed path accept
//! helpers extracted from `dispatch.rs`.

use super::super::effects::Effect;
use super::super::state::AppState;
use super::DispatchOutcome;

pub(super) const PALETTE_PAGE_SIZE: usize = 8;

pub(super) fn clamped_page_delta(current: usize, len: usize, down: bool) -> isize {
    if len == 0 {
        return 0;
    }
    let target = if down {
        current.saturating_add(PALETTE_PAGE_SIZE).min(len - 1)
    } else {
        current.saturating_sub(PALETTE_PAGE_SIZE)
    };
    target as isize - current as isize
}

impl AppState {
    pub(super) fn handle_complete_key(&mut self) -> Vec<Effect> {
        let display = self.composer.display_text();
        if display.starts_with('/') && !display.chars().any(char::is_whitespace) {
            self.sync_palette();
            if self.palette.is_active() {
                if self.palette.matches().len() == 1 {
                    return self.complete_palette();
                }
                if !self.palette.matches().is_empty() {
                    return Vec::new();
                }
            }
        }
        if crate::command_complete::parse_command_completion_from_composer(&self.composer).is_some()
        {
            let effects = self.sync_mentions();
            let waiting_rpc = effects
                .iter()
                .any(|e| matches!(e, Effect::CompleteCommand { .. }));
            if !waiting_rpc
                && self.command_completion.is_open()
                && self.command_completion.items().len() == 1
                && self.command_completion.accept_selected(&mut self.composer)
            {
                self.vim.note_non_vim_edit(self.composer.editor_mut());
                self.sync_palette();
            }
            return effects;
        }
        let files_supported = self.method_supported(loom_app_client::methods::FILES_SEARCH);
        let triggers_supported = self.method_supported(loom_app_client::methods::TRIGGER_LIST);
        if !files_supported && !triggers_supported {
            return self.reset_file_search();
        }
        if let Some(token) =
            crate::file_search::detect_file_token(self.composer.atoms(), self.composer.cursor())
        {
            let mut effects =
                self.file_search
                    .reopen_with_search(token, self.spinner_tick, files_supported);
            effects = self.filter_file_search_cancel(effects);
            effects.extend(self.sync_mentions());
            return effects;
        }
        if files_supported
            && let Some(token) = crate::file_search::detect_unprefixed_path_token_atoms(
                self.composer.atoms(),
                self.composer.cursor(),
            )
        {
            self.command_completion.reset();
            self.triggers.reset();
            let effects = self
                .file_search
                .trigger_unprefixed(token, self.spinner_tick);
            return self.filter_file_search_cancel(effects);
        }
        Vec::new()
    }

    pub(super) fn apply_modal_effect_list(&mut self, incoming: Vec<Effect>) -> Vec<Effect> {
        let mut out = Vec::new();
        for effect in incoming {
            match effect {
                Effect::ToggleSidePanel(target) => {
                    out.extend(self.open_side_panel_for(target, true));
                }
                Effect::OpenSidePanel(target) => {
                    out.extend(self.open_side_panel_for(target, false));
                }
                Effect::DismissSubsession(target) => {
                    self.dismiss_subsession(&target);
                }
                other => out.push(other),
            }
        }
        out
    }

    pub(super) fn finish_modal_close_with(
        &mut self,
        effect: Effect,
        mut settings_effects: Vec<Effect>,
    ) -> DispatchOutcome {
        let read_only_blocked = if self.read_only {
            read_only_effect_label(&effect)
        } else {
            None
        };
        let closed_interaction = if let Some(modal) = self.modals.pop() {
            let was_interaction = modal.interaction().is_some();
            // Do not clear drafts or mark extension UI cancelling when read-only
            // mode drops the outgoing resolution effect.
            if read_only_blocked.is_none() {
                match &effect {
                    Effect::ResolveInteraction {
                        interaction_id,
                        resolution: loom_app_client::InteractionResolution::Answered { .. },
                        ..
                    } => {
                        self.clear_ask_user_draft(interaction_id);
                    }
                    Effect::ResolveInteraction {
                        resolution: loom_app_client::InteractionResolution::Denied { .. },
                        ..
                    } => {
                        self.preserve_ask_user_draft(&modal);
                    }
                    _ => {}
                }
            }
            let keep_pending_ext_ui = read_only_blocked.is_none()
                && match &effect {
                    Effect::ExtensionUiResolve { request_id, .. }
                        if matches!(
                            &modal,
                            super::super::modals::Modal::ExtensionUi {
                                request_id: modal_id,
                                ..
                            } if modal_id == request_id
                        ) =>
                    {
                        if let Some(pending) = self.pending_extension_ui.get_mut(request_id) {
                            pending.cancelling = true;
                        }
                        true
                    }
                    _ => false,
                };
            if !keep_pending_ext_ui {
                self.cleanup_closed_modal(&modal);
            }
            was_interaction
        } else {
            false
        };
        if closed_interaction {
            self.advance_interaction_queue();
        }
        if let Some(label) = read_only_blocked {
            settings_effects.extend(self.reject_read_only(label));
            return DispatchOutcome::Handled(settings_effects);
        }
        if let Effect::JumpPendingApproval(target) = effect {
            return DispatchOutcome::Handled(self.jump_pending_approval(target.as_deref()));
        }
        settings_effects.push(effect);
        DispatchOutcome::Handled(settings_effects)
    }

    pub(super) fn guard_read_only_modal_effects(&mut self, effects: Vec<Effect>) -> Vec<Effect> {
        if !self.read_only {
            return effects;
        }
        let mut allowed = Vec::with_capacity(effects.len());
        for effect in effects {
            if let Some(label) = read_only_effect_label(&effect) {
                // Modal key handlers mark ExtensionUi submitting before returning
                // the resolve effect; clear it when read-only mode drops the RPC.
                if let Effect::ExtensionUiResolve { request_id, .. } = &effect
                    && let Some(super::super::modals::Modal::ExtensionUi { submitting, .. }) =
                        self.modals.extension_ui_mut(request_id)
                {
                    *submitting = false;
                }
                let _ = self.reject_read_only(label);
            } else {
                allowed.push(effect);
            }
        }
        allowed
    }

    pub(super) fn accept_unprefixed_path_completion(&mut self) -> Vec<Effect> {
        let Some(token) = self.file_search.token().cloned() else {
            return Vec::new();
        };
        let Some(found) = self.file_search.selected_match().cloned() else {
            return Vec::new();
        };
        let completed = self.file_search.format_completion(&found.path);
        self.composer
            .replace_range(token.start, token.end, &completed);
        self.vim.note_non_vim_edit(self.composer.editor_mut());
        let effects = self.reset_file_search();
        self.triggers.reset();
        self.sync_palette();
        effects
    }
}

pub(super) fn read_only_effect_label(effect: &Effect) -> Option<&'static str> {
    match effect {
        Effect::SwitchLeaf { .. } => Some("switch leaf"),
        Effect::Fork(_) | Effect::ForkWithProfile { .. } => Some("fork"),
        Effect::Rename { .. } => Some("rename session"),
        Effect::DeleteSession(_) => Some("delete session"),
        Effect::BoardPost { .. } => Some("board post"),
        Effect::BoardMarkRead { .. } => Some("board mark read"),
        Effect::TaskStop { .. } => Some("stop task"),
        Effect::TaskSendInput { .. } => Some("send task input"),
        Effect::ContinueSession { .. } | Effect::ContinueTarget { .. } => Some("continue session"),
        Effect::CancelSession(_) => Some("cancel session"),
        Effect::Cancel => Some("cancel"),
        Effect::Compact { .. } => Some("compact"),
        Effect::SetPermissionMode { .. } => Some("set permission mode"),
        Effect::SetModel { .. } => Some("set model"),
        Effect::SetThinking(_) => Some("set thinking"),
        Effect::Prompt { .. } | Effect::PromptTarget { .. } => Some("prompt"),
        Effect::DequeueInput { .. } => Some("dequeue input"),
        Effect::ResolveInteraction { .. } => Some("resolve interaction"),
        Effect::ExtensionUiResolve { .. } => Some("resolve extension UI"),
        Effect::ReloadExtensions => Some("reload extensions"),
        Effect::ReloadResources => Some("reload resources"),
        Effect::RunCommand { .. } => Some("run command"),
        Effect::AttachFile { .. } => Some("attach file"),
        Effect::PasteClipboardImage => Some("paste image"),
        // Allowed read-only inspection, navigation, and terminal lifecycle effects.
        Effect::OpenSession { .. }
        | Effect::OpenSessionInNewTab { .. }
        | Effect::CloseTab { .. }
        | Effect::ReloadTranscript
        | Effect::ResyncTranscript
        | Effect::RefreshSnapshot
        | Effect::RefreshCommands
        | Effect::LoadSubagentHistory { .. }
        | Effect::LoadHistory { .. }
        | Effect::LoadTree
        | Effect::LoadSessions { .. }
        | Effect::LoadSubsessions { .. }
        | Effect::LoadTriggers { .. }
        | Effect::CompleteCommand { .. }
        | Effect::LoadBoards { .. }
        | Effect::LoadBoardRead { .. }
        | Effect::LoadArtifacts { .. }
        | Effect::LoadArtifactPreview { .. }
        | Effect::JumpPendingApproval(_)
        | Effect::ToggleSidePanel(_)
        | Effect::OpenSidePanel(_)
        | Effect::DismissSubsession(_)
        | Effect::TaskList { .. }
        | Effect::TaskReadOutput { .. }
        | Effect::LoadModels
        | Effect::ListExtensions
        | Effect::FileSearch { .. }
        | Effect::FileSearchCancel { .. }
        | Effect::SetTerminalMode(_)
        | Effect::SetTranscriptPager(_)
        | Effect::CopySelection(_)
        | Effect::OpenExternalEditor
        | Effect::Suspend
        | Effect::Quit => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_only_effect_label_blocks_cancel_and_continue_target() {
        assert!(read_only_effect_label(&Effect::CancelSession("c1".to_string())).is_some());
        assert!(read_only_effect_label(&Effect::Cancel).is_some());
        assert!(read_only_effect_label(&Effect::Compact { instructions: None }).is_some());
        assert!(
            read_only_effect_label(&Effect::ContinueTarget {
                session_id: "c1".to_string(),
                recovery_note: None,
            })
            .is_some()
        );
        assert!(
            read_only_effect_label(&Effect::SetModel {
                model: "m".to_string(),
                provider: None,
            })
            .is_some()
        );
        assert!(read_only_effect_label(&Effect::SetThinking("high".to_string())).is_some());
        assert!(
            read_only_effect_label(&Effect::PromptTarget {
                prompt_id: 1,
                session_id: "c1".to_string(),
                content: Vec::new(),
                behavior: loom_app_client::StreamingBehavior::FollowUp,
            })
            .is_some()
        );
        assert!(
            read_only_effect_label(&Effect::DequeueInput {
                session_id: "s1".to_string(),
                input_id: "i1".to_string(),
            })
            .is_some()
        );
        assert!(read_only_effect_label(&Effect::ReloadExtensions).is_some());
        assert!(read_only_effect_label(&Effect::ReloadResources).is_some());
        assert_eq!(
            read_only_effect_label(&Effect::Rename {
                session_id: "s1".to_string(),
                name: "renamed".to_string(),
            }),
            Some("rename session")
        );
        assert_eq!(
            read_only_effect_label(&Effect::DeleteSession("s1".to_string())),
            Some("delete session")
        );
        assert!(
            read_only_effect_label(&Effect::AttachFile {
                path: std::path::PathBuf::from("file.txt"),
            })
            .is_some()
        );
        assert!(read_only_effect_label(&Effect::PasteClipboardImage).is_some());
        assert!(read_only_effect_label(&Effect::LoadSessions { request_id: 1 }).is_none());
        assert!(read_only_effect_label(&Effect::LoadTree).is_none());
        assert!(read_only_effect_label(&Effect::ToggleSidePanel("c1".to_string())).is_none());
        assert!(read_only_effect_label(&Effect::Quit).is_none());
    }
}
