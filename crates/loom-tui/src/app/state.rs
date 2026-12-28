//! Application state shared by the TUI renderer and the event loop.

use std::collections::{BTreeMap, HashSet, VecDeque};

use loom_app_client::{
    ActiveBackgroundWork, ActiveTurn, CommandInfo, ContextUsage, ExtensionStateSnapshot,
    ExtensionStateStatus, ModelSummary, PendingInteraction, PendingInteractions,
    ServerCapabilities, SessionCursor, SessionInfo, SessionStatus, SessionUsageSummary, Snapshot,
    SubsessionDescriptor, TaskDescriptor, ThemeDescriptor, UiDescriptor, UiRenderDescriptor,
    UiRenderKind,
};
use loom_app_client::{ContentBlock, Message, Role};

use crate::editor::Composer;
use crate::file_search::{FileSearchState, detect_file_token};
use crate::keymap::KeyMap;
use crate::mentions::TriggerState;
use crate::mouse::MouseSettings;
use crate::notify::{
    AppNotification, FocusState, NotificationContext, NotificationPolicy, NotificationSettings,
    NotificationTrigger,
};
use crate::search::TranscriptSearch;
use crate::selection::{SelectModeState, SelectionViewport, TranscriptSelection};
use ratatui::layout::Rect;

use crate::slash::{SlashCommand, SlashPalette, builtin_commands, merge_commands};
use crate::term::TerminalMode;
use crate::tool::ToolRendererRegistry;
use crate::transcript::{RenderOptions, Transcript, TranscriptItemRendererRegistry, TranscriptRow};
use crate::vim::{VimSettings, VimState};
use crate::width::{sanitize_text, truncate_with_ellipsis};

use super::effects::{Activity, AttachmentChip, Effect, ForkChoice};
use super::extension_ui::PendingExtensionUi;
use super::modals::{ModalStack, modal_for_interaction_at};
use super::search::SearchResume;
use super::selection::ClickState;
use super::shell::TabBarState;
use super::side_panel::SubagentSidePanel;
use super::ui_descriptors::{normalize_ui_descriptors, normalize_ui_render_descriptors};

/// Default terminal width before the first resize event.
pub const DEFAULT_VIEWPORT_WIDTH: usize = 80;
/// Default terminal height before the first resize event.
pub const DEFAULT_VIEWPORT_HEIGHT: usize = 24;
/// Maximum interval between consecutive `Ctrl+C` presses on an idle, empty
/// composer that still confirms quitting.
pub const QUIT_ARM_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);
/// Transient status hint displayed while `Ctrl+C` quit confirmation is armed.
pub(crate) const QUIT_ARM_HINT: &str = "press Ctrl+C again within 2s to quit";
/// Horizontal columns reserved by the composer frame (borders and padding).
pub const COMPOSER_CHROME_WIDTH: usize = 4;
/// Maximum display width of a fork-choice label.
const FORK_LABEL_WIDTH: usize = 60;

/// Composer draft captured when a prompt RPC is dispatched so a failure can
/// restore text, mention/paste atoms, and attachments without clobbering a
/// newer draft or another session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingPromptDraft {
    pub(crate) atoms: Vec<crate::editor::Atom>,
    pub(crate) attachments: Vec<AttachmentChip>,
}

/// FIFO correlation entry for an in-flight prompt RPC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingPrompt {
    pub(crate) session_id: String,
    pub(crate) draft: Option<PendingPromptDraft>,
}

/// Complete synchronous state of the terminal application.
///
/// Rendering reads the public fields directly; input, session events, and RPC
/// outcomes are applied through the methods in `update.rs`, which return
/// [`super::Effect`] values for the async runner to execute.
#[derive(Debug)]
pub struct AppState {
    /// Current session id.
    pub session_id: String,
    /// Session metadata reported in snapshots and `state_changed` events.
    pub info: SessionInfo,
    /// Aggregate token usage and cost from the latest snapshot.
    pub usage: Option<SessionUsageSummary>,
    /// Latest context-window usage.
    pub context: Option<ContextUsage>,
    /// Latest replayable extension state entries, sorted by `(extension, key)`.
    pub extension_states: Vec<ExtensionStateSnapshot>,
    /// Declarative UI descriptors keyed by `(extension, id)`.
    pub ui_descriptors: BTreeMap<(String, String), UiDescriptor>,
    /// Render descriptors keyed by `(extension, kind, custom_type)`.
    pub ui_render_descriptors: BTreeMap<(String, UiRenderKind, String), UiRenderDescriptor>,
    /// Available UI themes advertised by the session host.
    pub themes: Vec<ThemeDescriptor>,
    /// Optional configured theme name matched case-insensitively against [`Self::themes`].
    pub theme_name: Option<String>,
    /// Optional workspace root shown in the header.
    pub workspace: Option<String>,
    /// Scrollable transcript document.
    pub transcript: Transcript,
    /// Optional read-only related child-session side panel (per tab).
    pub side_panel: Option<SubagentSidePanel>,
    /// Prompt input editor with history.
    pub composer: Composer,
    /// Slash-command completion palette.
    pub palette: SlashPalette,
    /// `@` workspace file-search popup state.
    pub file_search: FileSearchState,
    /// Host-supplied trigger completion cache merged into the `@` popup.
    pub triggers: TriggerState,
    /// Async argument completion popup state for `/<command> <prefix>`.
    pub command_completion: crate::command_complete::CommandCompletionState,
    /// Authoritative count of active UI prompts waiting for user input.
    pub pending_ui_prompt_count: usize,
    /// Authoritative unconsumed steer and follow-up inputs queued for this session.
    pub queued_inputs: Vec<loom_app_client::QueuedInputItem>,
    /// Session lifecycle status mirrored from snapshots and subsession events.
    pub status: SessionStatus,
    /// Optional reason describing why the session is paused.
    pub pause_reason: Option<String>,
    /// True when the snapshot indicates the session can be explicitly
    /// continued via `session/continue`.
    pub resumable: bool,
    /// Subsession descriptor when this tab views a child session.
    pub subsession: Option<SubsessionDescriptor>,
    /// Live or tracked child subsessions owned by this session.
    pub subsessions: Vec<SubsessionDescriptor>,
    /// Detached background tasks sorted with running tasks first.
    pub tasks: Vec<TaskDescriptor>,
    /// Finished child session ids hidden from the bottom agent strip.
    pub dismissed_subsessions: HashSet<String>,
    /// When true, prompt submission is disabled while scrolling, search,
    /// selection/copy, and tab switching stay enabled.
    pub read_only: bool,
    /// Non-blocking pending approvals belonging to child/background sessions.
    pub child_pending_approvals: BTreeMap<String, PendingInteraction>,
    /// Interactive focus and selection state for the bottom vertical agent strip.
    pub agent_strip: super::agent_strip::AgentStripState,
    /// Fullscreen transcript search state.
    pub search: TranscriptSearch,
    /// Incremental reverse prompt-history search state (`Ctrl+R`).
    pub history_search: super::history_search::HistorySearchState,
    /// Host-registered composer input prefixes routed to server commands.
    pub input_prefixes: Vec<crate::input_prefix::InputPrefixSpec>,
    /// Fullscreen application-owned transcript selection.
    pub selection: TranscriptSelection,
    /// Fullscreen keyboard select-mode cursor and anchor.
    pub select_mode: SelectModeState,
    /// Resolved mouse reporting and copy-on-select settings.
    pub mouse_settings: MouseSettings,
    /// Cursor for the next older persisted history page, or `None` when no
    /// older history exists.
    pub history_cursor: Option<String>,
    /// Whether an older history page is currently loading.
    pub history_loading: bool,
    pub(crate) search_resume: Option<SearchResume>,
    /// Open modal dialogs; the last entry is the topmost.
    pub modals: ModalStack,
    /// Pending tool approvals and user-input questions.
    pub pending: PendingInteractions,
    /// FIFO queue of pending interactions waiting behind the active modal.
    pub interaction_queue: VecDeque<PendingInteraction>,
    /// Pending extension custom UI requests keyed by request id.
    pub(crate) pending_extension_ui: BTreeMap<String, PendingExtensionUi>,
    /// Models available from `model/list`.
    pub models: Vec<ModelSummary>,
    /// Slash commands: local UI commands merged with server commands.
    pub commands: Vec<SlashCommand>,
    /// Commands supplied by the server through `command/list`.
    pub(super) server_commands: Vec<SlashCommand>,
    /// Negotiated server capabilities; optional methods are called only when
    /// advertised in `capabilities.methods`.
    pub capabilities: ServerCapabilities,
    /// Context-aware keymap used for key dispatch; starts from the defaults.
    pub keymap: KeyMap,
    /// Composer-local Vim modal state; disabled by default.
    pub vim: VimState,
    /// Committed attachment chips for the next prompt.
    pub attachments: Vec<AttachmentChip>,
    /// Pending prompt correlation entries keyed by monotonic `prompt_id`.
    pub(crate) pending_prompts: BTreeMap<u64, PendingPrompt>,
    /// Next monotonic id assigned to outgoing prompt RPCs.
    pub(crate) next_prompt_id: u64,
    /// Next monotonic id assigned to side-panel history loads.
    pub(crate) next_side_panel_load_id: u64,
    /// Spinner and status activity.
    pub activity: Activity,
    /// Whether the session status is running.
    pub running: bool,
    /// Active turn reported by the snapshot or `turn_start`.
    pub active_turn: Option<ActiveTurn>,
    /// Active detached background work counts reported by snapshots.
    pub active_work: Option<ActiveBackgroundWork>,
    /// Tool-output and thinking visibility options.
    pub options: RenderOptions,
    /// Last observed resource diagnostics used to deduplicate repeated
    /// `command/list` refreshes.
    pub(crate) seen_diagnostics: Vec<loom_app_client::ResourceDiagnosticInfo>,
    /// Tick counter incremented by the animation timer.
    pub spinner_tick: u64,
    /// Quit requested; the runner should exit.
    pub quit: bool,
    /// First Ctrl+C observed on an empty composer.
    pub quit_armed: bool,
    /// Timestamp when [`Self::quit_armed`] was set, used to enforce
    /// [`QUIT_ARM_TIMEOUT`].
    pub quit_armed_at: Option<std::time::Instant>,
    /// Persistent flag set while the tab's connection is lost and reconnecting.
    pub connection_lost: bool,
    /// Number of consecutive reconnect attempts for the current outage.
    pub reconnect_attempt: u32,
    /// Latest failure reason reported for the active reconnect cycle.
    pub reconnect_detail: Option<String>,
    /// Persistent error or reconnect alert (cleared on resolution, new turn, or Esc).
    pub persistent_alert: Option<String>,
    /// Transient status-line hint (quit prompt, copy/vim/toggle feedback; cleared on next key).
    pub status_hint: Option<String>,
    /// Deduplicated diagnostics shown by `/diagnostics` and footer warning badge.
    pub diagnostics: BTreeMap<String, super::diagnostics_modal::ClientDiagnostic>,
    /// Insertion timestamps for `UiSlot::Toast` descriptors used for TTL expiry.
    pub(crate) toast_inserted_at: BTreeMap<(String, String), std::time::Instant>,
    /// Fork points derived from snapshot user messages.
    pub fork_choices: Vec<ForkChoice>,
    /// Viewport width in columns.
    pub viewport_width: usize,
    /// Viewport height in rows.
    pub viewport_height: usize,
    /// Active terminal display mode.
    pub terminal_mode: TerminalMode,
    /// Whether the footer renders the default session id/name prefix.
    pub show_session_id: bool,
    /// Optional host-supplied empty-state welcome view and subtle brand label.
    pub welcome: Option<crate::welcome::WelcomeSpec>,
    /// Optional dynamic builder refreshing [`Self::welcome`] when session info updates.
    pub(crate) welcome_builder: Option<crate::run::WelcomeBuilder>,
    /// Whether the active terminal supports inline raster graphics in fullscreen.
    pub(crate) use_welcome_image: bool,
    /// Last composed absolute placement `(x, y, cols, rows)` for the welcome PNG.
    pub(crate) welcome_image_placement: Option<(u16, u16, u16, u16)>,
    /// Last observed terminal focus state from focus reporting events.
    pub focus: FocusState,
    /// Notification settings used by the trigger/dedupe policy.
    pub notification_settings: NotificationSettings,
    pub(crate) notification_policy: NotificationPolicy,
    pub(crate) notification_queue: VecDeque<AppNotification>,
    /// Monotonic agent run counter used for per-run notification dedupe.
    pub(crate) agent_run: u64,
    /// Last contiguous event cursor for the current session log epoch.
    pub(crate) cursor: Option<SessionCursor>,
    /// Set when a seq gap or epoch change triggers a resync reload.
    pub(crate) pending_resync: bool,
    /// Visible transcript rows recorded by the last fullscreen scene.
    pub(crate) transcript_view: SelectionViewport,
    /// Rendered side panel area recorded by the last scene, cleared when hidden.
    pub(crate) side_panel_view: Option<Rect>,
    /// Timestamp of the last normal composer keystroke, used to arm the
    /// approval modal typing idle guard.
    pub last_key_input_at: Option<std::time::Instant>,
    /// Unsubmitted `AskUser` draft text preserved when a prompt is cancelled or
    /// interrupted, keyed by interaction id.
    pub ask_user_drafts: BTreeMap<String, String>,
    /// Last left-button click used for double/triple-click detection.
    pub(crate) last_click: Option<ClickState>,
    /// Whether this tab is in the background.
    pub(crate) background: bool,
    /// Tab bar summary attached by the shell runner when more than one tab
    /// exists; `None` keeps the single-tab layout unchanged.
    pub(crate) tab_bar: Option<TabBarState>,
    /// Last rendered tab-bar hit rect and clickable tab column spans.
    pub(crate) tab_bar_view: Option<super::shell::TabBarHitMap>,
}

impl AppState {
    /// Build initial state from a session snapshot without requiring a
    /// workspace label.
    ///
    /// Commands start as the local UI list and models start empty; server
    /// commands and models arrive through [`AppState::set_commands`],
    /// [`AppState::set_models`], or [`super::RpcOutcome::Opened`]. Pending
    /// interactions from the snapshot open their modals immediately. Use
    /// [`AppState::with_workspace`] or [`AppState::set_workspace`] to attach a
    /// workspace label when the host has one.
    pub fn from_snapshot(snapshot: &Snapshot) -> Self {
        Self::from_snapshot_with_renderers(
            snapshot,
            ToolRendererRegistry::new(),
            TranscriptItemRendererRegistry::new(),
        )
    }

    /// Build initial state with host tool and transcript item renderers
    /// installed before the snapshot transcript is constructed.
    pub fn from_snapshot_with_renderers(
        snapshot: &Snapshot,
        tool_renderers: ToolRendererRegistry,
        item_renderers: TranscriptItemRendererRegistry,
    ) -> Self {
        let commands = builtin_commands();
        let mut palette = SlashPalette::new();
        palette.set_commands(commands.clone());
        let running = snapshot.status == SessionStatus::Running;
        let ui_descriptors = normalize_ui_descriptors(&snapshot.ui_descriptors);
        let ui_render_descriptors =
            normalize_ui_render_descriptors(&snapshot.ui_render_descriptors);
        let mut transcript = Transcript::from_snapshot_with_renderers(
            snapshot,
            item_renderers,
            ui_render_descriptors.clone(),
        )
        .with_tool_renderers(tool_renderers);
        transcript.set_reveal_mode(crate::transcript::StreamingRevealMode::Smooth);
        let fork_choices = fork_choices_from_snapshot(snapshot, transcript.item_renderers());
        let read_only = super::subsessions::compute_read_only(
            snapshot.status,
            snapshot.subsession.as_ref(),
            false,
        );
        let mut state = Self {
            session_id: snapshot.session_id.clone(),
            info: snapshot.info.clone(),
            usage: snapshot.usage.clone(),
            context: snapshot.info.context.clone(),
            extension_states: normalize_extension_states(&snapshot.extension_states),
            ui_descriptors,
            ui_render_descriptors,
            themes: snapshot.themes.clone(),
            theme_name: None,
            workspace: None,
            transcript,
            side_panel: None,
            composer: Composer::new(),
            palette,
            file_search: FileSearchState::new(),
            triggers: TriggerState::new(),
            command_completion: crate::command_complete::CommandCompletionState::new(),
            pending_ui_prompt_count: snapshot.pending_ui_prompt_count,
            queued_inputs: snapshot.queued_inputs.clone(),
            status: snapshot.status,
            pause_reason: snapshot.pause_reason.clone(),
            resumable: snapshot.resumable,
            subsession: snapshot.subsession.clone(),
            subsessions: snapshot.subsessions.clone(),
            tasks: {
                let mut tasks = snapshot.tasks.clone();
                super::task_modal::sort_tasks(&mut tasks);
                tasks
            },
            dismissed_subsessions: HashSet::new(),
            read_only,
            child_pending_approvals: BTreeMap::new(),
            agent_strip: super::agent_strip::AgentStripState::default(),
            search: TranscriptSearch::new(),
            history_search: super::history_search::HistorySearchState::new(),
            input_prefixes: Vec::new(),
            selection: TranscriptSelection::new(),
            select_mode: SelectModeState::default(),
            mouse_settings: MouseSettings::default(),
            show_session_id: true,
            welcome: None,
            welcome_builder: None,
            use_welcome_image: false,
            welcome_image_placement: None,
            history_cursor: snapshot.history_cursor.clone(),
            history_loading: false,
            search_resume: None,
            modals: ModalStack::new(),
            pending: PendingInteractions::from_snapshot(snapshot),
            interaction_queue: VecDeque::new(),
            pending_extension_ui: BTreeMap::new(),
            models: Vec::new(),
            commands,
            server_commands: Vec::new(),
            capabilities: ServerCapabilities::default(),
            keymap: KeyMap::default_keymap(),
            vim: VimState::default(),
            attachments: Vec::new(),
            pending_prompts: BTreeMap::new(),
            next_prompt_id: 1,
            next_side_panel_load_id: 1,
            activity: if running {
                Activity::Working
            } else {
                Activity::Idle
            },
            running,
            active_turn: snapshot.active_turn.clone(),
            active_work: snapshot.active_work,
            options: RenderOptions::default(),
            seen_diagnostics: Vec::new(),
            spinner_tick: 0,
            quit: false,
            quit_armed: false,
            quit_armed_at: None,
            connection_lost: false,
            reconnect_attempt: 0,
            reconnect_detail: None,
            persistent_alert: None,
            status_hint: None,
            diagnostics: BTreeMap::new(),
            toast_inserted_at: BTreeMap::new(),
            fork_choices,
            viewport_width: DEFAULT_VIEWPORT_WIDTH,
            viewport_height: DEFAULT_VIEWPORT_HEIGHT,
            terminal_mode: TerminalMode::Fullscreen,
            focus: FocusState::Unknown,
            notification_settings: NotificationSettings::default(),
            notification_policy: NotificationPolicy::default(),
            notification_queue: VecDeque::new(),
            agent_run: 0,
            cursor: Some(SessionCursor::from_snapshot(snapshot)),
            pending_resync: false,
            transcript_view: SelectionViewport::default(),
            side_panel_view: None,
            last_key_input_at: None,
            ask_user_drafts: BTreeMap::new(),
            last_click: None,
            background: false,
            tab_bar: None,
            tab_bar_view: None,
        };
        state.seed_child_approvals_from_snapshot(&snapshot.pending_interactions);
        state.sync_protocol_diagnostics(&snapshot.diagnostics);
        state.sync_toast_timestamps(&BTreeMap::new(), std::time::Instant::now());
        for pending in &snapshot.pending_extension_ui {
            let _ = state.apply_extension_ui_show(pending.clone());
        }
        state
    }

    /// True when the server reports one or more active UI prompts waiting for user input.
    pub fn is_waiting_for_input(&self) -> bool {
        self.pending_ui_prompt_count > 0
    }

    /// Replace negotiated server capabilities.
    pub fn set_capabilities(&mut self, capabilities: ServerCapabilities) {
        self.capabilities = capabilities;
    }

    /// Current durable event cursor and snapshot metadata, if initialized.
    pub fn cursor(&self) -> Option<&SessionCursor> {
        self.cursor.as_ref()
    }

    /// Whether the server advertised support for `method`.
    pub fn method_supported(&self, method: &str) -> bool {
        self.capabilities.supports_method(method)
    }

    /// Whether the server advertised support for mid-turn steering.
    pub(crate) fn supports_steering(&self) -> bool {
        self.capabilities
            .steering
            .iter()
            .any(|entry| entry == "steer")
    }

    /// Resolve the wire streaming behavior for a prompt submission.
    ///
    /// Falls back to `FollowUp` when the server does not advertise steering.
    pub(crate) fn streaming_behavior(
        &self,
        follow_up: bool,
        running: bool,
    ) -> loom_app_client::StreamingBehavior {
        if !follow_up && running && self.supports_steering() {
            loom_app_client::StreamingBehavior::Steer
        } else {
            loom_app_client::StreamingBehavior::FollowUp
        }
    }

    /// Allocate a non-zero monotonic correlation id for a prompt RPC.
    pub(crate) fn allocate_prompt_id(&mut self) -> u64 {
        let id = self.next_prompt_id;
        self.next_prompt_id = self.next_prompt_id.wrapping_add(1).max(1);
        id
    }

    /// Allocate a non-zero monotonic generation id for a side-panel history load.
    pub(crate) fn allocate_side_panel_load_id(&mut self) -> u64 {
        let id = self.next_side_panel_load_id;
        self.next_side_panel_load_id = self.next_side_panel_load_id.wrapping_add(1).max(1);
        id
    }

    /// Restore a failed prompt's draft and attachments into the originating
    /// session without overwriting a newer non-empty composer draft.
    pub(crate) fn restore_failed_prompt(&mut self, pending: PendingPrompt) -> Vec<Effect> {
        if pending.session_id != self.session_id {
            return Vec::new();
        }
        let Some(draft) = pending.draft else {
            return Vec::new();
        };
        if !draft.attachments.is_empty() {
            let mut restored = draft.attachments;
            restored.append(&mut self.attachments);
            self.attachments = restored;
        }
        if !draft.atoms.is_empty() {
            if self.composer.is_empty() {
                self.composer.set_atoms(draft.atoms);
                self.vim.reconcile(self.composer.editor_mut());
                self.sync_palette();
                return self.sync_mentions();
            }
            self.status_hint = Some("prompt failed; draft preserved in input history".to_string());
        }
        Vec::new()
    }

    /// Replace the host transcript item renderer registry.
    pub fn set_item_renderers(&mut self, renderers: TranscriptItemRendererRegistry) {
        self.transcript.set_item_renderers(renderers);
    }

    /// Access the host transcript item renderer registry.
    pub fn item_renderers(&self) -> &TranscriptItemRendererRegistry {
        self.transcript.item_renderers()
    }

    /// Set the optional empty-state welcome view and subtle footer brand label.
    pub fn set_welcome(&mut self, welcome: Option<crate::welcome::WelcomeSpec>) {
        self.welcome = welcome;
    }

    /// Install a dynamic builder invoked whenever session info updates and
    /// immediately refresh [`Self::welcome`] from the current session info.
    pub fn set_welcome_builder(&mut self, builder: Option<crate::run::WelcomeBuilder>) {
        self.welcome_builder = builder;
        self.refresh_welcome();
    }

    /// Recompute [`Self::welcome`] when a [`Self::welcome_builder`] is set.
    pub(crate) fn refresh_welcome(&mut self) {
        if let Some(builder) = &self.welcome_builder {
            self.welcome = Some(builder.build(&self.info));
        }
    }

    /// Set the workspace label shown in the header.
    pub fn set_workspace(&mut self, workspace: impl Into<String>) {
        self.workspace = Some(workspace.into());
    }

    /// Builder form of [`AppState::set_workspace`].
    pub fn with_workspace(mut self, workspace: impl Into<String>) -> Self {
        self.set_workspace(workspace);
        self
    }

    /// Replace the host tool renderer registry and invalidate transcript caches.
    pub fn set_tool_renderers(&mut self, renderers: ToolRendererRegistry) {
        self.transcript.set_tool_renderers(renderers);
    }

    /// Access the host tool renderer registry.
    pub fn tool_renderers(&self) -> &ToolRendererRegistry {
        self.transcript.tool_renderers()
    }

    /// Replace the display-only Markdown transform pipeline and invalidate transcript caches.
    pub fn set_markdown_transforms(
        &mut self,
        transforms: crate::markdown::MarkdownTransformPipeline,
    ) {
        self.transcript.set_markdown_transforms(transforms);
    }

    /// Access the display-only Markdown transform pipeline.
    pub fn markdown_transforms(&self) -> &crate::markdown::MarkdownTransformPipeline {
        self.transcript.markdown_transforms()
    }

    /// Whether an older history page is in flight.
    pub fn is_history_loading(&self) -> bool {
        self.history_loading
    }

    /// Whether all older persisted history has been loaded.
    pub fn history_complete(&self) -> bool {
        self.history_cursor.is_none() && !self.history_loading
    }

    /// Replace server commands, merge them with local UI commands, and refresh
    /// the palette registry.
    ///
    /// Every server command is retained: it either replaces a same-name local
    /// command in place or is appended. Dispatch checks server commands before
    /// local ones, so a server command with a local name runs server-side.
    pub fn set_commands(&mut self, commands: Vec<CommandInfo>) {
        let server: Vec<SlashCommand> = commands.iter().map(SlashCommand::from_info).collect();
        self.server_commands = server.clone();
        self.commands = merge_commands(builtin_commands(), server);
        self.palette.set_commands(self.commands.clone());
        self.sync_extension_keybinding_hints();
        self.command_completion.reset();
    }

    /// Replace the available models list.
    pub fn set_models(&mut self, models: Vec<ModelSummary>) {
        self.models = models;
    }

    /// Replace the advertised UI theme descriptors.
    pub fn set_themes(&mut self, themes: Vec<ThemeDescriptor>) {
        self.themes = themes;
    }

    /// Set the configured theme name resolved against [`Self::themes`].
    pub fn set_theme_name(&mut self, name: Option<String>) {
        self.theme_name = name;
    }

    /// Arm double-tap quit confirmation at `now`.
    pub(crate) fn arm_quit_at(&mut self, now: std::time::Instant) {
        self.quit_armed = true;
        self.quit_armed_at = Some(now);
    }

    /// Clear double-tap quit confirmation and its timestamp.
    pub(crate) fn disarm_quit(&mut self) {
        self.quit_armed = false;
        self.quit_armed_at = None;
    }

    /// Whether double-tap quit confirmation is still within [`QUIT_ARM_TIMEOUT`]
    /// at `now`.
    pub(crate) fn quit_arm_active_at(&self, now: std::time::Instant) -> bool {
        self.quit_armed
            && self
                .quit_armed_at
                .is_some_and(|armed_at| now.saturating_duration_since(armed_at) < QUIT_ARM_TIMEOUT)
    }

    /// Resolve the effective palette using [`Self::theme_name`] and
    /// [`Self::themes`], falling back to `fallback` when unmatched or empty.
    ///
    /// Re-applies `fallback.color_depth` so server-advertised theme descriptors
    /// cannot bypass `NO_COLOR` or lower color depths.
    pub fn resolved_theme(&self, fallback: crate::theme::Theme) -> crate::theme::Theme {
        crate::theme::resolve_theme_descriptor(self.theme_name.as_deref(), &self.themes, fallback)
            .adapt_for_color_depth(fallback.color_depth)
    }

    /// Replace extension states from a snapshot, sorted by `(extension, key)`
    /// with the highest revision kept for duplicate pairs.
    pub(crate) fn set_extension_states(&mut self, states: &[ExtensionStateSnapshot]) {
        self.extension_states = normalize_extension_states(states);
    }

    /// Apply one replayable extension state update.
    ///
    /// Revisions are monotonic per `(extension, key)` in active-branch log
    /// order, so strictly older revisions are ignored. The list stays sorted by
    /// `(extension, key)` for deterministic footer rendering.
    pub fn apply_extension_state(
        &mut self,
        extension: &str,
        key: &str,
        revision: u64,
        value: serde_json::Value,
        status: Option<ExtensionStateStatus>,
    ) {
        let entry = ExtensionStateSnapshot {
            extension: extension.to_string(),
            key: key.to_string(),
            revision,
            value,
            status,
        };
        match self.extension_states.binary_search_by(|existing| {
            (existing.extension.as_str(), existing.key.as_str()).cmp(&(extension, key))
        }) {
            Ok(index) => {
                if revision >= self.extension_states[index].revision {
                    self.extension_states[index] = entry;
                }
            }
            Err(index) => self.extension_states.insert(index, entry),
        }
    }

    /// Replace the active keymap, for example with user-configured bindings.
    pub fn set_keymap(&mut self, keymap: KeyMap) {
        self.keymap = keymap;
        self.sync_extension_keybinding_hints();
    }

    /// Rebuild advisory extension keybinding hints from current server commands.
    ///
    /// User-configured bindings, default bindings, explicit unbind tombstones,
    /// and reserved/navigation keys always take precedence and are never
    /// overridden.
    pub(crate) fn sync_extension_keybinding_hints(&mut self) {
        self.keymap.clear_extension_hints();
        for command in &self.server_commands {
            let Some(hint) = &command.keybinding_hint else {
                continue;
            };
            if let Ok(key) = crate::keymap_config::parse_key(&hint.chord) {
                let _ = self.keymap.register_extension_hint(
                    key,
                    command.name.clone(),
                    hint.description.clone(),
                );
            }
        }
    }

    /// Apply resolved Vim settings and clamp the composer cursor for Normal mode.
    pub fn set_vim_settings(&mut self, settings: VimSettings) {
        self.vim.set_settings(settings);
        self.vim.reconcile(self.composer.editor_mut());
    }

    /// Apply the result of an external-editor session to the composer.
    ///
    /// A successful edit replaces the composer text and resets modal state to
    /// Normal; a failure keeps the previous text and sets a status hint.
    pub(crate) fn apply_external_editor_result(
        &mut self,
        result: Result<String, String>,
    ) -> Vec<Effect> {
        match result {
            Ok(text) => {
                self.composer.set_text(&text);
                self.vim.after_external_change(self.composer.editor_mut());
                self.status_hint = None;
                self.sync_palette();
                self.triggers.reset();
                self.command_completion.reset();
                let mut effects = self.file_search.reset();
                effects.extend(self.sync_mentions());
                effects
            }
            Err(message) => {
                self.status_hint = Some(message);
                Vec::new()
            }
        }
    }

    /// Update the viewport size in columns and rows.
    pub fn set_viewport(&mut self, width: usize, height: usize) {
        self.viewport_width = width;
        self.viewport_height = height;
    }

    /// Apply resolved mouse settings used for copy-on-select behavior.
    pub fn set_mouse_settings(&mut self, settings: MouseSettings) {
        self.mouse_settings = settings;
    }

    /// Record visible fullscreen transcript rows for mouse coordinate mapping.
    pub(crate) fn record_transcript_view(
        &mut self,
        x: u16,
        y: u16,
        width: u16,
        height: u16,
        rows: Vec<TranscriptRow>,
    ) {
        self.transcript_view = SelectionViewport {
            origin_x: x,
            origin_y: y,
            width,
            height,
            rows,
        };
    }

    /// Record the side panel area rendered by the last scene.
    pub(crate) fn record_side_panel_view(&mut self, area: Option<Rect>) {
        self.side_panel_view = area;
    }

    /// Whether the side panel is visible in the current rendered layout.
    pub(crate) fn side_panel_visible(&self) -> bool {
        self.side_panel.is_some()
            && self.viewport_width
                >= crate::view::side_panel::SIDE_PANEL_MIN_VIEWPORT_WIDTH as usize
    }

    /// Clear any transcript selection, select mode, and click tracking.
    pub fn clear_selection(&mut self) {
        self.selection.clear();
        self.select_mode.exit();
        self.last_click = None;
    }

    /// Render options derived from the current visibility toggles.
    pub fn render_options(&self) -> RenderOptions {
        self.options
    }

    /// Width in cells passed to the editor for wrapping and cursor movement.
    ///
    /// The renderer draws the composer inside a frame that reserves
    /// [`COMPOSER_CHROME_WIDTH`] columns, so the content width is
    /// `viewport_width.saturating_sub(4).max(1)`. View and input handling share
    /// this convention.
    pub fn composer_width(&self) -> usize {
        self.viewport_width
            .saturating_sub(COMPOSER_CHROME_WIDTH)
            .max(1)
    }

    /// Width in cells passed to modal editors for wrapping and cursor
    /// movement, matching the inner width rendered by centered modals.
    pub fn modal_content_width(&self) -> usize {
        super::modals::modal_content_width(self.viewport_width)
    }

    /// Recompute slash-palette state from the composer display text.
    pub fn sync_palette(&mut self) {
        self.palette
            .update_from_input(&self.composer.display_text());
    }

    /// Recompute `@` file-search state from the composer cursor and token.
    ///
    /// An open modal suppresses file search and resets any active search.
    pub fn sync_file_search(&mut self) -> Vec<Effect> {
        if !self.modals.is_empty() {
            return self.file_search.reset();
        }
        let token = detect_file_token(self.composer.atoms(), self.composer.cursor());
        self.file_search.sync(token, self.spinner_tick)
    }

    /// Advance the spinner animation tick, smooth streaming reveal (for the
    /// active tab only), flush any expired Vim escape-sequence prefix, and emit
    /// any due file-search effect.
    pub fn handle_tick(&mut self) -> Vec<Effect> {
        self.handle_tick_reporting_reveal().0
    }

    /// Like [`Self::handle_tick`], also reporting whether smooth reveal emitted
    /// new transcript text on this tick.
    pub(crate) fn handle_tick_reporting_reveal(&mut self) -> (Vec<Effect>, bool) {
        self.spinner_tick = self.spinner_tick.wrapping_add(1);
        if !self.background {
            self.transcript.set_spinner_tick(self.spinner_tick);
        }
        let now = std::time::Instant::now();
        let reveal_changed = if self.background {
            false
        } else {
            self.transcript.advance_reveal(now)
        };
        let mut effects = self.file_search.on_tick(self.spinner_tick);
        if self.quit_armed && !self.quit_arm_active_at(now) {
            self.disarm_quit();
            if self.status_hint.as_deref() == Some(QUIT_ARM_HINT) {
                self.status_hint = None;
            }
        }
        let _ = self.prune_expired_toasts(now);
        for modal in self.modals.iter_mut() {
            if let super::modals::Modal::Approval { guard_until, .. } = modal
                && guard_until.is_some_and(|until| now >= until)
            {
                *guard_until = None;
            }
        }
        if self
            .vim
            .flush_expired_escape(self.composer.editor_mut(), now)
        {
            self.sync_palette();
            effects.extend(self.sync_mentions());
        }
        (effects, reveal_changed)
    }

    /// Queue position `(1-based current, total)` for the active or queued
    /// interaction id when present.
    pub fn interaction_queue_position(&self, interaction_id: &str) -> Option<(usize, usize)> {
        let active = self.modals.active_interaction_id();
        let total = usize::from(active.is_some()) + self.interaction_queue.len();
        if active == Some(interaction_id) {
            return Some((1, total.max(1)));
        }
        let offset = usize::from(active.is_some());
        self.interaction_queue
            .iter()
            .position(|item| item.id == interaction_id)
            .map(|index| (offset + index + 1, total))
    }

    /// Seed the FIFO interaction queue from a snapshot slice, deduplicating by id,
    /// and open the first interaction if no interaction modal is active.
    pub(crate) fn seed_interaction_queue(&mut self, interactions: &[PendingInteraction]) {
        self.interaction_queue.clear();
        for interaction in interactions {
            self.enqueue_interaction(interaction);
        }
    }

    /// Record normal composer keystroke timing for the approval idle guard.
    pub(crate) fn record_composer_key_at(&mut self, now: std::time::Instant) {
        self.last_key_input_at = Some(now);
    }

    /// Enqueue a pending interaction in FIFO order deduplicated by id.
    ///
    /// Opens its modal immediately when no interaction modal is active;
    /// otherwise keeps it queued behind the active modal.
    pub(crate) fn enqueue_interaction(&mut self, interaction: &PendingInteraction) {
        self.enqueue_interaction_at(interaction, std::time::Instant::now());
    }

    /// Like [`Self::enqueue_interaction`] with an explicit clock instant for
    /// deterministic idle-guard testing.
    pub(crate) fn enqueue_interaction_at(
        &mut self,
        interaction: &PendingInteraction,
        now: std::time::Instant,
    ) {
        if let Some(modal) = self.modals.interaction_modal_mut(&interaction.id) {
            modal.replace_interaction(interaction.clone());
            return;
        }
        if let Some(existing) = self
            .interaction_queue
            .iter_mut()
            .find(|item| item.id == interaction.id)
        {
            *existing = interaction.clone();
            return;
        }
        if self.modals.active_interaction_id().is_some() {
            self.interaction_queue.push_back(interaction.clone());
        } else {
            self.modals.push(modal_for_interaction_at(
                interaction,
                self.last_key_input_at,
                now,
            ));
        }
    }

    /// Re-insert an interaction whose RPC resolution failed so it is shown
    /// immediately (when no other interaction modal is active) or placed at
    /// the front of the queue.
    pub(crate) fn requeue_interaction_front(&mut self, interaction: &PendingInteraction) {
        if self.modals.has_interaction(&interaction.id) {
            return;
        }
        self.interaction_queue
            .retain(|item| item.id != interaction.id);
        if self.modals.active_interaction_id().is_some() {
            self.interaction_queue.push_front(interaction.clone());
        } else {
            self.modals.push(modal_for_interaction_at(
                interaction,
                self.last_key_input_at,
                std::time::Instant::now(),
            ));
        }
    }

    /// Remove an interaction from both the modal stack and the waiting queue,
    /// preserving any unsubmitted `AskUser` draft, then advance the queue so
    /// the next pending interaction opens.
    pub(crate) fn remove_interaction_from_ui(&mut self, interaction_id: &str) {
        let removed: Vec<_> = self
            .modals
            .iter()
            .filter(|modal| modal.interaction().is_some_and(|i| i.id == interaction_id))
            .cloned()
            .collect();
        for modal in &removed {
            self.preserve_ask_user_draft(modal);
        }
        self.modals.remove_interaction(interaction_id);
        self.interaction_queue
            .retain(|item| item.id != interaction_id);
        self.advance_interaction_queue();
    }

    /// Pop and display the next queued pending interaction when no interaction
    /// modal is currently active.
    pub(crate) fn advance_interaction_queue(&mut self) {
        self.advance_interaction_queue_at(std::time::Instant::now());
    }

    /// Like [`Self::advance_interaction_queue`] with an explicit clock instant.
    pub(crate) fn advance_interaction_queue_at(&mut self, now: std::time::Instant) {
        if self.modals.active_interaction_id().is_some() {
            return;
        }
        while let Some(next) = self.interaction_queue.pop_front() {
            if self.pending.get(&next.id).is_some()
                || self.child_pending_approvals.contains_key(&next.id)
            {
                self.modals
                    .push(modal_for_interaction_at(&next, self.last_key_input_at, now));
                break;
            }
        }
    }

    /// Reconcile the active modal and waiting queue against an authoritative
    /// snapshot while preserving the active modal (and any local selection or
    /// feedback draft) when that interaction is still pending on the server.
    pub(crate) fn reconcile_interaction_queue(&mut self, snapshot: &Snapshot) {
        self.pending = PendingInteractions::from_snapshot(snapshot);
        if let Some(active_id) = self.modals.active_interaction_id().map(str::to_string) {
            if let Some(updated) = self.pending.get(&active_id).cloned() {
                if let Some(modal) = self.modals.interaction_modal_mut(&active_id) {
                    modal.replace_interaction(updated);
                }
            } else {
                self.modals.remove_interaction(&active_id);
            }
        }
        let mut retained = VecDeque::new();
        for queued in self.interaction_queue.drain(..) {
            if let Some(updated) = self.pending.get(&queued.id).cloned() {
                if self.modals.has_interaction(&updated.id) {
                    continue;
                }
                if !retained
                    .iter()
                    .any(|item: &PendingInteraction| item.id == updated.id)
                {
                    retained.push_back(updated);
                }
            }
        }
        self.interaction_queue = retained;
        self.child_pending_approvals.clear();
        for interaction in &snapshot.pending_interactions {
            if super::subsessions::is_child_interaction(&self.session_id, interaction) {
                self.record_child_pending_approval(interaction);
            }
            self.enqueue_interaction(interaction);
        }
        self.advance_interaction_queue();
    }

    /// Open a modal for one interaction or enqueue it if another interaction
    /// modal is already active.
    pub(crate) fn ensure_interaction_modal(&mut self, interaction: &PendingInteraction) {
        self.enqueue_interaction(interaction);
    }

    /// Record that the tab's connection was lost and is being reconnected.
    ///
    /// Unlike [`AppState::handle_client_event`] with
    /// `ClientEvent::Disconnected`, this keeps the transcript intact and only
    /// surfaces a reconnect hint; reconnectable connections recover their
    /// session by resubscribing.
    pub fn mark_connection_lost(&mut self, detail: Option<String>) {
        self.record_connection_lost(detail);
    }

    /// Clear the reconnect hint after a successful resubscribe.
    pub fn mark_reconnected(&mut self) {
        self.clear_connection_lost();
    }

    /// Replace notification settings and update the trigger/dedupe policy.
    pub fn set_notification_settings(&mut self, settings: NotificationSettings) {
        self.notification_settings = settings.clone();
        self.notification_policy.set_settings(settings);
    }

    /// Record the latest terminal focus state.
    pub fn set_focus(&mut self, focus: FocusState) {
        self.focus = focus;
    }

    /// Notification context for this tab; background tabs count as unfocused.
    pub fn notification_context(&self) -> NotificationContext {
        self.tab_notification_context()
    }

    pub(crate) fn workspace_label(&self) -> String {
        self.workspace.clone().unwrap_or_default()
    }

    /// Evaluate a trigger against the active-tab context and queue any
    /// resulting notification.
    pub fn queue_notification_trigger(
        &mut self,
        trigger: &NotificationTrigger,
    ) -> Option<AppNotification> {
        let context = self.notification_context();
        self.notify_with_context(trigger, &context)
    }

    /// Reusable policy hook for callers that supply their own context, such as
    /// background tabs or extension-hosted waits. Applies mode, focus, and
    /// dedupe policy and queues the notification for the runner.
    pub fn notify_with_context(
        &mut self,
        trigger: &NotificationTrigger,
        context: &NotificationContext,
    ) -> Option<AppNotification> {
        let notification = self.notification_policy.trigger(trigger, context)?;
        self.notification_queue.push_back(notification.clone());
        Some(notification)
    }

    /// Reusable hook for a pending extension UI wait; deduplicated by `id`.
    pub fn notify_extension_ui_wait(
        &mut self,
        id: impl Into<String>,
        prompt: impl Into<String>,
    ) -> Option<AppNotification> {
        let trigger = NotificationTrigger::ExtensionUiWait {
            id: id.into(),
            prompt: prompt.into(),
        };
        self.queue_notification_trigger(&trigger)
    }

    /// Drain notifications queued for the runner to emit between frames.
    pub fn take_notifications(&mut self) -> Vec<AppNotification> {
        self.notification_queue.drain(..).collect()
    }

    /// Queue triggers for pending interactions that arrived via a snapshot.
    pub fn notify_pending_interactions(&mut self) {
        let pending: Vec<(String, loom_app_client::InteractionKind)> = self
            .pending
            .iter()
            .map(|interaction| (interaction.id.clone(), interaction.kind.clone()))
            .collect();
        for (id, kind) in pending {
            self.queue_notification_trigger(&NotificationTrigger::Interaction { id, kind });
        }
    }
}

/// Normalize snapshot extension states into deterministic order.
///
/// The protocol snapshot carries one entry per `(extension, key)`, but keeping
/// this fold here makes duplicate or out-of-order snapshots safe to apply.
pub(crate) fn normalize_extension_states(
    states: &[ExtensionStateSnapshot],
) -> Vec<ExtensionStateSnapshot> {
    let mut by_pair: BTreeMap<(&str, &str), &ExtensionStateSnapshot> = BTreeMap::new();
    for state in states {
        let pair = (state.extension.as_str(), state.key.as_str());
        if by_pair
            .get(&pair)
            .is_some_and(|existing| existing.revision >= state.revision)
        {
            continue;
        }
        by_pair.insert(pair, state);
    }
    by_pair.into_values().cloned().collect()
}

/// Build fork choices from the user messages that carry snapshot entry ids.
///
/// Entries without an entry id are skipped because they cannot be targeted by
/// `session/fork`; the current-leaf choice is appended by the caller.
pub(crate) fn fork_choices_from_snapshot(
    snapshot: &Snapshot,
    item_renderers: &TranscriptItemRendererRegistry,
) -> Vec<ForkChoice> {
    let mut choices = Vec::new();
    for entry in &snapshot.messages {
        if entry.message.role != Role::User {
            continue;
        }
        if item_renderers.classify(&entry.message).is_some() {
            continue;
        }
        let Some(entry_id) = entry.entry_id.as_ref() else {
            continue;
        };
        choices.push(ForkChoice {
            entry_id: Some(entry_id.clone()),
            label: user_message_preview(&entry.message),
        });
    }
    choices
}

fn user_message_preview(message: &Message) -> String {
    let mut text = String::new();
    for block in &message.content {
        if let ContentBlock::Text { text: part } = block {
            if part.is_empty() {
                continue;
            }
            if !text.is_empty() {
                text.push(' ');
            }
            text.push_str(part);
        }
    }
    let cleaned = sanitize_text(&text).replace('\n', " ");
    let trimmed = cleaned.trim();
    let label = if trimmed.is_empty() {
        "(no text)"
    } else {
        trimmed
    };
    truncate_with_ellipsis(label, FORK_LABEL_WIDTH)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vim::{VimMode, VimSettings};

    fn state() -> AppState {
        let snapshot = Snapshot {
            session_id: "session-1".to_string(),
            log_epoch: 1,
            seq: 1,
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
        };
        let mut state = AppState::from_snapshot(&snapshot).with_workspace("/work");
        state.set_vim_settings(VimSettings::enabled(true));
        state
    }

    #[test]
    fn external_editor_success_replaces_text_and_resets_modal_state() {
        let mut state = state();
        state.composer.set_text("/mo");
        state.sync_palette();
        assert!(state.palette.is_active());
        state.vim.set_enabled(true);
        // Enter Insert mode through the state machine's normal key path.
        state.handle_term(crate::input::TermInput::Key(crate::input::KeyStroke::char(
            'i',
        )));
        assert_eq!(state.vim.mode(), VimMode::Insert);

        let effects = state.apply_external_editor_result(Ok("edited\ntext".to_string()));
        assert!(effects.is_empty());
        assert_eq!(state.composer.expanded_text(), "edited\ntext");
        assert_eq!(state.vim.mode(), VimMode::Normal);
        assert!(state.status_hint.is_none());
        assert!(!state.palette.is_active());
        assert!(!state.file_search.is_open());
    }

    #[test]
    fn external_editor_failure_keeps_previous_text_and_shows_hint() {
        let mut state = state();
        state.composer.set_text("keep me");
        // Typing 'i' is treated as Insert entry because Vim starts in Normal.
        state.handle_term(crate::input::TermInput::Key(crate::input::KeyStroke::char(
            'i',
        )));
        assert_eq!(state.vim.mode(), VimMode::Insert);

        let effects = state.apply_external_editor_result(Err(
            "external editor: editor exited with status 1".to_string(),
        ));
        assert!(effects.is_empty());
        assert_eq!(state.composer.expanded_text(), "keep me");
        assert_eq!(state.vim.mode(), VimMode::Insert);
        assert_eq!(
            state.status_hint.as_deref(),
            Some("external editor: editor exited with status 1")
        );
    }

    #[test]
    fn external_editor_resets_stale_completion_and_mentions() {
        let mut state = state();
        state.set_capabilities(loom_app_client::ServerCapabilities {
            methods: vec![loom_app_client::methods::COMMAND_COMPLETE.to_string()],
            ..loom_app_client::ServerCapabilities::default()
        });
        state.set_commands(vec![CommandInfo {
            name: "deploy".to_string(),
            description: "Deploy".to_string(),
            kind: loom_app_client::CommandKind::Extension,
            source: Some("ext".to_string()),
            argument_hint: Some("<env>".to_string()),
            output_action: loom_app_client::CommandOutputAction::Display,
            action: None,
            hidden: false,
            overrides_local: false,
            aliases: Vec::new(),
            has_completions: true,
            keybinding_hint: None,
        }]);
        state.composer.set_text("/deploy st");
        let _ = state.sync_mentions();
        assert!(state.command_completion.is_open());

        let effects = state.apply_external_editor_result(Ok("plain text".to_string()));
        assert!(effects.is_empty());
        assert!(!state.command_completion.is_open());
        assert!(state.command_completion.items().is_empty());
        assert!(!state.file_search.is_open());
        assert!(state.triggers.groups().is_empty());
    }

    #[test]
    fn resolved_theme_preserves_fallback_color_depth_for_server_descriptors() {
        let mut state = state();
        state.set_themes(vec![ThemeDescriptor {
            name: "neon".to_string(),
            description: None,
            data: serde_json::json!({
                "base": "dark",
                "accent": "#ff00ff",
                "fg": "#112233",
            }),
        }]);
        state.set_theme_name(Some("neon".to_string()));

        let plain = state.resolved_theme(crate::theme::Theme::plain());
        assert_eq!(plain.color_depth, crate::term::ColorDepth::None);
        assert_eq!(plain.accent.fg, None);
        assert_eq!(plain.base.fg, None);

        let ansi16 = state.resolved_theme(
            crate::theme::Theme::dark().adapt_for_color_depth(crate::term::ColorDepth::Ansi16),
        );
        assert_eq!(ansi16.color_depth, crate::term::ColorDepth::Ansi16);
        assert!(!matches!(
            ansi16.accent.fg,
            Some(ratatui::style::Color::Rgb(_, _, _) | ratatui::style::Color::Indexed(_))
        ));
    }
}
