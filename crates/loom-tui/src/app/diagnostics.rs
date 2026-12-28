//! Resource diagnostic surfacing/deduplication and reload/continuation RPC
//! outcome handlers for [`AppState`].

use loom_app_client::{
    ClientError, ResourceDiagnosticInfo, ResourceReloadResult, SessionContinueResult, methods,
};

use crate::transcript::NoticeLevel;

use super::effects::Effect;
use super::state::AppState;

impl AppState {
    /// Aggregate resource diagnostics into `self.diagnostics` (deduplicated)
    /// without spamming individual transcript notice cells.
    ///
    /// On reload (`notify_changes == true`), surfaces a concise hint only when
    /// new or changed diagnostics appear.
    pub(crate) fn surface_resource_diagnostics(
        &mut self,
        diagnostics: &[ResourceDiagnosticInfo],
        notify_changes: bool,
    ) {
        let mut changed = 0usize;
        let mut next_seen = Vec::with_capacity(diagnostics.len());
        let mut next_keys = std::collections::HashSet::with_capacity(diagnostics.len());
        for diag in diagnostics {
            if next_seen.contains(diag) {
                continue;
            }
            let entry = super::diagnostics_modal::diagnostic_from_resource(diag);
            next_keys.insert(entry.key.clone());
            let already_seen = self.seen_diagnostics.contains(diag);
            if !already_seen {
                changed += 1;
            }
            if !already_seen || !self.diagnostics.contains_key(&entry.key) {
                self.record_diagnostic(entry);
            }
            next_seen.push(diag.clone());
        }
        self.diagnostics
            .retain(|key, item| item.source != "Resource" || next_keys.contains(key));
        self.refresh_open_diagnostics_modal();
        self.seen_diagnostics = next_seen;
        if notify_changes && changed > 0 {
            let noun = if changed == 1 {
                "diagnostic"
            } else {
                "diagnostics"
            };
            self.status_hint = Some(format!(
                "{changed} new resource {noun} — run /diagnostics to inspect"
            ));
        }
    }

    pub(crate) fn apply_resources_reloaded(
        &mut self,
        session_id: &str,
        result: Result<ResourceReloadResult, ClientError>,
    ) -> Vec<Effect> {
        if session_id != self.session_id {
            return Vec::new();
        }
        match result {
            Ok(reloaded) => {
                let summary = format_resource_reload_summary(&reloaded);
                self.transcript.push_notice(summary, NoticeLevel::Dim);
                self.surface_resource_diagnostics(&reloaded.diagnostics, true);
                let mut effects = Vec::new();
                if self.method_supported(methods::COMMAND_LIST) {
                    effects.push(Effect::RefreshCommands);
                }
                if self.method_supported(methods::MODEL_LIST) {
                    effects.push(Effect::LoadModels);
                }
                effects
            }
            Err(error) => {
                self.report_error("reload resources", &error);
                Vec::new()
            }
        }
    }

    pub(crate) fn apply_continued(
        &mut self,
        session_id: &str,
        result: Result<SessionContinueResult, ClientError>,
    ) -> Vec<Effect> {
        if session_id != self.session_id {
            let tracked_child = self
                .subsessions
                .iter()
                .any(|desc| desc.child_session_id == session_id);
            if !tracked_child {
                return Vec::new();
            }
            match result {
                Ok(continued) => {
                    self.status_hint = Some(format!(
                        "continuing {session_id} (invocation {})",
                        continued.invocation_id
                    ));
                }
                Err(error) => {
                    self.report_error("continue subsession", &error);
                }
            }
            return Vec::new();
        }
        match result {
            Ok(continued) => {
                self.resumable = false;
                self.pause_reason = None;
                self.transcript.push_notice(
                    format!(
                        "continuing session (invocation {})",
                        continued.invocation_id
                    ),
                    NoticeLevel::Dim,
                );
                vec![Effect::RefreshSnapshot]
            }
            Err(error) => {
                self.report_error("continue session", &error);
                Vec::new()
            }
        }
    }
}

fn format_resource_reload_summary(result: &ResourceReloadResult) -> String {
    let mut parts = Vec::new();
    if !result.added.is_empty() {
        parts.push(format!("+{} added", result.added.len()));
    }
    if !result.updated.is_empty() {
        parts.push(format!("~{} updated", result.updated.len()));
    }
    if !result.removed.is_empty() {
        parts.push(format!("-{} removed", result.removed.len()));
    }
    if !result.invalid.is_empty() {
        parts.push(format!("!{} invalid", result.invalid.len()));
    }
    if parts.is_empty() {
        format!("resources unchanged (gen {})", result.generation)
    } else {
        format!(
            "resources reloaded (gen {}): {}",
            result.generation,
            parts.join(", ")
        )
    }
}

pub(super) fn extensions_report(list: &loom_app_client::ExtensionListResult) -> String {
    let mut lines = vec![format!("generation: {}", list.generation)];
    if list.extensions.is_empty() {
        lines.push("no extensions loaded".to_string());
    }
    for extension in &list.extensions {
        let mut header = extension.name.clone();
        if !extension.version.is_empty() {
            header.push_str(&format!(" {}", extension.version));
        }
        if let Some(api_version) = &extension.api_version {
            header.push_str(&format!(" (api v{api_version})"));
        }
        if let Some(source) = &extension.source {
            header.push_str(&format!(" — {source}"));
        }
        lines.push(header);
        if !extension.capabilities.is_empty() {
            lines.push(format!(
                "  capabilities: {}",
                extension.capabilities.join(", ")
            ));
        }
        for error in &extension.errors {
            lines.push(format!("  error: {error}"));
        }
    }
    lines.join("\n")
}
