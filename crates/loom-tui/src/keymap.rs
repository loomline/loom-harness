//! Context-aware keymap model and default bindings.
//!
//! Keys are single [`KeyStroke`] combinations scoped to a [`Context`]. Several
//! contexts can be active at once; resolution walks [`Context::RESOLUTION_ORDER`]
//! from highest to lowest precedence. The first binding found wins, including an
//! explicit [`BindingTarget::Unbind`] tombstone, which stops fallthrough to
//! lower-precedence contexts.

use std::collections::BTreeSet;
use std::fmt;
use std::sync::OnceLock;

use crossterm::event::{KeyCode, KeyModifiers};

use crate::action::{Action, ModalAction};
use crate::input::KeyStroke;
use crate::keymap_config::key_label;

/// Keyboard context a binding belongs to.
///
/// [`Context::Vim`] holds configurable Vim-mode overrides; the modal editing
/// keys themselves are fixed in the composer Vim state machine. `toggle_vim`
/// and `open_external_editor` have defaults in [`Context::Composer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Context {
    /// Application-wide bindings consulted last.
    Global,
    /// Composer input and history bindings.
    Composer,
    /// Transcript scrolling bindings.
    Transcript,
    /// Topmost modal dialog capture; takes precedence over every other context.
    Modal,
    /// Slash-command palette bindings.
    Palette,
    /// Fullscreen transcript search capture bindings.
    Search,
    /// Vim modal keymap overrides (motions and operators are not configurable).
    Vim,
}

impl Context {
    /// Contexts from highest to lowest precedence.
    pub const RESOLUTION_ORDER: [Context; 7] = [
        Context::Modal,
        Context::Palette,
        Context::Search,
        Context::Vim,
        Context::Composer,
        Context::Transcript,
        Context::Global,
    ];

    /// Stable string id for future keybinding configuration.
    pub const fn id(self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Composer => "composer",
            Self::Transcript => "transcript",
            Self::Modal => "modal",
            Self::Palette => "palette",
            Self::Search => "search",
            Self::Vim => "vim",
        }
    }

    /// Parse a context from its stable string id.
    pub fn from_id(id: &str) -> Option<Self> {
        Self::RESOLUTION_ORDER
            .iter()
            .copied()
            .find(|context| context.id() == id)
    }

    /// Numeric precedence where smaller values win during resolution.
    pub fn precedence(self) -> usize {
        Self::RESOLUTION_ORDER
            .iter()
            .position(|context| *context == self)
            .unwrap_or(usize::MAX)
    }
}

impl fmt::Display for Context {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.id())
    }
}

/// Result of a binding entry: run an action or explicitly unbind the key.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum BindingTarget {
    /// Run the bound action.
    Action(Action),
    /// Explicit tombstone that stops resolution at this context.
    Unbind,
}

/// One keymap entry: context, single key combination, and target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyBinding {
    /// Scope in which the key is matched.
    pub context: Context,
    /// Single key combination.
    pub key: KeyStroke,
    /// Action to run, or an explicit unbind tombstone.
    pub target: BindingTarget,
}

impl KeyBinding {
    /// Bind `key` in `context` to `action`.
    pub fn action(context: Context, key: KeyStroke, action: Action) -> Self {
        Self {
            context,
            key,
            target: BindingTarget::Action(action),
        }
    }

    /// Explicitly unbind `key` in `context`.
    pub fn unbind(context: Context, key: KeyStroke) -> Self {
        Self {
            context,
            key,
            target: BindingTarget::Unbind,
        }
    }
}

/// One scope+key entry claimed by more than one target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeymapConflict {
    /// Conflicting context.
    pub context: Context,
    /// Conflicting key combination.
    pub key: KeyStroke,
    /// Distinct conflicting targets in deterministic order.
    pub targets: Vec<BindingTarget>,
}

impl fmt::Display for KeymapConflict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} {} is bound to multiple targets: {}",
            self.context,
            key_label(self.key),
            self.targets
                .iter()
                .map(|target| match target {
                    BindingTarget::Action(action) => action.id().to_string(),
                    BindingTarget::Unbind => "unbind".to_string(),
                })
                .collect::<Vec<_>>()
                .join(", ")
        )
    }
}

/// Errors returned while building or validating a keymap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeymapError {
    /// One or more scope+key combinations have conflicting targets.
    Conflicts(Vec<KeymapConflict>),
}

impl fmt::Display for KeymapError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Conflicts(conflicts) => {
                let messages: Vec<String> = conflicts.iter().map(ToString::to_string).collect();
                f.write_str(&messages.join("; "))
            }
        }
    }
}

impl std::error::Error for KeymapError {}

/// One advisory keybinding hint advertised by a command descriptor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtensionKeybindingHint {
    /// Suggested key combination.
    pub key: KeyStroke,
    /// Slash command name invoked when the hint fires.
    pub command: String,
    /// Optional human-readable description from the command descriptor.
    pub description: Option<String>,
}

/// Editable mapping from contextual key strokes to [`Action`] values.
///
/// A keymap can hold several bindings for one action (for example aliases) and
/// explicit [`BindingTarget::Unbind`] entries that shadow lower-precedence
/// contexts. Bindings are kept unique per scope+key after validation.
///
/// Extension-advertised keybinding hints live in a secondary map that can never
/// override user-configured bindings, default bindings, explicit unbind
/// tombstones, or reserved/navigation keys.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct KeyMap {
    bindings: Vec<KeyBinding>,
    extension_hints: Vec<ExtensionKeybindingHint>,
}

impl KeyMap {
    /// Create an empty keymap.
    pub fn new() -> Self {
        Self::default()
    }

    /// Keymap with the built-in default bindings.
    pub fn default_keymap() -> Self {
        Self::from_bindings(default_bindings()).expect("default keymap has no conflicts")
    }

    /// Validate a raw binding list and build a keymap from it.
    pub fn from_bindings(
        bindings: impl IntoIterator<Item = KeyBinding>,
    ) -> Result<Self, KeymapError> {
        let raw: Vec<KeyBinding> = bindings.into_iter().collect();
        Self::validate_bindings(&raw)?;
        let mut unique: Vec<KeyBinding> = Vec::with_capacity(raw.len());
        for binding in raw {
            if !unique
                .iter()
                .any(|existing| existing.context == binding.context && existing.key == binding.key)
            {
                unique.push(binding);
            }
        }
        unique.sort_by(|a, b| {
            a.context
                .precedence()
                .cmp(&b.context.precedence())
                .then_with(|| key_label(a.key).cmp(&key_label(b.key)))
        });
        Ok(Self {
            bindings: unique,
            extension_hints: Vec::new(),
        })
    }

    /// Check for scope+key combinations bound to multiple targets.
    ///
    /// Conflicts are returned sorted by context precedence and key label so
    /// config diagnostics do not depend on declaration order.
    pub fn validate_bindings(bindings: &[KeyBinding]) -> Result<(), KeymapError> {
        let mut groups: Vec<(Context, KeyStroke, BTreeSet<BindingTarget>)> = Vec::new();
        for binding in bindings {
            if let Some((_, _, targets)) = groups
                .iter_mut()
                .find(|(context, key, _)| *context == binding.context && *key == binding.key)
            {
                targets.insert(binding.target.clone());
            } else {
                let mut targets = BTreeSet::new();
                targets.insert(binding.target.clone());
                groups.push((binding.context, binding.key, targets));
            }
        }
        let mut conflicts: Vec<KeymapConflict> = groups
            .into_iter()
            .filter(|(_, _, targets)| targets.len() > 1)
            .map(|(context, key, targets)| KeymapConflict {
                context,
                key,
                targets: targets.into_iter().collect(),
            })
            .collect();
        if conflicts.is_empty() {
            return Ok(());
        }
        conflicts.sort_by(|a, b| {
            a.context
                .precedence()
                .cmp(&b.context.precedence())
                .then_with(|| key_label(a.key).cmp(&key_label(b.key)))
        });
        Err(KeymapError::Conflicts(conflicts))
    }

    /// Check this keymap's invariant; an edited keymap is always valid.
    pub fn validate(&self) -> Result<(), KeymapError> {
        Self::validate_bindings(&self.bindings)
    }

    /// Insert an action binding, failing without mutation on a conflict.
    pub fn bind(
        &mut self,
        context: Context,
        key: KeyStroke,
        action: Action,
    ) -> Result<(), KeymapError> {
        self.insert(KeyBinding::action(context, key, action))
    }

    /// Insert a raw binding, failing without mutation on a conflict.
    pub fn insert(&mut self, binding: KeyBinding) -> Result<(), KeymapError> {
        if let Some(existing) = self
            .bindings
            .iter()
            .find(|item| item.context == binding.context && item.key == binding.key)
        {
            if existing.target == binding.target {
                return Ok(());
            }
            let targets = [existing.target.clone(), binding.target]
                .into_iter()
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            return Err(KeymapError::Conflicts(vec![KeymapConflict {
                context: binding.context,
                key: binding.key,
                targets,
            }]));
        }
        self.bindings.push(binding);
        Ok(())
    }

    /// Replace any binding at `context`+`key`, returning the prior target.
    pub fn set_binding(
        &mut self,
        context: Context,
        key: KeyStroke,
        target: BindingTarget,
    ) -> Option<BindingTarget> {
        if let Some(existing) = self
            .bindings
            .iter_mut()
            .find(|item| item.context == context && item.key == key)
        {
            let previous = std::mem::replace(&mut existing.target, target);
            return Some(previous);
        }
        self.bindings.push(KeyBinding {
            context,
            key,
            target,
        });
        None
    }

    /// Replace the binding at `context`+`key` with an explicit unbind tombstone.
    pub fn unbind(&mut self, context: Context, key: KeyStroke) -> Option<BindingTarget> {
        self.set_binding(context, key, BindingTarget::Unbind)
    }

    /// Remove the binding entry at `context`+`key` entirely.
    pub fn clear_binding(&mut self, context: Context, key: KeyStroke) -> Option<KeyBinding> {
        let index = self
            .bindings
            .iter()
            .position(|item| item.context == context && item.key == key)?;
        Some(self.bindings.remove(index))
    }

    /// All bindings in deterministic order.
    pub fn bindings(&self) -> &[KeyBinding] {
        &self.bindings
    }

    /// Every binding targeting `action`, in deterministic order.
    pub fn bindings_for_action<'a>(
        &'a self,
        action: Action,
    ) -> impl Iterator<Item = &'a KeyBinding> + 'a {
        self.bindings.iter().filter(move |binding| {
            matches!(&binding.target, BindingTarget::Action(bound) if *bound == action)
        })
    }

    /// Every binding in `context`, in deterministic order.
    pub fn bindings_in_context<'a>(
        &'a self,
        context: Context,
    ) -> impl Iterator<Item = &'a KeyBinding> + 'a {
        self.bindings
            .iter()
            .filter(move |binding| binding.context == context)
    }

    /// Binding target recorded for `context`+`key`.
    pub fn binding(&self, context: Context, key: KeyStroke) -> Option<BindingTarget> {
        self.bindings
            .iter()
            .find(|binding| binding.context == context && binding.key == key)
            .map(|binding| binding.target.clone())
    }

    /// Action bound at `context`+`key`; explicit unbinders return `None`.
    pub fn action(&self, context: Context, key: KeyStroke) -> Option<Action> {
        match self.binding(context, key) {
            Some(BindingTarget::Action(action)) => Some(action),
            Some(BindingTarget::Unbind) | None => None,
        }
    }

    /// Register an advisory extension keybinding hint for `command`.
    ///
    /// Returns `false` without mutating when `command` is blank, `key` is
    /// reserved/built-in navigation, `key` is already bound (including explicit
    /// unbind tombstones) in any context, or an earlier extension hint already
    /// claimed `key`. Blank descriptions normalize to `None`.
    pub fn register_extension_hint(
        &mut self,
        key: KeyStroke,
        command: impl Into<String>,
        description: Option<String>,
    ) -> bool {
        let command = command.into();
        let trimmed = command.trim();
        if trimmed.is_empty() || is_protected_hint_key(key) {
            return false;
        }
        if self.bindings.iter().any(|binding| binding.key == key) {
            return false;
        }
        if self.extension_hints.iter().any(|hint| hint.key == key) {
            return false;
        }
        let description = description
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_string);
        self.extension_hints.push(ExtensionKeybindingHint {
            key,
            command: trimmed.to_string(),
            description,
        });
        true
    }

    /// Remove all advisory extension keybinding hints.
    pub fn clear_extension_hints(&mut self) {
        self.extension_hints.clear();
    }

    /// Registered advisory extension keybinding hints in registration order.
    pub fn extension_hints(&self) -> &[ExtensionKeybindingHint] {
        &self.extension_hints
    }

    /// Resolve `key` across `active_contexts` by context precedence.
    ///
    /// The first active context with an entry for `key` decides the result.
    /// An explicit unbind returns `None` and stops fallthrough. Advisory
    /// extension hints are consulted only as a last resort when
    /// `active_contexts` contains [`Context::Global`] and no binding matched.
    pub fn resolve(&self, active_contexts: &[Context], key: KeyStroke) -> Option<Action> {
        self.resolve_inner(active_contexts, key, true)
    }

    /// Resolve `key` strictly within [`Context::Modal`] into a typed
    /// [`ModalAction`]. Non-modal actions cannot be returned from this method.
    pub fn resolve_modal(&self, key: KeyStroke) -> Option<ModalAction> {
        self.resolve(&[Context::Modal], key)
            .and_then(|action| ModalAction::from_action(&action))
    }

    /// Resolve `key` across `active_contexts` ignoring advisory extension
    /// keybinding hints (used while typing inside search or Vim insert mode).
    pub fn resolve_without_extension_hints(
        &self,
        active_contexts: &[Context],
        key: KeyStroke,
    ) -> Option<Action> {
        self.resolve_inner(active_contexts, key, false)
    }

    fn resolve_inner(
        &self,
        active_contexts: &[Context],
        key: KeyStroke,
        include_hints: bool,
    ) -> Option<Action> {
        for context in Context::RESOLUTION_ORDER {
            if !active_contexts.contains(&context) {
                continue;
            }
            match self.binding(context, key) {
                Some(BindingTarget::Action(action)) => return Some(action),
                Some(BindingTarget::Unbind) => return None,
                None => {}
            }
        }
        if include_hints
            && active_contexts.contains(&Context::Global)
            && !is_protected_hint_key(key)
            && !self.bindings.iter().any(|binding| binding.key == key)
            && let Some(hint) = self.extension_hints.iter().find(|hint| hint.key == key)
        {
            return Some(Action::RunCommand(hint.command.clone()));
        }
        None
    }
}

/// Keys that advisory extension hints may never claim.
fn is_protected_hint_key(key: KeyStroke) -> bool {
    if crate::keymap_config::is_reserved_key(key) {
        return true;
    }
    if let KeyCode::Char(_) = key.code {
        let has_chord_modifier = key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER);
        if !has_chord_modifier {
            return true;
        }
    }
    matches!(
        key.code,
        KeyCode::Esc
            | KeyCode::Enter
            | KeyCode::Tab
            | KeyCode::BackTab
            | KeyCode::Backspace
            | KeyCode::Delete
            | KeyCode::Insert
            | KeyCode::Up
            | KeyCode::Down
            | KeyCode::Left
            | KeyCode::Right
            | KeyCode::Home
            | KeyCode::End
            | KeyCode::PageUp
            | KeyCode::PageDown
    )
}

/// Built-in default bindings.
pub fn default_bindings() -> Vec<KeyBinding> {
    let none = KeyModifiers::NONE;
    let ctrl = KeyModifiers::CONTROL;
    let alt = KeyModifiers::ALT;
    let mut bindings = vec![
        // Global bindings.
        KeyBinding::action(
            Context::Global,
            KeyStroke::new(KeyCode::Esc, none),
            Action::Cancel,
        ),
        KeyBinding::action(
            Context::Global,
            KeyStroke::new(KeyCode::Char('c'), ctrl),
            Action::ClearOrQuit,
        ),
        KeyBinding::action(
            Context::Global,
            KeyStroke::new(KeyCode::Char('d'), ctrl),
            Action::Quit,
        ),
        KeyBinding::action(
            Context::Global,
            KeyStroke::new(KeyCode::Char('o'), ctrl),
            Action::ToggleTools,
        ),
        // Alt+O is already bound to ToggleChildPanel, so per-cell disclosure
        // uses the free Alt+E binding.
        KeyBinding::action(
            Context::Global,
            KeyStroke::new(KeyCode::Char('e'), alt),
            Action::ToggleFocusedCell,
        ),
        KeyBinding::action(
            Context::Global,
            KeyStroke::new(KeyCode::Char('i'), alt),
            Action::InspectToolArtifact,
        ),
        KeyBinding::action(
            Context::Global,
            KeyStroke::new(KeyCode::Char('t'), ctrl),
            Action::ToggleThinking,
        ),
        KeyBinding::action(
            Context::Global,
            KeyStroke::new(KeyCode::Char('t'), alt),
            Action::OpenTranscriptPager,
        ),
        KeyBinding::action(
            Context::Global,
            KeyStroke::new(KeyCode::Char('z'), ctrl),
            Action::Suspend,
        ),
        KeyBinding::action(
            Context::Global,
            KeyStroke::new(KeyCode::Char('?'), ctrl),
            Action::Help,
        ),
        KeyBinding::action(
            Context::Global,
            KeyStroke::new(KeyCode::Char('/'), ctrl),
            Action::Help,
        ),
        KeyBinding::action(
            Context::Global,
            KeyStroke::new(KeyCode::F(1), none),
            Action::Help,
        ),
        // Ctrl+O already toggles expanded tool output, so the child-session
        // panel uses the free Alt+O binding.
        KeyBinding::action(
            Context::Global,
            KeyStroke::new(KeyCode::Char('o'), alt),
            Action::ToggleChildPanel,
        ),
        KeyBinding::action(
            Context::Global,
            KeyStroke::new(KeyCode::Char('O'), alt | KeyModifiers::SHIFT),
            Action::PromoteSidePanel,
        ),
        KeyBinding::action(
            Context::Global,
            KeyStroke::new(KeyCode::Char('a'), alt),
            Action::JumpPendingApproval,
        ),
        KeyBinding::action(
            Context::Global,
            KeyStroke::new(KeyCode::Char('k'), alt),
            Action::OpenTasks,
        ),
        // F9 avoids Alt/Option meta-key pitfalls on default macOS terminals
        // and stays clear of F1-F8 bindings.
        KeyBinding::action(
            Context::Global,
            KeyStroke::new(KeyCode::F(9), none),
            Action::ToggleAgentStrip,
        ),
        KeyBinding::action(
            Context::Global,
            KeyStroke::new(KeyCode::Char('f'), ctrl),
            Action::FindInTranscript,
        ),
        KeyBinding::action(
            Context::Global,
            KeyStroke::new(KeyCode::Char('n'), ctrl),
            Action::NewTab,
        ),
        // Ctrl+W is owned by the composer editor's kill-previous-word action,
        // so closing the active tab uses the free Alt+W binding.
        KeyBinding::action(
            Context::Global,
            KeyStroke::new(KeyCode::Char('w'), alt),
            Action::CloseTab,
        ),
        KeyBinding::action(
            Context::Global,
            KeyStroke::new(KeyCode::Right, alt),
            Action::NextTab,
        ),
        KeyBinding::action(
            Context::Global,
            KeyStroke::new(KeyCode::Left, alt),
            Action::PreviousTab,
        ),
        KeyBinding::action(
            Context::Global,
            KeyStroke::new(KeyCode::Char('1'), alt),
            Action::SelectTab(0),
        ),
        KeyBinding::action(
            Context::Global,
            KeyStroke::new(KeyCode::Char('2'), alt),
            Action::SelectTab(1),
        ),
        KeyBinding::action(
            Context::Global,
            KeyStroke::new(KeyCode::Char('3'), alt),
            Action::SelectTab(2),
        ),
        KeyBinding::action(
            Context::Global,
            KeyStroke::new(KeyCode::Char('4'), alt),
            Action::SelectTab(3),
        ),
        KeyBinding::action(
            Context::Global,
            KeyStroke::new(KeyCode::Char('5'), alt),
            Action::SelectTab(4),
        ),
        KeyBinding::action(
            Context::Global,
            KeyStroke::new(KeyCode::Char('6'), alt),
            Action::SelectTab(5),
        ),
        KeyBinding::action(
            Context::Global,
            KeyStroke::new(KeyCode::Char('7'), alt),
            Action::SelectTab(6),
        ),
        KeyBinding::action(
            Context::Global,
            KeyStroke::new(KeyCode::Char('8'), alt),
            Action::SelectTab(7),
        ),
        KeyBinding::action(
            Context::Global,
            KeyStroke::new(KeyCode::Char('9'), alt),
            Action::SelectTab(8),
        ),
        // Search capture bindings.
        KeyBinding::action(
            Context::Search,
            KeyStroke::new(KeyCode::Enter, none),
            Action::FindNext,
        ),
        KeyBinding::action(
            Context::Search,
            KeyStroke::new(KeyCode::Enter, KeyModifiers::SHIFT),
            Action::FindPrevious,
        ),
        KeyBinding::action(
            Context::Search,
            KeyStroke::new(KeyCode::BackTab, none),
            Action::FindPrevious,
        ),
        KeyBinding::action(
            Context::Search,
            KeyStroke::new(KeyCode::Up, none),
            Action::FindPrevious,
        ),
        KeyBinding::action(
            Context::Search,
            KeyStroke::new(KeyCode::Down, none),
            Action::FindNext,
        ),
        // Composer bindings.
        KeyBinding::action(
            Context::Composer,
            KeyStroke::new(KeyCode::Enter, none),
            Action::Submit,
        ),
        KeyBinding::action(
            Context::Composer,
            KeyStroke::new(KeyCode::Enter, alt),
            Action::FollowUp,
        ),
        KeyBinding::action(
            Context::Composer,
            KeyStroke::new(KeyCode::Enter, KeyModifiers::SHIFT),
            Action::Newline,
        ),
        KeyBinding::action(
            Context::Composer,
            KeyStroke::new(KeyCode::Char('j'), ctrl),
            Action::Newline,
        ),
        KeyBinding::action(
            Context::Composer,
            KeyStroke::new(KeyCode::Up, none),
            Action::HistoryPrev,
        ),
        KeyBinding::action(
            Context::Composer,
            KeyStroke::new(KeyCode::Up, alt),
            Action::DequeueLastInput,
        ),
        KeyBinding::action(
            Context::Composer,
            KeyStroke::new(KeyCode::Down, none),
            Action::HistoryNext,
        ),
        KeyBinding::action(
            Context::Composer,
            KeyStroke::new(KeyCode::Char('r'), ctrl),
            Action::HistorySearch,
        ),
        KeyBinding::action(
            Context::Composer,
            KeyStroke::new(KeyCode::Backspace, alt),
            Action::RemoveLastAttachment,
        ),
        KeyBinding::action(
            Context::Composer,
            KeyStroke::new(KeyCode::Char('v'), ctrl),
            Action::PasteClipboardImage,
        ),
        KeyBinding::action(
            Context::Composer,
            KeyStroke::new(KeyCode::Tab, none),
            Action::Complete,
        ),
        KeyBinding::action(
            Context::Composer,
            KeyStroke::new(KeyCode::Char('v'), alt),
            Action::ToggleVim,
        ),
        KeyBinding::action(
            Context::Composer,
            KeyStroke::new(KeyCode::Char('g'), ctrl),
            Action::OpenExternalEditor,
        ),
        KeyBinding::action(
            Context::Composer,
            KeyStroke::new(KeyCode::BackTab, none),
            Action::CyclePermissionMode,
        ),
        // Transcript bindings.
        KeyBinding::action(
            Context::Transcript,
            KeyStroke::new(KeyCode::PageUp, none),
            Action::ScrollUp,
        ),
        KeyBinding::action(
            Context::Transcript,
            KeyStroke::new(KeyCode::PageDown, none),
            Action::ScrollDown,
        ),
        KeyBinding::action(
            Context::Transcript,
            KeyStroke::new(KeyCode::Home, none),
            Action::ScrollTop,
        ),
        KeyBinding::action(
            Context::Transcript,
            KeyStroke::new(KeyCode::End, none),
            Action::ScrollBottom,
        ),
        KeyBinding::action(
            Context::Transcript,
            KeyStroke::new(KeyCode::F(2), none),
            Action::EnterSelectMode,
        ),
        KeyBinding::action(
            Context::Transcript,
            KeyStroke::new(KeyCode::F(4), none),
            Action::CopySelection,
        ),
        // Palette bindings.
        KeyBinding::action(
            Context::Palette,
            KeyStroke::new(KeyCode::Up, none),
            Action::PalettePrev,
        ),
        KeyBinding::action(
            Context::Palette,
            KeyStroke::new(KeyCode::Down, none),
            Action::PaletteNext,
        ),
        KeyBinding::action(
            Context::Palette,
            KeyStroke::new(KeyCode::PageUp, none),
            Action::ScrollUp,
        ),
        KeyBinding::action(
            Context::Palette,
            KeyStroke::new(KeyCode::PageDown, none),
            Action::ScrollDown,
        ),
        KeyBinding::action(
            Context::Palette,
            KeyStroke::new(KeyCode::Tab, none),
            Action::PaletteAccept,
        ),
        KeyBinding::action(
            Context::Palette,
            KeyStroke::new(KeyCode::Enter, none),
            Action::PaletteAccept,
        ),
        KeyBinding::action(
            Context::Palette,
            KeyStroke::new(KeyCode::Enter, ctrl),
            Action::PaletteAccept,
        ),
        KeyBinding::action(
            Context::Palette,
            KeyStroke::new(KeyCode::Esc, none),
            Action::PaletteDismiss,
        ),
        // Modal bindings.
        KeyBinding::action(
            Context::Modal,
            KeyStroke::new(KeyCode::Esc, none),
            Action::ModalCancel,
        ),
        KeyBinding::action(
            Context::Modal,
            KeyStroke::new(KeyCode::Char('c'), ctrl),
            Action::ModalCancel,
        ),
        KeyBinding::action(
            Context::Modal,
            KeyStroke::new(KeyCode::Enter, none),
            Action::ModalConfirm,
        ),
        KeyBinding::action(
            Context::Modal,
            KeyStroke::new(KeyCode::Enter, alt),
            Action::ModalNewline,
        ),
        KeyBinding::action(
            Context::Modal,
            KeyStroke::new(KeyCode::Up, none),
            Action::ModalUp,
        ),
        KeyBinding::action(
            Context::Modal,
            KeyStroke::new(KeyCode::Down, none),
            Action::ModalDown,
        ),
        KeyBinding::action(
            Context::Modal,
            KeyStroke::new(KeyCode::Left, none),
            Action::ModalPrev,
        ),
        KeyBinding::action(
            Context::Modal,
            KeyStroke::new(KeyCode::Right, none),
            Action::ModalNext,
        ),
        KeyBinding::action(
            Context::Modal,
            KeyStroke::new(KeyCode::BackTab, none),
            Action::ModalPrev,
        ),
        KeyBinding::action(
            Context::Modal,
            KeyStroke::new(KeyCode::Tab, none),
            Action::ModalNext,
        ),
        KeyBinding::action(
            Context::Modal,
            KeyStroke::new(KeyCode::PageUp, none),
            Action::ModalPageUp,
        ),
        KeyBinding::action(
            Context::Modal,
            KeyStroke::new(KeyCode::PageDown, none),
            Action::ModalPageDown,
        ),
        KeyBinding::action(
            Context::Modal,
            KeyStroke::new(KeyCode::Home, none),
            Action::ModalTop,
        ),
        KeyBinding::action(
            Context::Modal,
            KeyStroke::new(KeyCode::End, none),
            Action::ModalBottom,
        ),
    ];
    bindings.sort_by(|a, b| {
        a.context
            .precedence()
            .cmp(&b.context.precedence())
            .then_with(|| key_label(a.key).cmp(&key_label(b.key)))
    });
    bindings
}

/// Built-in default keymap.
pub fn default_keymap() -> KeyMap {
    KeyMap::default_keymap()
}

/// Shared default keymap used by the compatibility `default_action` wrapper.
pub(crate) fn default_keymap_ref() -> &'static KeyMap {
    static KEYMAP: OnceLock<KeyMap> = OnceLock::new();
    KEYMAP.get_or_init(default_keymap)
}
