//! Modal dialog state and the modal stack.

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use loom_app_client::InteractionKind;
use loom_app_client::{
    GrantScope, ModelSummary, PendingInteraction, PermissionModeDescriptor, SessionListEntry,
    SessionTreeResult, ThemeDescriptor, UiDocument,
};

use crate::editor::Composer;

use super::artifact_modal::ArtifactModalState;
use super::ask_user::AskUserWizard;
use super::board_modal::BoardModalState;
use super::diagnostics_modal::DiagnosticsModalState;
use super::effects::{ForkChoice, SessionTarget};
use super::extension_ui::ExtensionUiControlState;
use super::subsession_modal::SubsessionsModalState;

/// Duration of the typing-activity idle guard armed when an approval modal
/// opens shortly after normal composer keystrokes.
pub const APPROVAL_IDLE_GUARD: Duration = Duration::from_secs(1);

/// Rows moved by PageUp and PageDown inside scrollable modals.
pub const MODAL_SCROLL_PAGE: usize = 10;
/// Maximum outer width in columns of centered modal dialogs.
pub(crate) const MAX_MODAL_WIDTH: usize = 80;
/// Horizontal columns reserved by a modal frame (borders and padding).
pub(crate) const MODAL_CHROME_WIDTH: usize = 4;

/// Outer width in columns of a centered modal for `viewport_width`.
///
/// Uses up to 80 columns, inset by two columns on each side when the terminal
/// allows it, with a floor of 20 columns and never wider than the viewport.
pub(crate) fn modal_outer_width(viewport_width: usize) -> usize {
    if viewport_width == 0 {
        return 0;
    }
    MAX_MODAL_WIDTH
        .min(viewport_width.saturating_sub(MODAL_CHROME_WIDTH).max(20))
        .min(viewport_width)
}

/// Inner content width in columns for a centered modal at `viewport_width`.
pub(crate) fn modal_content_width(viewport_width: usize) -> usize {
    modal_outer_width(viewport_width)
        .saturating_sub(MODAL_CHROME_WIDTH)
        .max(1)
}

/// Choice highlighted in an approval dialog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalChoice {
    /// Allow this single tool call.
    Approve,
    /// Allow this tool call and remember the decision.
    ApproveAlways,
    /// Deny the call.
    Deny,
}

impl ApprovalChoice {
    /// Next choice in display order, wrapping around.
    pub fn next(self) -> Self {
        match self {
            Self::Approve => Self::ApproveAlways,
            Self::ApproveAlways => Self::Deny,
            Self::Deny => Self::Approve,
        }
    }

    /// Previous choice in display order, wrapping around.
    pub fn prev(self) -> Self {
        match self {
            Self::Approve => Self::Deny,
            Self::ApproveAlways => Self::Approve,
            Self::Deny => Self::ApproveAlways,
        }
    }
}

/// Choice highlighted in the close-running-tab confirmation modal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseTabChoice {
    /// Cancel the active run, then close the tab and unsubscribe when idle.
    CancelRunAndClose,
    /// Close the tab immediately and leave the session running.
    LeaveRunning,
}

impl CloseTabChoice {
    /// Next choice in display order, wrapping around.
    pub fn next(self) -> Self {
        match self {
            Self::CancelRunAndClose => Self::LeaveRunning,
            Self::LeaveRunning => Self::CancelRunAndClose,
        }
    }

    /// Previous choice in display order, wrapping around.
    pub fn prev(self) -> Self {
        match self {
            Self::CancelRunAndClose => Self::LeaveRunning,
            Self::LeaveRunning => Self::CancelRunAndClose,
        }
    }
}

/// Active sub-dialog of the session picker.
#[derive(Debug, Clone)]
pub enum PickerMode {
    /// Browse and filter the session list.
    Browse,
    /// Edit the display name of one session.
    Rename {
        /// Session being renamed.
        session_id: String,
        /// Single-line name editor prefilled with the current name.
        name: Composer,
    },
    /// Ask before deleting one session.
    ConfirmDelete {
        /// Session that would be deleted.
        session_id: String,
    },
}

/// One modal dialog on the modal stack.
///
/// Fields are public so the renderer can read them directly; key and paste
/// handling live in `modal_keys.rs`.
#[derive(Debug, Clone)]
pub enum Modal {
    /// Tool-call approval prompt for a pending interaction.
    Approval {
        /// Pending interaction being resolved.
        interaction: PendingInteraction,
        /// Currently highlighted choice (used when `scope_options` is empty).
        selected: ApprovalChoice,
        /// Currently highlighted scope index when `scope_options` is non-empty.
        selected_scope: usize,
        /// Optional deny-with-feedback editor when active.
        feedback: Option<Composer>,
        /// Top visual line offset for scrolling long tool arguments.
        scroll: usize,
        /// Cached pretty-printed and wrapped argument lines keyed by wrap width.
        cached_args: Option<(usize, Vec<String>)>,
        /// Confirm keys are ignored until this instant when armed by recent typing.
        guard_until: Option<Instant>,
    },
    /// Free-form or structured question prompt for a pending user-input interaction.
    AskUser {
        /// Pending interaction being resolved; its prompt and optional
        /// selectable choices are in `InteractionKind::UserInput`.
        interaction: PendingInteraction,
        /// Multiline answer editor.
        composer: Composer,
        /// Highlighted choice when the interaction carries options; `None`
        /// means free-text editing.
        selected_option: Option<usize>,
        /// Selected option indices when `multi_select` is enabled.
        multi_selected: BTreeSet<usize>,
        /// Multi-step wizard state when `questions` is non-empty.
        wizard: Option<AskUserWizard>,
    },
    /// Session list with filter, resume, rename, delete, and new-session
    /// actions.
    SessionPicker {
        /// Entries loaded from `session/list`.
        entries: Vec<SessionListEntry>,
        /// True while the initial `session/list` request is in flight.
        loading: bool,
        /// Filter editor text; matches name, id, last user message, and model.
        filter: Composer,
        /// Index into the filtered, threaded entry list.
        selected: usize,
        /// Active sub-dialog.
        mode: PickerMode,
        /// Current session id, marked in the list and not resumed on Enter.
        current_session: Option<String>,
    },
    /// Model selector with a filter editor.
    ModelPicker {
        /// Available models.
        models: Vec<ModelSummary>,
        /// Index into the filtered model list.
        selected: usize,
        /// Filter editor text; matches id and provider substrings.
        filter: Composer,
        /// Current model id, marked in the list.
        current: Option<String>,
        /// Current provider id paired with `current`, when reported by the server.
        current_provider: Option<String>,
    },
    /// Thinking-level selector.
    ThinkingPicker {
        /// Current thinking level, marked in the list.
        current: Option<String>,
        /// Index into `options`.
        selected: usize,
        /// Host-supplied thinking level options.
        options: Vec<String>,
    },
    /// Theme selector with live preview and revert on cancel.
    ThemePicker {
        /// Selectable themes (server-advertised or built-in dark/light).
        themes: Vec<ThemeDescriptor>,
        /// Highlighted index in `themes`.
        selected: usize,
        /// Original theme name saved on open so `Esc` reverts.
        original_theme: Option<String>,
    },
    /// Permission-mode selector.
    PermissionModePicker {
        /// Selectable permission mode names.
        modes: Vec<String>,
        /// Optional UI descriptors keyed by mode id.
        descriptors: Vec<PermissionModeDescriptor>,
        /// Current mode, marked in the list.
        current: Option<String>,
        /// Index into `modes`.
        selected: usize,
        /// Pending confirmation index for a high-risk mode switch.
        confirming: Option<usize>,
    },
    /// Fork-point selector.
    ForkPicker {
        /// Choices including the trailing current-leaf entry.
        choices: Vec<ForkChoice>,
        /// Index into `choices`.
        selected: usize,
    },
    /// Session entry-tree picker for switching leaves and forking branches.
    TreePicker {
        /// Tree loaded from `session/tree`; `None` while loading.
        tree: Option<SessionTreeResult>,
        /// Index into the visible rows produced by `flatten_tree_filtered`.
        selected: usize,
        /// Ids of nodes whose children are hidden.
        collapsed: BTreeSet<String>,
        /// Active entry visibility filter mode.
        filter_mode: super::tree::TreeFilterMode,
        /// Incremental text filter applied to visible tree nodes.
        filter: Composer,
        /// Whether keystrokes are currently captured by the text filter.
        searching: bool,
        /// Load error shown in the dialog while leaving it open.
        error: Option<String>,
    },
    /// Scrollable information dialog used for help and usage reports.
    Info {
        /// Dialog title.
        title: String,
        /// Dialog body text.
        body: String,
        /// Top line offset.
        scroll: usize,
    },
    /// Confirmation shown when closing a tab with a running or compacting
    /// session.
    CloseTabConfirm {
        /// Currently highlighted close choice.
        selected: CloseTabChoice,
    },
    /// Generic subsession inspector modal backing
    /// `CommandActionKind::InspectSubsessions`.
    Subsessions(SubsessionsModalState),
    /// Generic shared board modal backing `CommandActionKind::InspectBoard`.
    Board(BoardModalState),
    /// Generic named artifact inspector modal backing
    /// `CommandActionKind::InspectArtifacts`.
    Artifacts(ArtifactModalState),
    /// Grouped read-only diagnostics center opened by `/diagnostics` or `/warnings`.
    Diagnostics(DiagnosticsModalState),
    /// Interactive custom UI document from an extension.
    ExtensionUi {
        /// Server-issued request identifier used to resolve the request.
        request_id: String,
        /// Session that owns the request; resolution effects carry this id.
        session_id: String,
        /// Extension that declared the document.
        extension: String,
        /// Extension generation that produced the request.
        generation: u64,
        /// Latest declarative document delivered by show or update.
        document: UiDocument,
        /// Interactive control state in document order.
        controls: Vec<ExtensionUiControlState>,
        /// Index into `controls` for the focused control (or `controls.len()`
        /// for the document action bar when `document.actions` is non-empty).
        focus: usize,
        /// Currently highlighted action button index in `document.actions`.
        selected_action: usize,
        /// Top content line offset.
        scroll: usize,
        /// Keep the focused control within the visible window on render.
        follow_focus: bool,
        /// True while a non-cancel resolve RPC is in flight.
        submitting: bool,
        /// Inline error from the latest failed submit attempt, if any.
        error: Option<String>,
    },
}

impl Modal {
    /// Whether this modal is a read-only inspection overlay that floats over
    /// the transcript in fullscreen mode while keeping the composer visible.
    pub(crate) fn is_floating_overlay(&self) -> bool {
        match self {
            Self::Info { .. }
            | Self::Artifacts(_)
            | Self::Board(_)
            | Self::Subsessions(_)
            | Self::Diagnostics(_) => true,
            Self::ExtensionUi { controls, .. } => controls.is_empty(),
            Self::Approval { .. }
            | Self::AskUser { .. }
            | Self::SessionPicker { .. }
            | Self::ModelPicker { .. }
            | Self::ThinkingPicker { .. }
            | Self::ThemePicker { .. }
            | Self::PermissionModePicker { .. }
            | Self::ForkPicker { .. }
            | Self::TreePicker { .. }
            | Self::CloseTabConfirm { .. } => false,
        }
    }

    /// Pending interaction carried by approval and user-input modals.
    pub fn interaction(&self) -> Option<&PendingInteraction> {
        match self {
            Self::Approval { interaction, .. } | Self::AskUser { interaction, .. } => {
                Some(interaction)
            }
            _ => None,
        }
    }

    /// Replace the pending interaction carried by approval and user-input
    /// modals, invalidating any cached approval formatting.
    pub(crate) fn replace_interaction(&mut self, next: PendingInteraction) {
        match self {
            Self::Approval {
                interaction,
                cached_args,
                ..
            } => {
                *interaction = next;
                *cached_args = None;
            }
            Self::AskUser { interaction, .. } => {
                *interaction = next;
            }
            _ => {}
        }
    }
}

/// True when `Always allow` should be offered and accepted for `interaction`.
pub(crate) fn allow_always_enabled(
    interaction: &PendingInteraction,
    approval_recorder: bool,
) -> bool {
    if !approval_recorder || super::subsessions::is_child_approval(interaction) {
        return false;
    }
    if interaction.scope_options.is_empty() {
        return true;
    }
    interaction.scope_options.iter().any(|scope| {
        matches!(
            scope,
            GrantScope::Persistent { .. } | GrantScope::RuleAmendment { .. }
        )
    })
}

/// Selectable [`GrantScope`] options filtered by host capability and child
/// session isolation.
pub(crate) fn effective_scope_options(
    interaction: &PendingInteraction,
    approval_recorder: bool,
) -> Vec<GrantScope> {
    if interaction.scope_options.is_empty() {
        return Vec::new();
    }
    let child = super::subsessions::is_child_approval(interaction);
    interaction
        .scope_options
        .iter()
        .filter(|scope| match scope {
            GrantScope::Once | GrantScope::Deny { .. } => true,
            GrantScope::Session { .. } => approval_recorder && !child,
            GrantScope::RuleAmendment { .. } | GrantScope::Persistent { .. } => {
                approval_recorder && !child
            }
        })
        .cloned()
        .collect()
}

/// Short human-readable label for a [`GrantScope`] button or summary.
pub(crate) fn format_grant_scope_label(scope: &GrantScope) -> String {
    match scope {
        GrantScope::Once => "Once".to_string(),
        GrantScope::Session { key } => format!("Session ({key})"),
        GrantScope::RuleAmendment { rule } => format!("Rule: {rule}"),
        GrantScope::Persistent { rule, destination } => {
            format!("Always ({destination}): {rule}")
        }
        GrantScope::Deny { rule: Some(rule) } => format!("Deny: {rule}"),
        GrantScope::Deny { rule: None } => "Deny".to_string(),
    }
}

/// Maximum pretty-printed JSON byte length formatted for an approval dialog.
const MAX_APPROVAL_ARGS_BYTES: usize = 64 * 1024;

/// `io::Write` sink that stops serialization immediately once `limit` bytes
/// have been accepted so oversized payloads never allocate an unbounded buffer.
struct BoundedStringWriter {
    buf: Vec<u8>,
    limit: usize,
    truncated: bool,
}

impl BoundedStringWriter {
    fn new(limit: usize) -> Self {
        Self {
            buf: Vec::new(),
            limit,
            truncated: false,
        }
    }

    fn finish(self) -> (String, bool) {
        let text = match String::from_utf8(self.buf) {
            Ok(s) => s,
            Err(err) => {
                let valid_up_to = err.utf8_error().valid_up_to();
                let mut bytes = err.into_bytes();
                bytes.truncate(valid_up_to);
                String::from_utf8(bytes).expect("truncated at valid UTF-8 boundary")
            }
        };
        (text, self.truncated)
    }
}

impl std::io::Write for BoundedStringWriter {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        if self.buf.len() >= self.limit {
            self.truncated = true;
            return Err(std::io::Error::other("approval arguments truncated"));
        }
        let remaining = self.limit - self.buf.len();
        if data.len() > remaining {
            self.buf.extend_from_slice(&data[..remaining]);
            self.truncated = true;
            return Err(std::io::Error::other("approval arguments truncated"));
        }
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Format tool approval arguments as bounded pretty-printed JSON wrapped to
/// `width` columns. Domain-specific argument shapes are supplied by host
/// [`crate::tool::ToolRenderer::render_approval_args`] implementations.
pub(crate) fn format_approval_arg_lines(
    interaction: &PendingInteraction,
    width: usize,
) -> Vec<String> {
    let InteractionKind::ToolApproval { arguments, .. } = &interaction.kind else {
        return Vec::new();
    };
    let wrap_width = width.max(1);
    let mut writer = BoundedStringWriter::new(MAX_APPROVAL_ARGS_BYTES);
    let result = serde_json::to_writer_pretty(&mut writer, arguments);
    let (pretty, truncated) = if result.is_err() && !writer.truncated {
        ("null".to_string(), false)
    } else {
        writer.finish()
    };
    let mut rows = Vec::new();
    for line in pretty.lines() {
        rows.extend(crate::width::wrap_text(
            &crate::width::sanitize_text(line),
            wrap_width,
        ));
    }
    if truncated {
        rows.push("... (arguments truncated)".to_string());
    }
    rows
}

/// Reuse cached wrapped approval argument lines when `width` matches.
pub(crate) fn cached_approval_arg_lines<'a>(
    interaction: &PendingInteraction,
    width: usize,
    cache: &'a mut Option<(usize, Vec<String>)>,
) -> &'a [String] {
    let wrap_width = width.max(1);
    let needs_rebuild = !matches!(cache, Some((cached_width, _)) if *cached_width == wrap_width);
    if needs_rebuild {
        *cache = Some((
            wrap_width,
            format_approval_arg_lines(interaction, wrap_width),
        ));
    }
    &cache.as_ref().expect("populated above").1
}

/// Build the modal shown for one pending interaction without arming the typing
/// idle guard.
pub fn modal_for_interaction(interaction: &PendingInteraction) -> Modal {
    modal_for_interaction_at(interaction, None, Instant::now())
}

/// Build the modal shown for one pending interaction at `now`, arming the
/// 1-second approval idle guard when a normal composer keystroke occurred
/// within [`APPROVAL_IDLE_GUARD`].
pub fn modal_for_interaction_at(
    interaction: &PendingInteraction,
    last_key_input_at: Option<Instant>,
    now: Instant,
) -> Modal {
    match &interaction.kind {
        InteractionKind::ToolApproval { .. } => {
            let guard_until = last_key_input_at
                .filter(|t| now.saturating_duration_since(*t) < APPROVAL_IDLE_GUARD)
                .map(|_| now + APPROVAL_IDLE_GUARD);
            Modal::Approval {
                interaction: interaction.clone(),
                selected: ApprovalChoice::Approve,
                selected_scope: 0,
                feedback: None,
                scroll: 0,
                cached_args: None,
                guard_until,
            }
        }
        InteractionKind::UserInput {
            options, questions, ..
        } => {
            let wizard = (!questions.is_empty()).then(|| AskUserWizard::from_questions(questions));
            Modal::AskUser {
                interaction: interaction.clone(),
                composer: Composer::new(),
                selected_option: (!options.is_empty() && wizard.is_none()).then_some(0),
                multi_selected: BTreeSet::new(),
                wizard,
            }
        }
    }
}

/// Stack of open modals; the last element is the topmost dialog.
#[derive(Debug, Clone, Default)]
pub struct ModalStack {
    modals: Vec<Modal>,
}

impl ModalStack {
    /// Create an empty modal stack.
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether any modal is open.
    pub fn is_empty(&self) -> bool {
        self.modals.is_empty()
    }

    /// Number of open modals.
    pub fn len(&self) -> usize {
        self.modals.len()
    }

    /// Push a modal on top of the stack.
    pub fn push(&mut self, modal: Modal) {
        self.modals.push(modal);
    }

    /// Pop the topmost modal.
    pub fn pop(&mut self) -> Option<Modal> {
        self.modals.pop()
    }

    /// Borrow the topmost modal.
    pub fn top(&self) -> Option<&Modal> {
        self.modals.last()
    }

    /// Mutably borrow the topmost modal.
    pub fn top_mut(&mut self) -> Option<&mut Modal> {
        self.modals.last_mut()
    }

    /// All modals from bottom to top.
    pub fn as_slice(&self) -> &[Modal] {
        &self.modals
    }

    /// Iterate from bottom to top.
    pub fn iter(&self) -> impl Iterator<Item = &Modal> {
        self.modals.iter()
    }

    /// Mutably iterate from bottom to top.
    pub fn iter_mut(&mut self) -> impl Iterator<Item = &mut Modal> {
        self.modals.iter_mut()
    }

    /// Remove all modals.
    pub fn clear(&mut self) {
        self.modals.clear();
    }

    /// Keep only modals for which `keep` returns true.
    pub fn retain(&mut self, keep: impl FnMut(&Modal) -> bool) {
        self.modals.retain(keep);
    }

    /// Whether a modal is open for the given interaction id.
    pub fn has_interaction(&self, interaction_id: &str) -> bool {
        self.modals
            .iter()
            .any(|modal| modal.interaction().is_some_and(|i| i.id == interaction_id))
    }

    /// Remove any modal bound to the given interaction id.
    pub fn remove_interaction(&mut self, interaction_id: &str) {
        self.modals.retain(|modal| {
            modal
                .interaction()
                .is_none_or(|interaction| interaction.id != interaction_id)
        });
    }

    /// Active interaction id on the modal stack (topmost first).
    pub(crate) fn active_interaction_id(&self) -> Option<&str> {
        self.modals.iter().rev().find_map(|modal| {
            modal
                .interaction()
                .map(|interaction| interaction.id.as_str())
        })
    }

    /// Mutably borrow the modal bound to the given interaction id.
    pub(crate) fn interaction_modal_mut(&mut self, interaction_id: &str) -> Option<&mut Modal> {
        self.modals.iter_mut().find(|modal| {
            modal
                .interaction()
                .is_some_and(|interaction| interaction.id == interaction_id)
        })
    }

    /// Whether an extension UI modal is open for the given request id.
    pub fn has_extension_ui(&self, request_id: &str) -> bool {
        self.modals.iter().any(|modal| {
            matches!(
                modal,
                Modal::ExtensionUi { request_id: id, .. } if id == request_id
            )
        })
    }

    /// Mutably borrow the extension UI modal for the given request id.
    pub(crate) fn extension_ui_mut(&mut self, request_id: &str) -> Option<&mut Modal> {
        self.modals.iter_mut().find(|modal| {
            matches!(
                modal,
                Modal::ExtensionUi { request_id: id, .. } if id == request_id
            )
        })
    }

    /// Remove any modal bound to the given extension UI request id.
    pub fn remove_extension_ui(&mut self, request_id: &str) {
        self.modals.retain(|modal| {
            !matches!(
                modal,
                Modal::ExtensionUi { request_id: id, .. } if id == request_id
            )
        });
    }
}

/// Filter session entries by case-insensitive name, id, last user message,
/// or model substring.
pub fn filter_sessions(entries: &[SessionListEntry], query: &str) -> Vec<SessionListEntry> {
    let needle = query.to_lowercase();
    if needle.is_empty() {
        return entries.to_vec();
    }
    entries
        .iter()
        .filter(|entry| {
            entry.session_id.to_lowercase().contains(&needle)
                || entry
                    .name
                    .as_deref()
                    .is_some_and(|name| name.to_lowercase().contains(&needle))
                || entry
                    .last_user_message
                    .as_deref()
                    .is_some_and(|msg| msg.to_lowercase().contains(&needle))
                || entry
                    .model
                    .as_deref()
                    .is_some_and(|model| model.to_lowercase().contains(&needle))
        })
        .cloned()
        .collect()
}

/// Order session entries into parent/child threads using `relationship.parent_session_id`.
///
/// Returns `(entry, depth)` pairs in deterministic DFS pre-order preserving
/// input order among siblings. Entries whose parent is absent from `entries`
/// become roots, and cycles are broken by visiting each entry once.
pub(crate) fn threaded_sessions(entries: &[SessionListEntry]) -> Vec<(SessionListEntry, usize)> {
    use std::collections::HashMap;

    let mut index_by_id: HashMap<&str, usize> = HashMap::new();
    for (index, entry) in entries.iter().enumerate() {
        index_by_id
            .entry(entry.session_id.as_str())
            .or_insert(index);
    }
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); entries.len()];
    let mut roots = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        let parent = entry
            .relationship
            .as_ref()
            .and_then(|rel| rel.parent_session_id.as_deref())
            .and_then(|parent_id| index_by_id.get(parent_id).copied());
        match parent {
            Some(parent_index) if parent_index != index => children[parent_index].push(index),
            _ => roots.push(index),
        }
    }
    let mut ordered = Vec::with_capacity(entries.len());
    let mut visited = vec![false; entries.len()];
    let mut stack: Vec<(usize, usize)> = roots.into_iter().rev().map(|idx| (idx, 0)).collect();
    let mut next_unvisited = 0;
    if stack.is_empty() && !entries.is_empty() {
        stack.push((0, 0));
    }
    while let Some((index, depth)) = stack.pop() {
        if visited[index] {
            continue;
        }
        visited[index] = true;
        ordered.push((entries[index].clone(), depth));
        for child in children[index].iter().copied().rev() {
            if !visited[child] {
                stack.push((child, depth + 1));
            }
        }
        while next_unvisited < entries.len() && visited[next_unvisited] {
            next_unvisited += 1;
        }
        if stack.is_empty() && next_unvisited < entries.len() {
            stack.push((next_unvisited, 0));
        }
    }
    ordered
}

/// Filter models by case-insensitive id or provider substring.
pub fn filter_models(models: &[ModelSummary], query: &str) -> Vec<ModelSummary> {
    let needle = query.to_lowercase();
    if needle.is_empty() {
        return models.to_vec();
    }
    models
        .iter()
        .filter(|model| {
            model.id.to_lowercase().contains(&needle)
                || model.provider.to_lowercase().contains(&needle)
        })
        .cloned()
        .collect()
}

/// Returns true when `model` matches the active `(current, current_provider)`.
/// When `current_provider` is present, both id and provider must match so
/// identical model ids from different providers never collide.
pub fn model_matches_current(
    model: &ModelSummary,
    current: Option<&str>,
    current_provider: Option<&str>,
) -> bool {
    current == Some(model.id.as_str())
        && match current_provider {
            Some(provider) => model.provider == provider,
            None => true,
        }
}

/// Session target for the session picker's new-session shortcut.
pub(crate) fn new_session_target() -> SessionTarget {
    SessionTarget::New { model: None }
}
