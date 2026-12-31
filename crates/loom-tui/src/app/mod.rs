//! Application state layer for the terminal UI.
//!
//! This module owns all synchronous UI state and pure state transitions:
//! [`AppState`], modal dialogs, slash-command dispatch, session-event
//! reduction, and RPC outcome handling. It performs no terminal I/O; the
//! async runner feeds [`TermInput`](crate::input::TermInput),
//! [`ClientEvent`](loom_app_client::ClientEvent), and [`RpcOutcome`] values in
//! and executes the returned [`Effect`] values.
//!
//! # Runner contract
//!
//! | Effect | Client calls | Outcome |
//! | --- | --- | --- |
//! | `OpenSession` | `session/create` or `session/subscribe`, then advertised `command/list` and `model/list` (optional calls degrade to empty lists) | `RpcOutcome::Opened` |
//! | `OpenSessionInNewTab` | shell-owned: open or focus a tab on the owning connection | none |
//! | `CloseTab` | shell-owned: close the owning tab after confirmation | none |
//! | `ReloadTranscript` | `session/load` for the current session | `RpcOutcome::Reloaded` |
//! | `ResyncTranscript` | `session/load` for the current session after a sequence gap or epoch change | `RpcOutcome::Resynced` |
//! | `RefreshSnapshot` | `session/load` for the current session | `RpcOutcome::Refreshed` |
//! | `RefreshCommands` | `command/list` for the current session | `RpcOutcome::Commands` |
//! | `LoadHistory` | `session/history` for the current session before `before_entry_id` | `RpcOutcome::History` |
//! | `LoadSubagentHistory` | `session/history` for the related child session with a bounded limit | `RpcOutcome::ChildSessionHistory` |
//! | `Prompt` | `session/prompt` | `RpcOutcome::Prompt` |
//! | `Cancel` / `Compact` | `session/cancel` / `session/compact` | `RpcOutcome::Mutation` |
//! | `SetModel` / `SetThinking` / `Rename` | matching `session/*` mutation | `RpcOutcome::Mutation` |
//! | `SetPermissionMode` | `session/set_permission_mode` | `RpcOutcome::PermissionModeSet` |
//! | `Fork` | `session/fork` | `RpcOutcome::Fork` |
//! | `LoadTree` | `session/tree` | `RpcOutcome::Tree` |
//! | `SwitchLeaf` | `session/switch_leaf` | `RpcOutcome::SwitchLeaf` |
//! | `DeleteSession` | `session/delete` | `RpcOutcome::Deleted` |
//! | `LoadSessions` | `session/list` | `RpcOutcome::Sessions` |
//! | `LoadModels` | `model/list` | `RpcOutcome::Models` |
//! | `ResolveInteraction` | `interaction/resolve` | `RpcOutcome::Resolved` |
//! | `ExtensionUiResolve` | `extension/ui/resolve` with the explicit owning session id | `RpcOutcome::ExtensionUiResolved` |
//! | `RunCommand` | `command/run` | `RpcOutcome::CommandRun` |
//! | `ListExtensions` / `ReloadExtensions` | `extension/list` / `extension/reload` | `RpcOutcome::Extensions` / `RpcOutcome::ExtensionsReloaded` |
//! | `ReloadResources` | `resource/reload` | `RpcOutcome::ResourcesReloaded` |
//! | `ContinueSession` | `session/continue` | `RpcOutcome::Continued` |
//! | `AttachFile` | read file, infer mime, `upload_attachment` | `RpcOutcome::Attachment` |
//! | `FileSearch` / `FileSearchCancel` | `files/search` / `files/search/cancel` spawned concurrently | `RpcOutcome::FileSearch` / `RpcOutcome::FileSearchCancelled` |
//! | `OpenExternalEditor` | restore terminal, run external editor, re-enter, apply result | none |
//! | `Suspend` / `Quit` | terminal lifecycle owned by the runner | none |
//!
//! Scheduling: `Cancel`, `CancelSession`, `ResolveInteraction`, and
//! `ExtensionUiResolve` must never wait behind another request, because a
//! pending request (for example `command/run` awaiting an extension UI
//! answer) may be blocked on them. Other app-server effects of one state run
//! one at a time in emission order, so their outcomes keep that order; only
//! the control outcomes above may interleave out of order, and their handlers
//! touch only still-pending state or report errors. A request queued before a
//! session switch can still complete after it, so session-scoped outcomes
//! (`CommandRun`, `Commands`, `History`, `Tree`, `SwitchLeaf`, and snapshot
//! loads) identify their session and [`AppState::apply_rpc`] drops them once
//! that session is no longer current. Every effect yields exactly one outcome
//! of its own variant, including when its connection is gone (see
//! `failure_outcome`), so per-effect bookkeeping such as pending session
//! switches, resync coalescing, and history loading is always released.

mod agent_strip;
mod artifact_modal;
mod ask_user;
mod board_modal;
mod commands;
mod diagnostics;
mod diagnostics_modal;
mod dispatch;
mod effect_domains;
mod effects;
mod extension_ui;
mod extension_ui_keys;
mod help;
mod history_search;
mod input_helpers;
mod interactions;
mod metrics;
mod modal_keys;
mod modals;
mod mouse;
mod pager;
pub(crate) mod permission_modes;
mod picker_keys;
mod picker_sync;
mod preferences;
mod queued_inputs;
mod rpc_outcome;
mod search;
mod selection;
mod settings_modal;
mod shell;
mod side_panel;
mod state;
mod subsession_modal;
mod subsessions;
mod sync;
mod task_modal;
mod theme_picker;
mod tree;
mod ui_descriptors;
mod update;

pub use agent_strip::{AGENT_STRIP_MAX_VISIBLE_ROWS, AgentStripEntry, AgentStripState};
pub use artifact_modal::{ARTIFACT_PREVIEW_BYTES, ArtifactModalState};
pub use ask_user::{AskUserStepState, AskUserWizard};
pub use board_modal::{
    BoardModalMode, BoardModalState, DEFAULT_BOARD_MEMBER_ID, DEFAULT_BOARD_READ_LIMIT,
};
pub use diagnostics_modal::{ClientDiagnostic, DIAGNOSTIC_GROUPS, DiagnosticsModalState};
pub use effects::{
    Activity, AttachmentChip, ClassifiedEffect, Effect, ForkChoice, LocalEffect, OpenedSession,
    RpcEffect, RpcOutcome, RunnerEffect, SessionTarget,
};
pub use extension_ui::{
    ExtensionUiControlState, controls_from_document, extension_ui_prompt, extension_ui_values,
};
pub use history_search::{HistorySearchState, PromptHistoryStore};
pub use modals::{
    APPROVAL_IDLE_GUARD, ApprovalChoice, CloseTabChoice, MODAL_SCROLL_PAGE, Modal, ModalStack,
    PickerMode, filter_models, filter_sessions, modal_for_interaction, modal_for_interaction_at,
    model_matches_current,
};
pub(crate) use modals::{
    allow_always_enabled, effective_scope_options, format_approval_arg_lines,
    format_grant_scope_label, modal_outer_width, threaded_sessions,
};
pub use preferences::{
    UiPreferences, UiPreferencesStore, VALID_MERMAID_MODES, VALID_TREE_DEFAULT_FILTERS,
};
pub use settings_modal::{
    SettingChange, SettingId, SettingsItem, SettingsModalState, SettingsSection,
    format_setting_value,
};
pub(crate) use shell::TabBarHitMap;
pub use shell::{TabBarState, TabSummary};
pub use side_panel::{SUBAGENT_HISTORY_LIMIT, SidePanelStatus, SubagentSidePanel};
pub use state::{
    AppState, COMPOSER_CHROME_WIDTH, DEFAULT_VIEWPORT_HEIGHT, DEFAULT_VIEWPORT_WIDTH,
    QUIT_ARM_TIMEOUT,
};
pub use subsession_modal::{
    ProfileAction, SubsessionListItem, SubsessionsModalMode, SubsessionsModalState,
};
pub use subsessions::is_child_approval;
pub use task_modal::{
    InspectorTab, TasksTabState, sort_tasks, task_can_send_input, task_can_stop, task_is_running,
    upsert_task,
};
pub use tree::TreeFilterMode;
pub(crate) use tree::{TreeRow, flatten_tree_filtered};
