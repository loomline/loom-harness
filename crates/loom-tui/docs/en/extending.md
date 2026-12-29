[中文](./../zh/extending.md) | [Back to README](../../README.md)

# Extending loom-tui

`loom-tui` is designed as a reusable terminal frontend engine for secondary hosts outside `loom-coding-agent`. Every host customization—tool rendering, custom transcript items, declarative UI slots, input prefixes, clipboard reading, history storage, UI preferences, welcome screens, and exit hints—is injected through `RunOptions` or advertised over `loom-protocol`.

## Secondary-Host Design Principles

- **Replaceable or disableable**: optional capabilities (`history_store`, `preferences_store`, `clipboard_provider`, `welcome`, `resume_hint_template`) accept `None` or omit cleanly with zero hidden filesystem defaults.
- **No coding-agent leakage**: `loom-tui` never matches tool names, command names, or app identifiers. Exact-name or namespace registrations live solely in the host.
- **Zero-I/O protocol seam**: plugins and extensions running outside Rust can customize status bars, multi-line editor widgets, tool summaries, approval previews, and modals declaratively through `UiDescriptor`, `UiRenderDescriptor`, and `UiDocument`.

## `RunOptions` Builder Reference

Construct with `RunOptions::new(start: SessionTarget)` and chain builders:

| Builder Method | Type / Default | Purpose |
|----------------|----------------|---------|
| `with_workspace(workspace)` | `Option<String>` (`None`) | Workspace label shown on initial connection tabs. |
| `with_theme_mode(mode)` | `ThemeMode` (`Auto`) | `Dark`, `Light`, or `Auto` (env + OSC 11 probe). |
| `with_theme_name(name)` | `Option<String>` (`None`) | Preferred theme matched against server `themes` descriptors. |
| `with_model_override(model)` | `Option<String>` (`None`) | Sends `session/set_model` before the first frame if different from snapshot model. |
| `with_terminal_mode(mode)` | `Option<TerminalMode>` (`None`) | Explicit `Fullscreen` or `Inline`; `None` defers to `CapabilityProfile::preferred_mode`. |
| `with_notifications(settings)` | `NotificationSettings` (default) | Notification triggers, condition, and method overrides. |
| `with_keymap(keymap)` | `KeyMap` (`default_keymap()`) | Resolved contextual keymap applied before the event loop starts. |
| `with_vim(vim)` | `VimSettings` (default) | Initial composer Vim modal editing settings. |
| `with_mouse(mouse)` | `MouseSettings` (default) | Mouse capture and copy-on-select settings. |
| `with_show_session_id(show)` | `bool` (`true`) | Toggle default session id/name segment in the footer. |
| `with_tool_renderers(registry)` | `ToolRendererRegistry` (empty) | Host tool rendering, grouping, progress, and approval argument hooks. |
| `with_item_renderers(registry)` | `TranscriptItemRendererRegistry` (empty) | Classify custom messages into structured transcript items. |
| `with_markdown_transform(tx)` | `MarkdownTransformPipeline` (empty) | Append display-only Markdown transform (applied in registration order). |
| `with_welcome(spec)` | `Option<WelcomeSpec>` (`None`) | Empty-state welcome view and persistent footer `brand_label`. |
| `with_welcome_builder(builder)` | `Option<WelcomeBuilder>` (`None`) | Dynamic callback refreshing `WelcomeSpec` whenever `SessionInfo` updates. |
| `with_initial_commands(cmds)` | `Vec<String>` (empty) | Slash commands dispatched sequentially after the initial session opens. |
| `with_history_store(store)` / `without_history_store()` | `Option<Arc<dyn PromptHistoryStore>>` (`None`) | Persistent prompt history hook. |
| `with_preferences_store(store)` / `without_preferences_store()` | `Option<Arc<dyn UiPreferencesStore>>` (`None`) | Persistent local UI preferences hook. |
| `with_resume_hint_template(tpl)` | `Option<String>` (`None`) | Template printed to stdout after fullscreen exit (`{id}` becomes session id). |
| `with_clipboard_provider(opt)` | `Option<Arc<dyn ClipboardProvider>>` (`Some(SystemClipboardProvider)`) | Replace or disable (`None`) `Ctrl+V` clipboard image paste. |
| `with_input_prefix(spec)` / `with_input_prefixes(iter)` | `Vec<InputPrefixSpec>` (empty) | Host-registered composer input prefixes routed to server commands. |

## `ToolRenderer` & `ToolRendererRegistry`

`ToolRendererRegistry` resolves renderers in order:

1. Exact tool name match (`register` / `with_renderer`).
2. Longest namespace prefix matching `<namespace>:<tool>` or `<namespace>/<tool>` (`register_namespace` / `with_namespace`).
3. Fallback renderer (`GenericToolRenderer` by default, replaceable via `set_generic`).

### Trait Hooks

| Method | Required | Purpose |
|--------|----------|---------|
| `render_header(name, arguments, theme, width)` | Yes | Render the tool call header and argument summary wrapped to `width`. |
| `render_output(view, expanded, theme, width)` | Yes | Render output using `ToolView` (`output`, `is_error`, `duration_ms`, `truncated`, `structured_output`, `diff_layout`). |
| `collapsed_lines(name)` | No (default `4`) | Informational collapsed line count for the tool. |
| `activity_group(name, arguments)` | No (default `None`) | Return `Some(ToolGroupHint)` to coalesce consecutive matching calls into one collapsible `ActivityGroup` cell. |
| `render_approval_args(name, arguments, theme, width)` | No (default `None`) | Replace the default pretty-printed JSON preview inside `Approval` dialogs. |
| `child_session_id(tool_name, output)` | No (default `None`) | Extract a related child session id for side-panel inspection. |
| `format_progress(tool_name, progress)` | No (default `None`) | Replace the generic `progress: <raw>` line for running tool calls. |

### Complete Example

```rust
use std::borrow::Cow;
use std::sync::Arc;

use loom_tui::{
    Line, RunOptions, SessionTarget, Span, Theme, ToolGroupHint, ToolRenderer,
    ToolRendererRegistry, ToolView, render_output_text_tail,
};
use serde_json::Value;

struct SearchToolRenderer;

impl ToolRenderer for SearchToolRenderer {
    fn render_header(
        &self,
        name: &str,
        arguments: &Value,
        theme: &Theme,
        _width: usize,
    ) -> Vec<Line<'static>> {
        let query = arguments
            .get("query")
            .and_then(Value::as_str)
            .unwrap_or("");
        vec![Line::from(vec![
            Span::styled(format!("{name} "), theme.tool),
            Span::styled(query.to_string(), theme.base),
        ])]
    }

    fn render_output(
        &self,
        view: &ToolView<'_>,
        expanded: bool,
        theme: &Theme,
        width: usize,
    ) -> Vec<Line<'static>> {
        render_output_text_tail(view, expanded, self.collapsed_lines(view.name), theme, width)
    }

    fn collapsed_lines(&self, _name: &str) -> usize {
        6
    }

    fn activity_group(&self, _name: &str, arguments: &Value) -> Option<ToolGroupHint> {
        let query = arguments
            .get("query")
            .and_then(Value::as_str)
            .unwrap_or("…");
        Some(ToolGroupHint {
            key: Cow::Borrowed("search"),
            active_label: Cow::Borrowed("Searching"),
            done_label: Cow::Borrowed("Searched"),
            item_summary: format!("query: {query}"),
        })
    }

    fn render_approval_args(
        &self,
        _name: &str,
        arguments: &Value,
        theme: &Theme,
        _width: usize,
    ) -> Option<Vec<Line<'static>>> {
        let query = arguments.get("query")?.as_str()?;
        Some(vec![Line::from(vec![
            Span::styled("query: ", theme.dim),
            Span::styled(query.to_string(), theme.accent),
        ])])
    }

    fn format_progress(&self, _tool_name: &str, progress: &str) -> Option<String> {
        let count = serde_json::from_str::<Value>(progress)
            .ok()?
            .get("matches")?
            .as_u64()?;
        Some(format!("{count} matches so far"))
    }
}

pub fn options_with_search_renderer() -> RunOptions {
    let renderers = ToolRendererRegistry::new()
        .with_renderer("doc_search", Arc::new(SearchToolRenderer))
        .with_namespace("kb", Arc::new(SearchToolRenderer));

    RunOptions::new(SessionTarget::New).with_tool_renderers(renderers)
}
```

## `TranscriptItemRenderer`

By default, every user-role message renders as ordinary conversation text. Hosts register `TranscriptItemRenderer` implementations in `TranscriptItemRendererRegistry` to recognize structured notifications or synthetic entries:

```rust
use loom_app_client::Message;
use loom_tui::{TranscriptItem, TranscriptItemRenderer};

struct NotificationItemRenderer;

impl TranscriptItemRenderer for NotificationItemRenderer {
    fn classify(&self, message: &Message) -> Option<TranscriptItem> {
        // Inspect message metadata/content and return Some(TranscriptItem)
        // when it represents a custom structured item rather than user chat.
        let _ = message;
        None
    }
}
```

Register with `TranscriptItemRendererRegistry::new().with_renderer(Arc::new(NotificationItemRenderer))` and pass to `RunOptions::with_item_renderers(...)`. Setting `TranscriptItem::child_session_id` also lets `Transcript::latest_child_session_id()` and the side panel link directly to that child session.

## Declarative Extension UI

Extensions and server plugins drive UI without linking against `loom-tui` through `loom-protocol` / `loom-app-client` descriptor types:

### `UiDescriptor` Slots

`UiDescriptor` entries are ordered deterministically by `(extension, id)`. Relevant slots and fields:

- `UiSlot::Header`, `UiSlot::Widget`, `UiSlot::Status`, `UiSlot::Footer`, `UiSlot::Toast`.
- `UiSlot::AboveEditor`: multi-line widget area rendered directly above the composer (and queued inputs preview).
- `UiSlot::BelowEditor`: multi-line widget area rendered directly between the composer and the footer.
- `lines: Vec<String>`: when non-empty, `slot_lines` renders each line (sanitized, truncated to width, capped at `MAX_WIDGET_SLOT_LINES = 6` visual rows). When empty, falls back to `title: text (detail) [progress]`.
- `ttl_ms: Option<u64>`: auto-dismiss duration for `UiSlot::Toast` descriptors; defaults to `DEFAULT_TOAST_TTL_MS` (`5_000` ms) when omitted.

### `UiRenderDescriptor`

Keyed by `(extension, kind, custom_type)` (`UiRenderKind`). Controls declarative tool and custom item rendering:

- `slots`: optional `UiRenderSlots` (`header`, `summary`, `body`, `detail`) merged over title/label/fallback text.
- `group_key` / `group_label`: declarative activity-group coalescing hint used when no Rust `ToolRenderer::activity_group` returns `Some(...)`.
- `title`, `label`, `accent`, and `structured_content` provide display metadata without custom Rust code.

### `UiDocument` & `UiNode::Markdown`

Custom extension modals and panels render declarative `UiDocument` trees (`src/view/extension_ui.rs`). Supported nodes include text, lists, progress bars, form controls (with `Tab`/`Shift+Tab` focus, `Alt+R` secret reveal, `Ctrl+S` submit), and `UiNode::Markdown { text }`, rendered through `loom-tui`'s Markdown pipeline (capped at `MAX_EXTENSION_UI_LINES = 512`).

## `InputPrefixSpec`

Route custom leading composer prefixes (for example `!` for shell execution or `#` for notes) to server commands without hardcoding prefix meaning in `loom-tui`:

```rust
use loom_tui::{InputPrefixSpec, RunOptions, SessionTarget};

let options = RunOptions::new(SessionTarget::New)
    .with_input_prefix(InputPrefixSpec::new("!", "shell", "shell"))
    .with_input_prefix(InputPrefixSpec::new("!!", "shell_raw", "raw").with_accent(false));
```

- `match_input_prefix` always selects the **longest** matching non-empty prefix regardless of registration order.
- When `accent` is `true`, the composer border and top-border `label` tint with `theme.accent` while the suffix after the prefix is non-empty.
- On submit, the trimmed suffix is dispatched as arguments to `spec.command`.

## `ClipboardProvider`

Inject custom clipboard image reading for `Ctrl+V` paste via `ClipboardProvider`:

```rust
use std::sync::Arc;
use loom_tui::{ClipboardImage, ClipboardProvider, RunOptions, SessionTarget};

struct NoopClipboard;

impl ClipboardProvider for NoopClipboard {
    fn read_image(&self) -> Result<Option<ClipboardImage>, String> {
        Ok(None)
    }
}

let options = RunOptions::new(SessionTarget::New)
    .with_clipboard_provider(Some(Arc::new(NoopClipboard)));
// Or disable completely:
let disabled = RunOptions::new(SessionTarget::New).with_clipboard_provider(None);
```

The default `SystemClipboardProvider` shells out to bounded standard OS commands (`pngpaste` / `osascript` on macOS, `wl-paste` / `xclip` on Linux, `powershell` on Windows) and validates payloads against `MAX_ATTACHMENT_BYTES`. Temporary files on macOS/Windows use private `0700`/`0600` directories removed on drop.

## `PromptHistoryStore`

Persist composer prompt history without coupling `loom-tui` to a file path:

```rust
use std::sync::Arc;
use loom_tui::{PromptHistoryStore, RunOptions, SessionTarget};

struct MemoryHistory;

impl PromptHistoryStore for MemoryHistory {
    fn load(&self) -> Vec<String> {
        vec!["previous prompt".to_string()]
    }

    fn append(&self, _entry: &str) {
        // Persist entry in host storage.
    }
}

let options = RunOptions::new(SessionTarget::New)
    .with_history_store(Arc::new(MemoryHistory));
```

Omit or call `without_history_store()` to keep prompt history in memory only for the current run.

## `UiPreferencesStore`

Persist user-toggled local display preferences (`/vim`, `/theme`, `/diff`, `/display`, `/display reflow`, `/verbose`, `/reveal`):

```rust
use std::sync::Arc;
use loom_tui::{RunOptions, SessionTarget, UiPreferences, UiPreferencesStore};

struct MemoryPrefs;

impl UiPreferencesStore for MemoryPrefs {
    fn load(&self) -> UiPreferences {
        UiPreferences {
            vim: Some(false),
            diff_layout: Some("auto".to_string()),
            ..UiPreferences::default()
        }
    }

    fn save(&self, _prefs: &UiPreferences) {
        // Persist updated UiPreferences in host storage.
    }
}

let options = RunOptions::new(SessionTarget::New)
    .with_preferences_store(Arc::new(MemoryPrefs));
```

Unknown enum strings in loaded `UiPreferences` are ignored cleanly.

## `WelcomeSpec`, `WelcomeBuilder` & `resume_hint_template`

Supply an empty-state welcome view and persistent footer brand label via `WelcomeSpec`:

```rust
use loom_tui::{
    RunOptions, SessionTarget, WelcomeBuilder, WelcomeCardLine, WelcomeShortcut, WelcomeSpec,
    WelcomeTone,
};

let welcome = WelcomeSpec::new("My Host")
    .with_brand_label("◆ my-host")
    .with_tagline("Domain-specific assistant")
    .with_card_title("Status")
    .with_card_lines(vec![WelcomeCardLine::labeled(
        "Mode",
        "ready",
        WelcomeTone::Success,
    )])
    .with_shortcuts(vec![WelcomeShortcut::new("/help", "Show keybindings")])
    .with_compact_hint("Type a prompt or /help");

let options = RunOptions::new(SessionTarget::New)
    .with_welcome(welcome)
    .with_welcome_builder(WelcomeBuilder::new(|info| {
        WelcomeSpec::new(info.name.as_deref().unwrap_or("My Host"))
            .with_brand_label("◆ my-host")
    }))
    .with_resume_hint_template("Continue with: my-host --resume {id}");
```

- `WelcomeSpec::logo_image` accepts a raw PNG (`WelcomeImage::new(png, cols, rows)`) rendered via Kitty or iTerm2 inline graphics when supported; `logo_color` provides RGB half-block rows and `logo_plain` provides monochrome fallback rows for `NO_COLOR`.
- The welcome view renders only when the transcript has zero rows; `brand_label` remains in the footer (`FooterTier::Low`) after conversation starts.
- `resume_hint_template` prints one compact line to stdout after exiting fullscreen mode when an active session id exists, replacing `{id}` with the session id. Without a template, `format_resume_summary` prints `Session: <id>`.
