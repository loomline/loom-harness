//! Generic terminal frontend engine for loom app-server clients.
//!
//! `loom-tui` provides terminal lifecycle and synchronized drawing, input
//! conversion and the default keymap, display-width-aware truncation and
//! wrapping, theme resolution with dark/light palettes, and deterministic
//! frame coalescing. It renders server-provided descriptors and commands, talks
//! to the app server through `loom-app-client`, and embeds no application
//! domain or app-server host.

// TuiError wraps ClientError by value; that enum shape is the public contract.
#![allow(clippy::result_large_err)]

pub mod action;
pub mod app;
pub mod clipboard;
pub mod command_complete;
pub mod diff;
pub mod editor;
pub mod error;
pub mod external_editor;
pub mod file_search;
pub mod frame;
pub mod highlight;
pub mod input;
pub mod input_prefix;
pub mod keymap;
pub mod keymap_config;
pub mod markdown;
pub mod mentions;
pub mod mouse;
pub mod notify;
pub mod paste_burst;
pub mod run;
pub mod search;
pub mod selection;
pub mod slash;
pub mod term;
pub mod theme;
pub mod theme_system;
pub mod tool;
pub mod transcript;
pub mod view;
pub mod vim;
pub mod welcome;
pub mod width;

pub use action::{Action, ModalAction};
pub use app::{
    ARTIFACT_PREVIEW_BYTES, Activity, AppState, ApprovalChoice, ArtifactModalState, AttachmentChip,
    BoardModalMode, BoardModalState, CloseTabChoice, DEFAULT_BOARD_MEMBER_ID,
    DEFAULT_BOARD_READ_LIMIT, Effect, ExtensionUiControlState, ForkChoice, HistorySearchState,
    InspectorTab, Modal, ModalStack, OpenedSession, PickerMode, ProfileAction, PromptHistoryStore,
    QUIT_ARM_TIMEOUT, RpcOutcome, SUBAGENT_HISTORY_LIMIT, SessionTarget, SettingChange, SettingId,
    SettingsItem, SettingsModalState, SettingsSection, SidePanelStatus, SubagentSidePanel,
    SubsessionListItem, SubsessionsModalMode, SubsessionsModalState, TabBarState, TabSummary,
    TasksTabState, TreeFilterMode, UiPreferences, UiPreferencesStore, VALID_MERMAID_MODES,
    VALID_TREE_DEFAULT_FILTERS, controls_from_document, extension_ui_prompt, extension_ui_values,
    filter_models, filter_sessions, is_child_approval,
};
pub use clipboard::{ClipboardImage, ClipboardProvider, SystemClipboardProvider};
pub use diff::{
    DiffLayout, DiffRenderOptions, SPLIT_AUTO_MIN_WIDTH, SPLIT_FORCE_MIN_WIDTH, render_file_diff,
    render_file_diff_with_options, render_unified_diff, render_unified_diff_with_options,
};
pub use editor::{
    Atom, Composer, ComposerRender, Editor, EditorLayout, HistoryEntry, LayoutCell, LayoutCellKind,
    LayoutRow, MAX_HISTORY, MAX_UNDO, MentionAtom, PASTE_MAX_CHARS, PASTE_MAX_NEWLINES, PasteBlock,
    paste_label,
};
pub use error::TuiError;
pub use external_editor::{
    ExternalEditorError, edit_text, edit_text_from_env, resolve_editor_command, spawn_editor,
    split_editor_command,
};
pub use file_search::{
    FILE_SEARCH_DEBOUNCE_TICKS, FileSearchState, FileToken, detect_file_token, mention_text,
};
pub use frame::{
    AdaptiveChunkingPolicy, ChunkDrainPlan, ChunkingGear, FrameCoalescer, MIN_FRAME_INTERVAL,
};
pub use highlight::{StreamingCodeHighlighter, highlight_code};
pub use input::{KeyAction, KeyStroke, TermInput, TermKey, convert_event, default_action};
pub use input_prefix::{InputPrefixSpec, match_input_prefix};
pub use keymap::{
    BindingTarget, Context, ExtensionKeybindingHint, KeyBinding, KeyMap, KeymapConflict,
    KeymapError, default_bindings, default_keymap,
};
pub use keymap_config::{
    KeyParseError, KeymapConfigError, KeymapSettings, KeymapValue, is_reserved_key, key_label,
    keymap_report, parse_key, resolve_keymap,
};
pub use markdown::{
    MAX_MARKDOWN_TRANSFORM_BYTES, MarkdownCache, MarkdownTransform, MarkdownTransformPipeline,
    render_markdown, render_markdown_with_osc8,
};
pub use mentions::{
    DmRoute, MentionEntry, MentionRow, MentionSection, TriggerState, resolve_dm_route,
};
pub use mouse::{MouseMode, MouseSettings, ResolvedMouse, resolve_mouse};
pub use notify::{
    AppNotification, FocusState, NotificationCondition, NotificationContext,
    NotificationMethodSetting, NotificationMode, NotificationPassthrough, NotificationPolicy,
    NotificationSettings, NotificationTrigger, ResolvedNotifications, resolve_notifications,
};
pub use paste_burst::{
    PASTE_BURST_CHAR_INTERVAL, PASTE_BURST_FLUSH_TIMEOUT, PASTE_BURST_MIN_CHARS, PasteBurst,
    PasteBurstAction,
};
pub use run::{
    Connection, ReconnectBackoff, ReconnectFuture, Reconnector, RunOptions, WelcomeBuilder,
    mime_for_path, run_tui, run_tui_shell,
};
pub use search::{MAX_SEARCH_QUERY_BYTES, SearchMatch, TranscriptSearch};
pub use selection::{SelectModeState, SelectionPoint, TranscriptSelection};
pub use slash::{
    SlashCommand, SlashInvocation, SlashPalette, builtin_commands, merge_commands, parse_slash,
};
pub use term::{
    Capability, CapabilityProfile, ColorDepth, ControlOutcome, CursorVisibility, EmittedControl,
    InlineImageProtocol, InlineReflowMode, MAX_CLIPBOARD_BYTES, MAX_NOTIFICATION_BODY_CHARS,
    MAX_NOTIFICATION_TITLE_CHARS, MAX_RAW_CONTROL_BYTES, Multiplexer, NotificationMethod,
    Osc11ProbeOutcome, Osc133Marker, ProgramStatus, RejectReason, SYNC_BEGIN, SYNC_END,
    TerminalMode, TerminalOutput, TerminalSession, contains_da1_response, encode_base64,
    encode_delete_image, encode_inline_image, encode_osc52, encode_osc7501, format_image_placement,
    format_osc8_hyperlink, osc133_marker, parse_osc11_probe_buffer, preferred_mode,
    program_status_for_state, sanitize_notification_text, synchronized_frame,
};
pub use theme::{
    Background, OSC11_PROBE_TIMEOUT, Theme, ThemeMode, ThemePair, adapt_color,
    detect_background_from_env, parse_osc11_background, query_background_from_terminal,
    resolve_theme,
};
pub use theme_system::{
    Okhsl, Oklab, Oklch, TerminalPalette, contrast_ratio, ensure_contrast, linear_rgb_to_oklab,
    linear_to_srgb, mix_oklab, okhsl_to_rgb, oklab_to_linear_rgb, oklab_to_oklch, oklab_to_rgb,
    oklch_to_oklab, relative_luminance, rgb_to_okhsl, rgb_to_oklab, srgb_to_linear,
    synthesize_system_theme,
};
pub use tool::{
    GenericToolRenderer, MAX_TOOL_LINE_BYTES, ToolGroupHint, ToolOutputRender, ToolRenderer,
    ToolRendererRegistry, ToolStatus, ToolView, pretruncate_line, render_output_text,
    render_output_text_tail, render_tool, render_tool_call, render_tool_output, render_tool_with,
};
pub use transcript::{
    AssistantPart, Cell, CellId, CellKind, NoticeLevel, RenderOptions, Transcript, TranscriptItem,
    TranscriptItemRenderer, TranscriptItemRendererRegistry, TranscriptRow,
};
pub use view::{
    OverlayKind, Scene, SceneOverlay, SceneRegion, SidePanelScene, TranscriptScene, compose,
    render_frame,
};
pub use vim::{VimMode, VimSettings, VimState, validate_vim_escape_sequence};
pub use welcome::{
    WelcomeCardLine, WelcomeImage, WelcomeLogoSpan, WelcomeShortcut, WelcomeSpec, WelcomeTone,
};
pub use width::{
    display_width, sanitize_text, truncate_to_width, truncate_with_ellipsis, wrap_line, wrap_text,
};
