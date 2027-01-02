//! Deduplicated diagnostics aggregation, `/diagnostics` modal state/keys, and
//! toast descriptor TTL expiration.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use loom_app_client::{
    DiagnosticEntry, DiagnosticLevel, DiagnosticSeverity, LoomError, ResourceDiagnosticInfo, UiSlot,
};

use crate::action::ModalAction;
use crate::input::KeyStroke;

use super::modal_keys::{ModalKeyOutcome, plain_char};
use super::modals::Modal;
use super::state::AppState;

/// Default auto-dismiss timeout for `UiSlot::Toast` descriptors without an explicit `ttl_ms`.
pub(crate) const DEFAULT_TOAST_TTL_MS: u64 = 5_000;

/// Canonical display order for diagnostic source groups.
pub const DIAGNOSTIC_GROUPS: &[&str] = &["MCP", "Extension", "Resource", "Model", "Runtime"];

pub(crate) fn cache_miss_diagnostic(
    event: &loom_app_client::SessionEvent,
) -> Option<DiagnosticEntry> {
    let loom_app_client::SessionEvent::CacheMissDiagnostic {
        context_epoch,
        missed_tokens,
        prev_prompt_tokens,
        curr_prompt_tokens,
        cache_read_tokens,
        epoch_switch_reason,
        idle_gap_secs,
        model_changed,
    } = event
    else {
        return None;
    };
    let mut causes = Vec::new();
    if let Some(reason) = epoch_switch_reason.as_deref() {
        causes.push(reason.to_string());
    }
    if let Some(gap) = idle_gap_secs
        && *gap > 0
    {
        causes.push(format!("idle {gap}s"));
    }
    if *model_changed {
        causes.push("model changed".to_string());
    }
    let cause_text = if causes.is_empty() {
        String::new()
    } else {
        format!(" ({})", causes.join(", "))
    };
    Some(DiagnosticEntry {
        key: format!("cache_miss:epoch:{context_epoch}"),
        source: "Runtime".to_string(),
        level: DiagnosticLevel::Warning,
        summary: format!(
            "cache miss: {} tokens{cause_text}",
            crate::view::format::compact_tokens(*missed_tokens)
        ),
        detail: Some(format!(
            "epoch={context_epoch} prev_prompt={prev_prompt_tokens} curr_prompt={curr_prompt_tokens} cache_read={cache_read_tokens}"
        )),
        remediation: None,
    })
}

/// One deduplicated diagnostic tracked in [`AppState::diagnostics`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientDiagnostic {
    pub key: String,
    pub source: String,
    pub level: DiagnosticLevel,
    pub summary: String,
    pub detail: Option<String>,
    pub remediation: Option<String>,
    pub count: u32,
    /// True when this diagnostic originated from an authoritative protocol
    /// snapshot list and should be pruned once absent from future snapshots.
    pub from_protocol: bool,
}

impl ClientDiagnostic {
    pub(crate) fn from_entry(entry: DiagnosticEntry) -> Self {
        Self {
            key: entry.key,
            source: normalize_source(&entry.source).to_string(),
            level: entry.level,
            summary: entry.summary,
            detail: entry.detail,
            remediation: entry.remediation,
            count: 1,
            from_protocol: false,
        }
    }
}

/// State owned by `Modal::Diagnostics`.
#[derive(Debug, Clone, Default)]
pub struct DiagnosticsModalState {
    /// Snapshot of grouped diagnostics in display order.
    pub items: Vec<ClientDiagnostic>,
    /// Currently selected index in `items`.
    pub selected: usize,
    /// Scroll offset for the detail/remediation pane.
    pub detail_scroll: usize,
}

impl DiagnosticsModalState {
    pub(crate) fn from_diagnostics(diagnostics: &BTreeMap<String, ClientDiagnostic>) -> Self {
        let mut items = Vec::with_capacity(diagnostics.len());
        for &group in DIAGNOSTIC_GROUPS {
            let mut group_items: Vec<&ClientDiagnostic> = diagnostics
                .values()
                .filter(|item| item.source == group)
                .collect();
            group_items.sort_by(|a, b| b.level.cmp(&a.level).then_with(|| a.key.cmp(&b.key)));
            items.extend(group_items.into_iter().cloned());
        }
        Self {
            items,
            selected: 0,
            detail_scroll: 0,
        }
    }

    pub fn selected_item(&self) -> Option<&ClientDiagnostic> {
        self.items.get(self.selected)
    }
}

/// Normalize a raw source string into one of [`DIAGNOSTIC_GROUPS`].
pub(crate) fn normalize_source(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "mcp" => "MCP",
        "extension" | "ext" => "Extension",
        "resource" | "skill" | "prompt" | "theme" => "Resource",
        "model" | "provider" => "Model",
        _ => "Runtime",
    }
}

/// Build a [`DiagnosticEntry`] from a [`LoomError`].
pub(crate) fn diagnostic_from_loom_error(source: &str, error: &LoomError) -> DiagnosticEntry {
    let source_group = normalize_source(source);
    let badge = crate::transcript::remediation_for_error_kind(error.kind).map(str::to_string);
    let key = format!(
        "{}:{:?}:{}",
        source_group.to_ascii_lowercase(),
        error.kind,
        error.provider_code.as_deref().unwrap_or("generic")
    );
    let mut detail_parts = Vec::new();
    if let Some(status) = error
        .details
        .as_ref()
        .and_then(|d| d.get("http_status"))
        .and_then(serde_json::Value::as_u64)
    {
        detail_parts.push(format!("HTTP {status}"));
    }
    if let Some(req_id) = error
        .request_id
        .as_deref()
        .filter(|id| !id.trim().is_empty())
    {
        detail_parts.push(format!("request_id: {req_id}"));
    }
    if let Some(code) = error
        .provider_code
        .as_deref()
        .filter(|c| !c.trim().is_empty())
    {
        detail_parts.push(format!("provider_code: {code}"));
    }
    detail_parts.push(error.message.clone());
    DiagnosticEntry {
        key,
        source: source_group.to_string(),
        level: DiagnosticLevel::Error,
        summary: error.message.clone(),
        detail: (!detail_parts.is_empty()).then(|| detail_parts.join("\n")),
        remediation: badge,
    }
}

/// Convert a [`ResourceDiagnosticInfo`] into a keyed [`DiagnosticEntry`].
pub(crate) fn diagnostic_from_resource(diag: &ResourceDiagnosticInfo) -> DiagnosticEntry {
    let level = match diag.severity {
        DiagnosticSeverity::Error => DiagnosticLevel::Error,
        DiagnosticSeverity::Warning => DiagnosticLevel::Warning,
        DiagnosticSeverity::Info => DiagnosticLevel::Info,
        _ => DiagnosticLevel::Warning,
    };
    let key = format!("resource:{}:{}:{}", diag.code, diag.path, diag.message);
    let summary = if diag.path.is_empty() || diag.message.contains(&diag.path) {
        format!("[{}] {}", diag.code, diag.message)
    } else {
        format!("[{}] {} ({})", diag.code, diag.message, diag.path)
    };
    let mut detail_lines = Vec::new();
    if !diag.path.is_empty() {
        detail_lines.push(format!("path: {}", diag.path));
    }
    if let Some(replaced) = diag.replaced_path.as_deref().filter(|s| !s.is_empty()) {
        detail_lines.push(format!("replaced: {replaced}"));
    }
    if let Some(kind) = diag.kind.as_deref().filter(|s| !s.is_empty()) {
        detail_lines.push(format!("kind: {kind}"));
    }
    DiagnosticEntry {
        key,
        source: "Resource".to_string(),
        level,
        summary,
        detail: (!detail_lines.is_empty()).then(|| detail_lines.join("\n")),
        remediation: Some("run /reload after fixing or check resource trust settings".to_string()),
    }
}

/// Route keys for `Modal::Diagnostics`.
pub(crate) fn diagnostics_modal_key(
    state: &mut DiagnosticsModalState,
    key: KeyStroke,
    action: Option<ModalAction>,
) -> ModalKeyOutcome {
    match action {
        Some(ModalAction::Cancel | ModalAction::Confirm) => ModalKeyOutcome::Close,
        Some(ModalAction::Up) => {
            if state.selected > 0 {
                state.selected -= 1;
                state.detail_scroll = 0;
            }
            ModalKeyOutcome::None
        }
        Some(ModalAction::Down) => {
            if state.selected + 1 < state.items.len() {
                state.selected += 1;
                state.detail_scroll = 0;
            }
            ModalKeyOutcome::None
        }
        Some(ModalAction::PageUp) => {
            state.detail_scroll = state.detail_scroll.saturating_sub(4);
            ModalKeyOutcome::None
        }
        Some(ModalAction::PageDown) => {
            state.detail_scroll = state.detail_scroll.saturating_add(4);
            ModalKeyOutcome::None
        }
        Some(ModalAction::Top) => {
            state.selected = 0;
            state.detail_scroll = 0;
            ModalKeyOutcome::None
        }
        Some(ModalAction::Bottom) => {
            state.selected = state.items.len().saturating_sub(1);
            state.detail_scroll = 0;
            ModalKeyOutcome::None
        }
        Some(ModalAction::Newline | ModalAction::Prev | ModalAction::Next) => ModalKeyOutcome::None,
        None => match plain_char(key) {
            Some('q') => ModalKeyOutcome::Close,
            Some('k') => {
                if state.selected > 0 {
                    state.selected -= 1;
                    state.detail_scroll = 0;
                }
                ModalKeyOutcome::None
            }
            Some('j') => {
                if state.selected + 1 < state.items.len() {
                    state.selected += 1;
                    state.detail_scroll = 0;
                }
                ModalKeyOutcome::None
            }
            _ => ModalKeyOutcome::None,
        },
    }
}

impl AppState {
    /// Insert or update a diagnostic, incrementing its occurrence count on duplicate keys.
    pub(crate) fn record_diagnostic(&mut self, entry: DiagnosticEntry) {
        let incoming = ClientDiagnostic::from_entry(entry);
        match self.diagnostics.get_mut(&incoming.key) {
            Some(existing) => {
                existing.source = incoming.source;
                existing.level = incoming.level;
                existing.summary = incoming.summary;
                existing.detail = incoming.detail;
                existing.remediation = incoming.remediation;
                existing.count = existing.count.saturating_add(1);
            }
            None => {
                self.diagnostics.insert(incoming.key.clone(), incoming);
            }
        }
        self.refresh_open_diagnostics_modal();
    }

    /// Synchronize authoritative protocol diagnostics (e.g. MCP/extension/runtime
    /// entries from snapshots), pruning any resolved protocol diagnostic
    /// regardless of its `source`.
    pub(crate) fn sync_protocol_diagnostics(&mut self, entries: &[DiagnosticEntry]) {
        let incoming_keys: std::collections::HashSet<&str> =
            entries.iter().map(|entry| entry.key.as_str()).collect();
        self.diagnostics
            .retain(|key, item| !item.from_protocol || incoming_keys.contains(key.as_str()));
        for entry in entries {
            let mut next = ClientDiagnostic::from_entry(entry.clone());
            next.from_protocol = true;
            if let Some(existing) = self.diagnostics.get(&next.key) {
                next.count = existing.count;
            }
            self.diagnostics.insert(next.key.clone(), next);
        }
        self.refresh_open_diagnostics_modal();
    }

    /// Number of warning or error diagnostics currently tracked.
    pub fn warning_or_error_diagnostic_count(&self) -> usize {
        self.diagnostics
            .values()
            .filter(|item| {
                matches!(
                    item.level,
                    DiagnosticLevel::Warning | DiagnosticLevel::Error
                )
            })
            .count()
    }

    /// Open the grouped read-only `/diagnostics` modal.
    pub(crate) fn open_diagnostics_modal(&mut self) -> Vec<super::effects::Effect> {
        let modal_state = DiagnosticsModalState::from_diagnostics(&self.diagnostics);
        self.modals.push(Modal::Diagnostics(modal_state));
        self.reset_file_search()
    }

    /// Refresh an already-open diagnostics modal if live diagnostics change.
    pub(crate) fn refresh_open_diagnostics_modal(&mut self) {
        let next = DiagnosticsModalState::from_diagnostics(&self.diagnostics);
        for modal in self.modals.iter_mut() {
            if let Modal::Diagnostics(state) = modal {
                let prev_key = state.selected_item().map(|item| item.key.clone());
                state.items = next.items.clone();
                state.selected = prev_key
                    .and_then(|key| state.items.iter().position(|item| item.key == key))
                    .unwrap_or_else(|| state.selected.min(state.items.len().saturating_sub(1)));
            }
        }
    }

    /// Format a compact warning badge label for the footer, or `None` if clean.
    pub(crate) fn diagnostics_badge_label(&self) -> Option<String> {
        let count = self.warning_or_error_diagnostic_count();
        (count > 0).then(|| format!("⚠ {count}"))
    }

    /// Keep insertion timestamps in sync with current toast descriptors.
    /// Existing identical toasts keep their original timestamp; new or modified
    /// toasts reset their TTL timer.
    pub(crate) fn sync_toast_timestamps(
        &mut self,
        previous: &BTreeMap<(String, String), loom_app_client::UiDescriptor>,
        now: Instant,
    ) {
        let mut next_ts = BTreeMap::new();
        for (key, desc) in &self.ui_descriptors {
            if desc.slot != UiSlot::Toast {
                continue;
            }
            let unchanged = previous.get(key).is_some_and(|prev| prev == desc);
            let inserted_at = if unchanged {
                self.toast_inserted_at.get(key).copied().unwrap_or(now)
            } else {
                now
            };
            next_ts.insert(key.clone(), inserted_at);
        }
        self.toast_inserted_at = next_ts;
    }

    /// Remove any `UiSlot::Toast` descriptor whose TTL has elapsed at `now`.
    pub(crate) fn prune_expired_toasts(&mut self, now: Instant) -> bool {
        let expired: Vec<(String, String)> = self
            .ui_descriptors
            .iter()
            .filter(|(key, desc)| {
                if desc.slot != UiSlot::Toast {
                    return false;
                }
                let ttl_ms = desc.ttl_ms.unwrap_or(DEFAULT_TOAST_TTL_MS);
                let Some(&inserted_at) = self.toast_inserted_at.get(*key) else {
                    return false;
                };
                now.saturating_duration_since(inserted_at) >= Duration::from_millis(ttl_ms)
            })
            .map(|(key, _)| key.clone())
            .collect();
        if expired.is_empty() {
            return false;
        }
        for key in expired {
            self.ui_descriptors.remove(&key);
            self.toast_inserted_at.remove(&key);
        }
        true
    }

    /// Record a connection loss with optional detail and increment the reconnect attempt counter.
    pub(crate) fn record_connection_lost(&mut self, detail: Option<String>) {
        self.connection_lost = true;
        self.reconnect_attempt = self.reconnect_attempt.saturating_add(1);
        if let Some(reason) = detail.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            self.reconnect_detail = Some(reason.to_string());
        }
        let summary = self.connection_lost_label();
        self.persistent_alert = Some(summary.clone());
        self.record_diagnostic(DiagnosticEntry {
            key: "runtime:reconnect".to_string(),
            source: "Runtime".to_string(),
            level: DiagnosticLevel::Warning,
            summary,
            detail: self.reconnect_detail.clone(),
            remediation: Some("waiting for reconnect or restart app-server".to_string()),
        });
    }

    /// Update live reconnect status after a failed backoff retry attempt.
    pub(crate) fn record_reconnect_failure(&mut self, attempt: u32, detail: String) {
        self.connection_lost = true;
        self.reconnect_attempt = attempt.max(1);
        let trimmed = detail.trim();
        if !trimmed.is_empty() {
            self.reconnect_detail = Some(trimmed.to_string());
        }
        let summary = self.connection_lost_label();
        self.persistent_alert = Some(summary.clone());
        self.record_diagnostic(DiagnosticEntry {
            key: "runtime:reconnect".to_string(),
            source: "Runtime".to_string(),
            level: DiagnosticLevel::Warning,
            summary,
            detail: self.reconnect_detail.clone(),
            remediation: Some("waiting for reconnect or restart app-server".to_string()),
        });
    }

    /// Clear connection-lost state and transient reconnect diagnostics after resubscribe.
    pub(crate) fn clear_connection_lost(&mut self) {
        self.connection_lost = false;
        self.reconnect_attempt = 0;
        self.reconnect_detail = None;
        self.diagnostics.remove("runtime:reconnect");
        self.persistent_alert = None;
        self.refresh_open_diagnostics_modal();
        self.status_hint = Some("reconnected".to_string());
    }

    /// Formatted connection-lost status label including attempt and reason.
    pub(crate) fn connection_lost_label(&self) -> String {
        match (&self.reconnect_detail, self.reconnect_attempt) {
            (Some(detail), attempt) if attempt > 1 => {
                format!("connection lost; reconnecting #{attempt} ({detail})...")
            }
            (Some(detail), _) => format!("connection lost; reconnecting ({detail})..."),
            (None, attempt) if attempt > 1 => {
                format!("connection lost; reconnecting #{attempt}...")
            }
            (None, _) => "connection lost; reconnecting...".to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::action::Action;
    use crate::input::TermInput;
    use crossterm::event::{KeyCode, KeyModifiers};
    use loom_app_client::{SessionInfo, SessionStatus, Snapshot};

    fn state_with_diagnostics() -> AppState {
        let mut state = AppState::from_snapshot(&Snapshot {
            session_id: "s-diag".to_string(),
            log_epoch: 1,
            seq: 0,
            commit_seq: Default::default(),
            writer_epoch: 0,
            branch_id: None,
            head: None,
            status: SessionStatus::Idle,
            pause_reason: None,
            resumable: false,
            subsession: None,
            subsessions: Vec::new(),
            active_turn: None,
            active_work: None,
            tasks: Vec::new(),
            info: SessionInfo::default(),
            messages: Vec::new(),
            history_cursor: None,
            pending_interactions: Vec::new(),
            pending_ui_prompt_count: 0,
            pending_extension_ui: Vec::new(),
            usage: None,
            extension_states: Vec::new(),
            ui_descriptors: Vec::new(),
            ui_render_descriptors: Vec::new(),
            ui_resources: Vec::new(),
            themes: Vec::new(),
            queued_inputs: Vec::new(),
            diagnostics: Vec::new(),
        });
        for i in 0..3 {
            state.record_diagnostic(DiagnosticEntry {
                key: format!("diag-{i}"),
                source: "Runtime".to_string(),
                level: DiagnosticLevel::Warning,
                summary: format!("warning {i}"),
                detail: Some(
                    (0..20)
                        .map(|l| format!("line {l}"))
                        .collect::<Vec<_>>()
                        .join("\n"),
                ),
                remediation: None,
            });
        }
        state
    }

    fn key(code: KeyCode) -> TermInput {
        TermInput::Key(KeyStroke::new(code, KeyModifiers::NONE))
    }

    fn diag_modal(state: &AppState) -> &DiagnosticsModalState {
        match state.modals.top() {
            Some(Modal::Diagnostics(diag)) => diag,
            other => panic!("expected Modal::Diagnostics, got {other:?}"),
        }
    }

    #[test]
    fn modal_action_rejects_non_modal_actions() {
        assert_eq!(ModalAction::from_action(&Action::Cancel), None);
        assert_eq!(ModalAction::from_action(&Action::Submit), None);
        assert_eq!(ModalAction::from_action(&Action::ScrollUp), None);
        assert_eq!(
            ModalAction::from_action(&Action::ModalCancel),
            Some(ModalAction::Cancel)
        );
        assert_eq!(
            ModalAction::from_action(&Action::ModalConfirm),
            Some(ModalAction::Confirm)
        );
    }

    #[test]
    fn diagnostics_modal_navigates_and_closes_via_esc_enter_and_q() {
        let mut state = state_with_diagnostics();
        let _ = state.submit_command("/diagnostics");
        assert_eq!(diag_modal(&state).selected, 0);

        // Arrow and vim j/k navigation update selection and reset detail_scroll.
        state.handle_term(key(KeyCode::PageDown));
        assert_eq!(diag_modal(&state).detail_scroll, 4);
        state.handle_term(key(KeyCode::PageUp));
        assert_eq!(diag_modal(&state).detail_scroll, 0);
        state.handle_term(key(KeyCode::PageDown));
        assert_eq!(diag_modal(&state).detail_scroll, 4);

        state.handle_term(key(KeyCode::Down));
        assert_eq!(diag_modal(&state).selected, 1);
        assert_eq!(diag_modal(&state).detail_scroll, 0);
        state.handle_term(key(KeyCode::Char('j')));
        assert_eq!(diag_modal(&state).selected, 2);
        state.handle_term(key(KeyCode::Up));
        assert_eq!(diag_modal(&state).selected, 1);
        state.handle_term(key(KeyCode::Char('k')));
        assert_eq!(diag_modal(&state).selected, 0);

        // End/Home jump to last/first item.
        state.handle_term(key(KeyCode::End));
        assert_eq!(diag_modal(&state).selected, 2);
        state.handle_term(key(KeyCode::Home));
        assert_eq!(diag_modal(&state).selected, 0);

        // Esc closes.
        state.handle_term(key(KeyCode::Esc));
        assert!(state.modals.is_empty());

        // Enter closes.
        let _ = state.submit_command("/diagnostics");
        assert!(!state.modals.is_empty());
        state.handle_term(key(KeyCode::Enter));
        assert!(state.modals.is_empty());

        // Plain 'q' closes.
        let _ = state.submit_command("/diagnostics");
        assert!(!state.modals.is_empty());
        state.handle_term(key(KeyCode::Char('q')));
        assert!(state.modals.is_empty());
    }
}
