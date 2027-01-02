//! Generic named artifact index modal state, key handling, and `AppState` helpers.
//!
//! Backs `CommandActionKind::InspectArtifacts` and previews selected content
//! through the existing `artifact/read` RPC.

use std::collections::BTreeMap;

use loom_app_client::{
    ArtifactListParams, ArtifactListResult, ArtifactReadResult, ArtifactRef, ClientError,
    NamedArtifactEntry, methods,
};

use crate::action::ModalAction;
use crate::input::KeyStroke;

use super::effects::Effect;
use super::modal_keys::{ModalKeyOutcome, move_selection, plain_char};
use super::modals::{MODAL_SCROLL_PAGE, Modal};
use super::state::AppState;

/// Maximum bytes requested per artifact preview read.
pub const ARTIFACT_PREVIEW_BYTES: usize = 32 * 1024;

/// State owned by `Modal::Artifacts`.
#[derive(Debug, Clone)]
pub struct ArtifactModalState {
    /// Owning session id when the modal was opened.
    pub session_id: String,
    /// Monotonic generation id assigned when the modal is opened.
    pub modal_id: u64,
    /// Sequence id of the latest `artifact/list` request issued by this modal.
    pub list_request_id: u64,
    /// Sequence id of the latest `artifact/read` request issued by this modal.
    pub preview_request_id: u64,
    /// Next request sequence id allocated within this modal.
    next_request_id: u64,
    /// Optional scope filter supplied when opening the modal.
    pub scope_id: Option<String>,
    /// Artifacts returned by `artifact/list` or collected from truncated tool cells.
    pub artifacts: Vec<NamedArtifactEntry>,
    /// Exact artifact references keyed by `artifact_id` for entries whose
    /// `location` is not `blob:<id>` (such as truncated tool output).
    pub artifact_refs: BTreeMap<String, ArtifactRef>,
    /// Highlighted row in the artifact list.
    pub selected: usize,
    /// Decoded preview text for the selected artifact.
    pub preview: Option<String>,
    /// Artifact id matching `preview` to ignore stale async responses.
    pub preview_artifact_id: Option<String>,
    /// Top line offset inside the preview pane.
    pub preview_scroll: usize,
    /// Rendered visual line count from the most recent view pass (for scroll clamping).
    pub preview_rendered_lines: usize,
    /// Byte offset for loading the next preview page, when truncated.
    pub preview_next_offset: Option<u64>,
    /// True when the in-flight preview read should append instead of replace.
    pub preview_appending: bool,
    /// Whether `preview` was truncated at [`ARTIFACT_PREVIEW_BYTES`].
    pub preview_truncated: bool,
    /// Whether an `artifact/read` preview call is in flight.
    pub preview_loading: bool,
    /// Whether `artifact/list` is in flight.
    pub loading: bool,
    /// Last RPC error displayed inline inside the modal.
    pub error: Option<String>,
}

impl ArtifactModalState {
    /// Create a new artifact inspector modal state.
    pub fn new(scope_id: Option<String>, loading: bool) -> Self {
        Self {
            session_id: String::new(),
            modal_id: 0,
            list_request_id: 0,
            preview_request_id: 0,
            next_request_id: 1,
            scope_id,
            artifacts: Vec::new(),
            artifact_refs: BTreeMap::new(),
            selected: 0,
            preview: None,
            preview_artifact_id: None,
            preview_scroll: 0,
            preview_rendered_lines: 0,
            preview_next_offset: None,
            preview_appending: false,
            preview_truncated: false,
            preview_loading: false,
            loading,
            error: None,
        }
    }

    /// Allocate a non-zero monotonic request sequence id for this modal.
    pub(crate) fn allocate_request_id(&mut self) -> u64 {
        let id = self.next_request_id;
        self.next_request_id = self.next_request_id.wrapping_add(1).max(1);
        id
    }

    /// Currently selected artifact entry, if any.
    pub fn selected_entry(&self) -> Option<&NamedArtifactEntry> {
        self.artifacts.get(self.selected)
    }

    /// Builds `ArtifactListParams` reflecting the active scope filter.
    pub fn list_params(&self, session_id: &str) -> ArtifactListParams {
        ArtifactListParams {
            session_id: session_id.to_string(),
            scope_id: self.scope_id.clone(),
            kind: None,
        }
    }

    /// Applies an `artifact/list` result and returns the selected entry when a
    /// preview should be fetched.
    pub fn apply_list(&mut self, artifacts: Vec<NamedArtifactEntry>) -> Option<NamedArtifactEntry> {
        let prev_id = self.selected_entry().map(|entry| entry.id.clone());
        self.artifacts = artifacts;
        self.artifact_refs.clear();
        self.loading = false;
        self.error = None;
        self.selected = prev_id
            .and_then(|id| self.artifacts.iter().position(|entry| entry.id == id))
            .unwrap_or(0)
            .min(self.artifacts.len().saturating_sub(1));
        if let Some(entry) = self.selected_entry().cloned() {
            if self.preview_artifact_id.as_deref() != Some(&entry.artifact_id) {
                self.preview_loading = true;
                self.preview_artifact_id = Some(entry.artifact_id.clone());
                self.preview = None;
                self.preview_scroll = 0;
                self.preview_rendered_lines = 0;
                self.preview_next_offset = None;
                self.preview_appending = false;
                self.preview_truncated = false;
                return Some(entry);
            }
        } else {
            self.preview = None;
            self.preview_artifact_id = None;
            self.preview_loading = false;
            self.preview_rendered_lines = 0;
            self.preview_next_offset = None;
            self.preview_appending = false;
            self.preview_truncated = false;
        }
        None
    }

    /// Applies an `artifact/read` preview result when it matches the active selection.
    pub fn apply_preview(&mut self, artifact_id: &str, result: ArtifactReadResult) {
        if self.preview_artifact_id.as_deref() != Some(artifact_id) {
            return;
        }
        let append = self.preview_appending;
        self.preview_loading = false;
        self.preview_appending = false;
        self.preview_next_offset = result.next_offset.map(|n| n as u64);
        self.preview_truncated = result.next_offset.is_some();
        if !append {
            self.preview_scroll = 0;
            self.preview_rendered_lines = 0;
        }
        self.error = None;
        let decoded = match decode_base64(&result.data_base64) {
            Ok(bytes) => match String::from_utf8(bytes) {
                Ok(text) => text,
                Err(_) => format!("[binary artifact: {} bytes]", result.total_bytes),
            },
            Err(err) => format!("[failed to decode preview: {err}]"),
        };
        if append {
            if let Some(existing) = self.preview.as_mut() {
                existing.push_str(&decoded);
            } else {
                self.preview = Some(decoded);
            }
        } else {
            self.preview = Some(decoded);
        }
    }
}

/// Decodes standard RFC 4648 base64 (with `=` padding) without pulling the
/// `base64` crate into `loom-tui`'s dependency allowlist.
fn decode_base64(input: &str) -> Result<Vec<u8>, &'static str> {
    fn sextet(byte: u8) -> Result<u8, &'static str> {
        match byte {
            b'A'..=b'Z' => Ok(byte - b'A'),
            b'a'..=b'z' => Ok(byte - b'a' + 26),
            b'0'..=b'9' => Ok(byte - b'0' + 52),
            b'+' => Ok(62),
            b'/' => Ok(63),
            _ => Err("invalid base64 character"),
        }
    }

    let bytes: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    if !bytes.len().is_multiple_of(4) {
        return Err("invalid base64 length");
    }
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for (idx, chunk) in bytes.chunks_exact(4).enumerate() {
        let is_last = idx + 1 == bytes.len() / 4;
        let a = sextet(chunk[0])?;
        let b = sextet(chunk[1])?;
        out.push((a << 2) | (b >> 4));
        if chunk[2] == b'=' {
            if !is_last || chunk[3] != b'=' {
                return Err("invalid base64 padding");
            }
            continue;
        }
        let c = sextet(chunk[2])?;
        out.push((b << 4) | (c >> 2));
        if chunk[3] == b'=' {
            if !is_last {
                return Err("invalid base64 padding");
            }
            continue;
        }
        let d = sextet(chunk[3])?;
        out.push((c << 6) | d);
    }
    Ok(out)
}

fn preview_effect(state: &mut ArtifactModalState) -> Option<Effect> {
    let entry = state.selected_entry()?.clone();
    let artifact_ref = state
        .artifact_refs
        .get(&entry.artifact_id)
        .cloned()
        .map(Box::new);
    let request_id = state.allocate_request_id();
    state.preview_request_id = request_id;
    state.preview_loading = true;
    state.preview_artifact_id = Some(entry.artifact_id.clone());
    state.preview = None;
    state.preview_scroll = 0;
    state.preview_rendered_lines = 0;
    state.preview_next_offset = None;
    state.preview_appending = false;
    state.preview_truncated = false;
    Some(Effect::LoadArtifactPreview {
        entry,
        artifact_ref,
        offset: 0,
        append: false,
        modal_id: state.modal_id,
        request_id,
    })
}

fn load_more_preview_effect(state: &mut ArtifactModalState) -> Option<Effect> {
    if state.preview_loading {
        return None;
    }
    let offset = state.preview_next_offset?;
    let entry = state.selected_entry()?.clone();
    let artifact_ref = state
        .artifact_refs
        .get(&entry.artifact_id)
        .cloned()
        .map(Box::new);
    let request_id = state.allocate_request_id();
    state.preview_request_id = request_id;
    state.preview_loading = true;
    state.preview_appending = true;
    Some(Effect::LoadArtifactPreview {
        entry,
        artifact_ref,
        offset,
        append: true,
        modal_id: state.modal_id,
        request_id,
    })
}

fn list_artifacts_effect(state: &mut ArtifactModalState) -> Effect {
    let request_id = state.allocate_request_id();
    state.list_request_id = request_id;
    Effect::LoadArtifacts {
        scope_id: state.scope_id.clone(),
        modal_id: state.modal_id,
        request_id,
    }
}

pub(crate) fn artifact_modal_key(
    state: &mut ArtifactModalState,
    key: KeyStroke,
    action: Option<ModalAction>,
) -> ModalKeyOutcome {
    match action {
        Some(ModalAction::Cancel) => ModalKeyOutcome::Close,
        Some(ModalAction::Up) => {
            if state.artifacts.is_empty() {
                return ModalKeyOutcome::None;
            }
            let next = move_selection(state.selected, -1, state.artifacts.len());
            if next != state.selected {
                state.selected = next;
                return preview_effect(state)
                    .map_or(ModalKeyOutcome::None, ModalKeyOutcome::Effect);
            }
            ModalKeyOutcome::None
        }
        Some(ModalAction::Down) => {
            if state.artifacts.is_empty() {
                return ModalKeyOutcome::None;
            }
            let next = move_selection(state.selected, 1, state.artifacts.len());
            if next != state.selected {
                state.selected = next;
                return preview_effect(state)
                    .map_or(ModalKeyOutcome::None, ModalKeyOutcome::Effect);
            }
            ModalKeyOutcome::None
        }
        Some(ModalAction::Confirm) => {
            preview_effect(state).map_or(ModalKeyOutcome::None, ModalKeyOutcome::Effect)
        }
        Some(ModalAction::PageUp) => {
            state.preview_scroll = state.preview_scroll.saturating_sub(MODAL_SCROLL_PAGE);
            ModalKeyOutcome::None
        }
        Some(ModalAction::PageDown) => {
            let max = if state.preview_rendered_lines > 0 {
                state.preview_rendered_lines.saturating_sub(1)
            } else {
                state
                    .preview
                    .as_deref()
                    .map_or(0, |text| text.lines().count().saturating_sub(1))
            };
            state.preview_scroll = state
                .preview_scroll
                .saturating_add(MODAL_SCROLL_PAGE)
                .min(max);
            ModalKeyOutcome::None
        }
        _ => match plain_char(key) {
            Some('r') => {
                state.loading = true;
                ModalKeyOutcome::Effect(list_artifacts_effect(state))
            }
            Some('m') => load_more_preview_effect(state)
                .map_or(ModalKeyOutcome::None, ModalKeyOutcome::Effect),
            Some('y') => state
                .preview
                .as_deref()
                .filter(|text| !text.is_empty())
                .map_or(ModalKeyOutcome::None, |text| {
                    ModalKeyOutcome::Effect(Effect::CopySelection(text.to_string()))
                }),
            _ => ModalKeyOutcome::None,
        },
    }
}

impl AppState {
    /// Opens the generic artifact modal backing `CommandActionKind::InspectArtifacts`.
    pub(crate) fn open_artifact_modal(&mut self, scope_id: Option<String>) -> Vec<Effect> {
        let supported = self.method_supported(methods::ARTIFACT_LIST);
        let mut modal = ArtifactModalState::new(scope_id, supported);
        modal.session_id = self.session_id.clone();
        modal.modal_id = self.allocate_modal_id();
        if !supported {
            modal.error = Some("artifact listing is not supported by this server".to_string());
            self.modals.push(Modal::Artifacts(modal));
            return Vec::new();
        }
        let effect = list_artifacts_effect(&mut modal);
        self.modals.push(Modal::Artifacts(modal));
        vec![effect]
    }

    /// Opens the generic artifact modal populated with truncated tool output
    /// artifacts from the active transcript.
    ///
    /// When `call_id` is provided, only that tool call is included. Otherwise
    /// all truncated tool calls with artifact references are listed and the
    /// cursor's cell (in select mode) or the most recent truncated tool call
    /// is selected.
    pub(crate) fn open_truncated_tool_artifact(&mut self, call_id: Option<&str>) -> Vec<Effect> {
        let mut artifacts = Vec::new();
        let mut artifact_refs = BTreeMap::new();
        let mut selected_from_cursor = None;
        let cursor_cell = self
            .select_mode
            .is_active()
            .then(|| self.select_mode.cursor().map(|point| point.cell_id))
            .flatten();
        for cell in self.transcript.cells() {
            match cell.kind() {
                crate::transcript::CellKind::Tool {
                    call_id: cid,
                    name,
                    truncated: Some(info),
                    ..
                } => {
                    if info.artifact_ref.id.is_empty() {
                        continue;
                    }
                    if let Some(target) = call_id
                        && cid != target
                    {
                        continue;
                    }
                    if cursor_cell == Some(cell.id()) {
                        selected_from_cursor = Some(artifacts.len());
                    }
                    artifact_refs.insert(info.artifact_ref.id.clone(), info.artifact_ref.clone());
                    artifacts.push(NamedArtifactEntry {
                        id: cid.clone(),
                        scope_id: self.session_id.clone(),
                        name: format!("{name} ({cid})"),
                        kind: "tool_output".to_string(),
                        artifact_id: info.artifact_ref.id.clone(),
                        byte_len: info.total_bytes as u64,
                        media_type: "text/plain".to_string(),
                        version: 1,
                        author: Some(name.clone()),
                        created_at_ms: 0,
                    });
                }
                crate::transcript::CellKind::ActivityGroup { entries, .. } => {
                    for entry in entries {
                        let crate::transcript::ActivityEntry::Tool { tool, .. } = entry else {
                            continue;
                        };
                        let Some(info) = tool.truncated.as_ref() else {
                            continue;
                        };
                        if info.artifact_ref.id.is_empty() {
                            continue;
                        }
                        if let Some(target) = call_id
                            && tool.call_id != target
                        {
                            continue;
                        }
                        if cursor_cell == Some(cell.id()) {
                            selected_from_cursor = Some(artifacts.len());
                        }
                        artifact_refs
                            .insert(info.artifact_ref.id.clone(), info.artifact_ref.clone());
                        artifacts.push(NamedArtifactEntry {
                            id: tool.call_id.clone(),
                            scope_id: self.session_id.clone(),
                            name: format!("{} ({})", tool.name, tool.call_id),
                            kind: "tool_output".to_string(),
                            artifact_id: info.artifact_ref.id.clone(),
                            byte_len: info.total_bytes as u64,
                            media_type: "text/plain".to_string(),
                            version: 1,
                            author: Some(tool.name.clone()),
                            created_at_ms: 0,
                        });
                    }
                }
                _ => {}
            }
        }
        if artifacts.is_empty() {
            if call_id.is_none() {
                self.status_hint = Some("no truncated tool output artifacts".to_string());
            }
            return Vec::new();
        }
        let selected = selected_from_cursor.unwrap_or_else(|| artifacts.len().saturating_sub(1));
        let mut modal = ArtifactModalState::new(Some("tool output".to_string()), false);
        modal.session_id = self.session_id.clone();
        modal.modal_id = self.allocate_modal_id();
        modal.artifacts = artifacts;
        modal.artifact_refs = artifact_refs;
        modal.selected = selected;
        if !self.method_supported(methods::ARTIFACT_READ) {
            modal.error = Some("artifact reading is not supported by this server".to_string());
            self.modals.push(Modal::Artifacts(modal));
            return Vec::new();
        }
        let effect = preview_effect(&mut modal);
        self.modals.push(Modal::Artifacts(modal));
        effect.into_iter().collect()
    }

    pub(crate) fn apply_artifact_list_outcome(
        &mut self,
        session_id: &str,
        modal_id: u64,
        request_id: u64,
        result: Result<ArtifactListResult, ClientError>,
    ) -> Vec<Effect> {
        if session_id != self.session_id {
            return Vec::new();
        }
        let mut effects = Vec::new();
        match result {
            Ok(list) => {
                for modal in self.modals.iter_mut() {
                    if let Modal::Artifacts(state) = modal
                        && state.modal_id == modal_id
                        && state.list_request_id == request_id
                        && let Some(entry) = state.apply_list(list.artifacts.clone())
                        && self.capabilities.supports_method(methods::ARTIFACT_READ)
                    {
                        let preview_req = state.allocate_request_id();
                        state.preview_request_id = preview_req;
                        effects.push(Effect::LoadArtifactPreview {
                            entry,
                            artifact_ref: None,
                            offset: 0,
                            append: false,
                            modal_id: state.modal_id,
                            request_id: preview_req,
                        });
                    }
                }
            }
            Err(error) => {
                let message = error.to_string();
                let mut matched = false;
                for modal in self.modals.iter_mut() {
                    if let Modal::Artifacts(state) = modal
                        && state.modal_id == modal_id
                        && state.list_request_id == request_id
                    {
                        matched = true;
                        state.loading = false;
                        state.error = Some(message.clone());
                    }
                }
                if matched {
                    self.report_error("list artifacts", &error);
                }
            }
        }
        effects
    }

    pub(crate) fn apply_artifact_preview_outcome(
        &mut self,
        session_id: &str,
        modal_id: u64,
        request_id: u64,
        artifact_id: &str,
        result: Result<ArtifactReadResult, ClientError>,
    ) {
        if session_id != self.session_id {
            return;
        }
        match result {
            Ok(read) => {
                for modal in self.modals.iter_mut() {
                    if let Modal::Artifacts(state) = modal
                        && state.modal_id == modal_id
                        && state.preview_request_id == request_id
                    {
                        state.apply_preview(artifact_id, read.clone());
                    }
                }
            }
            Err(error) => {
                let message = error.to_string();
                let mut matched = false;
                for modal in self.modals.iter_mut() {
                    if let Modal::Artifacts(state) = modal
                        && state.modal_id == modal_id
                        && state.preview_request_id == request_id
                        && state.preview_artifact_id.as_deref() == Some(artifact_id)
                    {
                        matched = true;
                        state.preview_loading = false;
                        state.preview_appending = false;
                        state.error = Some(message.clone());
                    }
                }
                if matched {
                    self.report_error("read artifact", &error);
                }
            }
        }
    }
}
