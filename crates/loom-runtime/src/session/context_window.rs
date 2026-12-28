//! Effective context-window resolution aligned with explicit overrides and
//! provider-reported response models.

use super::RuntimeSession;

impl RuntimeSession {
    /// Resolve the effective context window displayed and reported for this
    /// session: explicit config override (request or response model) wins over
    /// a `response_model` catalog entry, which wins over the request model's
    /// effective catalog/fallback window.
    pub fn effective_context_window(&self) -> u64 {
        if let Some(window) = self
            .config
            .models
            .get(&self.resolved.model)
            .and_then(|ov| ov.context_window)
            .filter(|&w| w > 0)
        {
            return window as u64;
        }
        if let Some(response_model) = self.latest_response_model().ok().flatten() {
            if let Some(window) = self
                .config
                .models
                .get(&response_model)
                .and_then(|ov| ov.context_window)
                .filter(|&w| w > 0)
            {
                return window as u64;
            }
            if let Some(info) = self
                .catalog
                .get_by_key(
                    &self.resolved.info.effective_api(),
                    Some(&self.resolved.provider),
                    &response_model,
                )
                .or_else(|| {
                    self.catalog
                        .get_for_provider(&self.resolved.provider, &response_model)
                })
                .or_else(|| self.catalog.get(&response_model))
            {
                let window = info.effective_capabilities().context_window;
                if window > 0 {
                    return window as u64;
                }
            }
        }
        self.resolved.info.effective.context_window as u64
    }
}
