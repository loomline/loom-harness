//! Palette pagination, `Tab` completion dispatch, and unprefixed path accept
//! helpers extracted from `dispatch.rs`.

use super::super::effects::Effect;
use super::super::state::AppState;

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
        if !self.method_supported(loom_app_client::methods::FILES_SEARCH) {
            let effects = self.file_search.reset();
            return self.filter_file_search_cancel(effects);
        }
        if let Some(token) =
            crate::file_search::detect_file_token(self.composer.atoms(), self.composer.cursor())
        {
            let mut effects = self.file_search.reopen(token, self.spinner_tick);
            effects.extend(self.sync_mentions());
            return self.filter_file_search_cancel(effects);
        }
        if let Some(token) = crate::file_search::detect_unprefixed_path_token_atoms(
            self.composer.atoms(),
            self.composer.cursor(),
        ) {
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
        let effects = self.file_search.reset();
        self.triggers.reset();
        self.sync_palette();
        effects
    }
}
