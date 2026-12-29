//! Picker synchronization helpers extracted from `update.rs`.

use loom_app_client::SessionListEntry;

use super::modals::{Modal, filter_models, model_matches_current};
use super::state::AppState;

impl AppState {
    pub(crate) fn finish_sessions_load(&mut self, sessions: Option<Vec<SessionListEntry>>) {
        for modal in self.modals.iter_mut() {
            if let Modal::SessionPicker {
                entries,
                loading,
                selected,
                ..
            } = modal
            {
                *loading = false;
                if let Some(list) = &sessions {
                    *entries = list.clone();
                    *selected = 0;
                }
            }
        }
    }

    pub(crate) fn apply_models(&mut self, models: Vec<loom_app_client::ModelSummary>) {
        for modal in self.modals.iter_mut() {
            if let Modal::ModelPicker {
                models: picker_models,
                selected,
                filter,
                current,
                current_provider,
            } = modal
            {
                let old_key = filter_models(picker_models, &filter.expanded_text())
                    .get(*selected)
                    .map(|model| (model.provider.clone(), model.id.clone()));
                *picker_models = models.clone();
                let filtered = filter_models(picker_models, &filter.expanded_text());
                *selected = match old_key {
                    Some((provider, id)) => filtered
                        .iter()
                        .position(|model| model.provider == provider && model.id == id)
                        .unwrap_or(0),
                    None => filtered
                        .iter()
                        .position(|model| {
                            model_matches_current(
                                model,
                                current.as_deref(),
                                current_provider.as_deref(),
                            )
                        })
                        .unwrap_or(0),
                };
            }
        }
        self.models = models;
    }
}
