//! Terminal input conversion and the default keymap.

use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};

use crate::action::Action;
use crate::keymap::{Context, default_keymap_ref};

/// A key press reduced to the code and modifiers the UI cares about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct KeyStroke {
    /// The key that was pressed.
    pub code: KeyCode,
    /// Modifier keys held with the key.
    pub modifiers: KeyModifiers,
}

/// Alias matching the terminal-facing naming used by the app layer.
pub type TermKey = KeyStroke;

impl KeyStroke {
    /// Create a key stroke from a key code and modifiers.
    pub const fn new(code: KeyCode, modifiers: KeyModifiers) -> Self {
        Self { code, modifiers }
    }

    /// Create an unmodified character key stroke.
    pub const fn char(ch: char) -> Self {
        Self::new(KeyCode::Char(ch), KeyModifiers::NONE)
    }

    /// Create a Ctrl+character key stroke.
    pub const fn ctrl(ch: char) -> Self {
        Self::new(KeyCode::Char(ch), KeyModifiers::CONTROL)
    }

    /// Create an Alt+character key stroke.
    pub const fn alt(ch: char) -> Self {
        Self::new(KeyCode::Char(ch), KeyModifiers::ALT)
    }

    /// Whether the key is a character key.
    pub fn is_char(&self) -> bool {
        matches!(self.code, KeyCode::Char(_))
    }

    /// Whether Ctrl is held.
    pub fn is_ctrl(&self) -> bool {
        self.modifiers.contains(KeyModifiers::CONTROL)
    }
}

/// Mouse button reported by a terminal mouse event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MouseButton {
    /// Left button.
    Left,
    /// Middle button.
    Middle,
    /// Right button.
    Right,
}

/// Mouse action reduced to the events the UI cares about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MouseAction {
    /// A button was pressed.
    Down(MouseButton),
    /// A button was released.
    Up(MouseButton),
    /// A button was dragged while held.
    Drag(MouseButton),
    /// Pointer movement without a held button.
    Moved,
    /// Wheel scrolled up.
    ScrollUp,
    /// Wheel scrolled down.
    ScrollDown,
    /// Wheel scrolled left.
    ScrollLeft,
    /// Wheel scrolled right.
    ScrollRight,
}

/// Mouse event in zero-based terminal cell coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MouseInput {
    /// Mouse action and button.
    pub action: MouseAction,
    /// Zero-based column.
    pub column: u16,
    /// Zero-based row.
    pub row: u16,
    /// Modifier keys held during the event.
    pub modifiers: KeyModifiers,
}

/// Input normalized from terminal events before reaching the app state machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TermInput {
    /// A key press or key repeat.
    Key(KeyStroke),
    /// A mouse event received while mouse reporting is captured.
    Mouse(MouseInput),
    /// Text delivered through bracketed paste.
    Paste(String),
    /// Terminal size change in columns and rows.
    Resize {
        /// New terminal width in columns.
        width: u16,
        /// New terminal height in rows.
        height: u16,
    },
    /// Terminal window gained focus.
    FocusGained,
    /// Terminal window lost focus.
    FocusLost,
}

/// Convert a crossterm event into a terminal input.
///
/// Key releases are ignored, key repeats are treated as presses, and mouse
/// events carry their action, position, and modifiers into the app layer where
/// fullscreen mode decides whether to use them.
pub fn convert_event(event: Event) -> Option<TermInput> {
    match event {
        Event::Key(key) => match key.kind {
            KeyEventKind::Press | KeyEventKind::Repeat => {
                let mut modifiers = key.modifiers;
                if key.code == KeyCode::BackTab {
                    // Crossterm reports CSI Z as BackTab+SHIFT; canonical
                    // BackTab has no Shift modifier so keymaps match real
                    // terminals and test key strokes identically.
                    modifiers.remove(KeyModifiers::SHIFT);
                }
                Some(TermInput::Key(KeyStroke::new(key.code, modifiers)))
            }
            KeyEventKind::Release => None,
        },
        Event::Paste(text) => Some(TermInput::Paste(text)),
        Event::Resize(width, height) => Some(TermInput::Resize { width, height }),
        Event::FocusGained => Some(TermInput::FocusGained),
        Event::FocusLost => Some(TermInput::FocusLost),
        Event::Mouse(mouse) => convert_mouse_kind(mouse.kind).map(|action| {
            TermInput::Mouse(MouseInput {
                action,
                column: mouse.column,
                row: mouse.row,
                modifiers: mouse.modifiers,
            })
        }),
    }
}

fn convert_mouse_kind(kind: crossterm::event::MouseEventKind) -> Option<MouseAction> {
    use crossterm::event::MouseEventKind as CKind;
    match kind {
        CKind::Down(button) => Some(MouseAction::Down(convert_mouse_button(button))),
        CKind::Up(button) => Some(MouseAction::Up(convert_mouse_button(button))),
        CKind::Drag(button) => Some(MouseAction::Drag(convert_mouse_button(button))),
        // Ignore hover motion so moving the cursor does not schedule full-frame redraws.
        CKind::Moved => None,
        CKind::ScrollUp => Some(MouseAction::ScrollUp),
        CKind::ScrollDown => Some(MouseAction::ScrollDown),
        CKind::ScrollLeft => Some(MouseAction::ScrollLeft),
        CKind::ScrollRight => Some(MouseAction::ScrollRight),
    }
}

fn convert_mouse_button(button: crossterm::event::MouseButton) -> MouseButton {
    use crossterm::event::MouseButton as CButton;
    match button {
        CButton::Left => MouseButton::Left,
        CButton::Middle => MouseButton::Middle,
        CButton::Right => MouseButton::Right,
    }
}

/// Legacy semantic action enum kept for API compatibility.
///
/// New code resolves [`Action`] values through [`crate::keymap::KeyMap`];
/// context-specific actions such as palette and modal navigation have no
/// [`KeyAction`] counterpart.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KeyAction {
    /// Submit the current composer content.
    Submit,
    /// Queue a follow-up message while an agent turn is active.
    FollowUp,
    /// Cancel the active turn or close the current overlay.
    Cancel,
    /// Clear composer input, or quit when the composer is empty.
    ClearOrQuit,
    /// Quit the application.
    Quit,
    /// Scroll the transcript up.
    ScrollUp,
    /// Scroll the transcript down.
    ScrollDown,
    /// Scroll to the top of the transcript.
    ScrollTop,
    /// Scroll to the bottom of the transcript.
    ScrollBottom,
    /// Recall the previous composer history entry.
    HistoryPrev,
    /// Recall the next composer history entry.
    HistoryNext,
    /// Complete the current token or path.
    Complete,
    /// Toggle the tool output visibility.
    ToggleTools,
    /// Toggle the thinking block visibility.
    ToggleThinking,
    /// Show keybinding help.
    Help,
    /// Suspend the TUI and hand control back to the shell.
    Suspend,
}

impl From<KeyAction> for Action {
    fn from(action: KeyAction) -> Self {
        match action {
            KeyAction::Submit => Action::Submit,
            KeyAction::FollowUp => Action::FollowUp,
            KeyAction::Cancel => Action::Cancel,
            KeyAction::ClearOrQuit => Action::ClearOrQuit,
            KeyAction::Quit => Action::Quit,
            KeyAction::ScrollUp => Action::ScrollUp,
            KeyAction::ScrollDown => Action::ScrollDown,
            KeyAction::ScrollTop => Action::ScrollTop,
            KeyAction::ScrollBottom => Action::ScrollBottom,
            KeyAction::HistoryPrev => Action::HistoryPrev,
            KeyAction::HistoryNext => Action::HistoryNext,
            KeyAction::Complete => Action::Complete,
            KeyAction::ToggleTools => Action::ToggleTools,
            KeyAction::ToggleThinking => Action::ToggleThinking,
            KeyAction::Help => Action::Help,
            KeyAction::Suspend => Action::Suspend,
        }
    }
}

impl KeyAction {
    /// Map a named [`Action`] back to its compatibility enum, if it has one.
    pub fn from_action(action: Action) -> Option<Self> {
        match action {
            Action::Submit => Some(Self::Submit),
            Action::FollowUp => Some(Self::FollowUp),
            Action::Cancel => Some(Self::Cancel),
            Action::ClearOrQuit => Some(Self::ClearOrQuit),
            Action::Quit => Some(Self::Quit),
            Action::ScrollUp => Some(Self::ScrollUp),
            Action::ScrollDown => Some(Self::ScrollDown),
            Action::ScrollTop => Some(Self::ScrollTop),
            Action::ScrollBottom => Some(Self::ScrollBottom),
            Action::HistoryPrev => Some(Self::HistoryPrev),
            Action::HistoryNext => Some(Self::HistoryNext),
            Action::Complete => Some(Self::Complete),
            Action::ToggleTools => Some(Self::ToggleTools),
            Action::ToggleThinking => Some(Self::ToggleThinking),
            Action::Help => Some(Self::Help),
            Action::Suspend => Some(Self::Suspend),
            _ => None,
        }
    }
}

/// Contexts consulted by the compatibility [`default_action`] lookup.
pub(crate) const DEFAULT_LOOKUP_CONTEXTS: [Context; 3] =
    [Context::Composer, Context::Transcript, Context::Global];

/// Map a key stroke to its default legacy semantic action.
///
/// Compatibility wrapper over the context-aware default keymap. It resolves
/// against the composer, transcript, and global contexts only; palette and
/// modal keys are handled by their own context handlers.
pub fn default_action(key: KeyStroke) -> Option<KeyAction> {
    let action = default_keymap_ref().resolve(&DEFAULT_LOOKUP_CONTEXTS, key)?;
    KeyAction::from_action(action)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyEvent;

    fn key_event(code: KeyCode, modifiers: KeyModifiers, kind: KeyEventKind) -> Event {
        Event::Key(KeyEvent::new_with_kind(code, modifiers, kind))
    }

    #[test]
    fn keystroke_helpers() {
        assert_eq!(
            KeyStroke::char('a'),
            KeyStroke::new(KeyCode::Char('a'), KeyModifiers::NONE)
        );
        assert_eq!(
            KeyStroke::ctrl('c'),
            KeyStroke::new(KeyCode::Char('c'), KeyModifiers::CONTROL)
        );
        assert_eq!(
            KeyStroke::alt('x'),
            KeyStroke::new(KeyCode::Char('x'), KeyModifiers::ALT)
        );
        assert!(KeyStroke::char('a').is_char());
        assert!(!KeyStroke::new(KeyCode::Esc, KeyModifiers::NONE).is_char());
        assert!(KeyStroke::ctrl('d').is_ctrl());
        assert!(!KeyStroke::char('d').is_ctrl());
    }

    #[test]
    fn converts_key_press_and_repeat_but_ignores_release() {
        let press = key_event(KeyCode::Char('a'), KeyModifiers::NONE, KeyEventKind::Press);
        assert_eq!(
            convert_event(press),
            Some(TermInput::Key(KeyStroke::char('a')))
        );

        let repeat = key_event(
            KeyCode::Char('a'),
            KeyModifiers::SHIFT,
            KeyEventKind::Repeat,
        );
        assert_eq!(
            convert_event(repeat),
            Some(TermInput::Key(KeyStroke::new(
                KeyCode::Char('a'),
                KeyModifiers::SHIFT
            )))
        );

        let release = key_event(
            KeyCode::Char('a'),
            KeyModifiers::NONE,
            KeyEventKind::Release,
        );
        assert_eq!(convert_event(release), None);
    }

    #[test]
    fn converts_paste_resize_focus_and_mouse() {
        assert_eq!(
            convert_event(Event::Paste("hello".into())),
            Some(TermInput::Paste("hello".into()))
        );
        assert_eq!(
            convert_event(Event::Resize(80, 24)),
            Some(TermInput::Resize {
                width: 80,
                height: 24
            })
        );
        assert_eq!(
            convert_event(Event::FocusGained),
            Some(TermInput::FocusGained)
        );
        assert_eq!(convert_event(Event::FocusLost), Some(TermInput::FocusLost));

        let mouse = Event::Mouse(crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column: 1,
            row: 2,
            modifiers: KeyModifiers::SHIFT,
        });
        assert_eq!(
            convert_event(mouse),
            Some(TermInput::Mouse(MouseInput {
                action: MouseAction::Down(MouseButton::Left),
                column: 1,
                row: 2,
                modifiers: KeyModifiers::SHIFT,
            }))
        );
    }

    #[test]
    fn converts_all_mouse_actions_and_buttons() {
        use crossterm::event::{MouseButton as CButton, MouseEvent, MouseEventKind as CKind};
        let cases = [
            (
                CKind::Down(CButton::Middle),
                MouseAction::Down(MouseButton::Middle),
            ),
            (
                CKind::Up(CButton::Right),
                MouseAction::Up(MouseButton::Right),
            ),
            (
                CKind::Drag(CButton::Left),
                MouseAction::Drag(MouseButton::Left),
            ),
            (CKind::ScrollUp, MouseAction::ScrollUp),
            (CKind::ScrollDown, MouseAction::ScrollDown),
            (CKind::ScrollLeft, MouseAction::ScrollLeft),
            (CKind::ScrollRight, MouseAction::ScrollRight),
        ];
        for (kind, action) in cases {
            let event = Event::Mouse(MouseEvent {
                kind,
                column: 12,
                row: 7,
                modifiers: KeyModifiers::CONTROL,
            });
            assert_eq!(
                convert_event(event),
                Some(TermInput::Mouse(MouseInput {
                    action,
                    column: 12,
                    row: 7,
                    modifiers: KeyModifiers::CONTROL,
                }))
            );
        }
    }

    #[test]
    fn drops_mouse_moved_events() {
        use crossterm::event::{MouseEvent, MouseEventKind as CKind};
        let event = Event::Mouse(MouseEvent {
            kind: CKind::Moved,
            column: 4,
            row: 9,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(convert_event(event), None);
    }

    #[test]
    fn backtab_strips_crossterm_shift_modifier() {
        let event = key_event(KeyCode::BackTab, KeyModifiers::SHIFT, KeyEventKind::Press);
        assert_eq!(
            convert_event(event),
            Some(TermInput::Key(KeyStroke::new(
                KeyCode::BackTab,
                KeyModifiers::NONE
            )))
        );
        let event = key_event(
            KeyCode::BackTab,
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            KeyEventKind::Press,
        );
        assert_eq!(
            convert_event(event),
            Some(TermInput::Key(KeyStroke::new(
                KeyCode::BackTab,
                KeyModifiers::CONTROL
            )))
        );
    }

    #[test]
    fn default_keymap() {
        let enter = KeyStroke::new(KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(default_action(enter), Some(KeyAction::Submit));
        let alt_enter = KeyStroke::new(KeyCode::Enter, KeyModifiers::ALT);
        assert_eq!(default_action(alt_enter), Some(KeyAction::FollowUp));
        assert_eq!(
            default_action(KeyStroke::new(KeyCode::Esc, KeyModifiers::NONE)),
            Some(KeyAction::Cancel)
        );
        assert_eq!(
            default_action(KeyStroke::ctrl('c')),
            Some(KeyAction::ClearOrQuit)
        );
        assert_eq!(default_action(KeyStroke::ctrl('d')), Some(KeyAction::Quit));
        assert_eq!(
            default_action(KeyStroke::new(KeyCode::PageUp, KeyModifiers::NONE)),
            Some(KeyAction::ScrollUp)
        );
        assert_eq!(
            default_action(KeyStroke::new(KeyCode::PageDown, KeyModifiers::NONE)),
            Some(KeyAction::ScrollDown)
        );
        assert_eq!(
            default_action(KeyStroke::new(KeyCode::Home, KeyModifiers::NONE)),
            Some(KeyAction::ScrollTop)
        );
        assert_eq!(
            default_action(KeyStroke::new(KeyCode::End, KeyModifiers::NONE)),
            Some(KeyAction::ScrollBottom)
        );
        assert_eq!(
            default_action(KeyStroke::new(KeyCode::Up, KeyModifiers::NONE)),
            Some(KeyAction::HistoryPrev)
        );
        assert_eq!(
            default_action(KeyStroke::new(KeyCode::Down, KeyModifiers::NONE)),
            Some(KeyAction::HistoryNext)
        );
        assert_eq!(
            default_action(KeyStroke::new(KeyCode::Tab, KeyModifiers::NONE)),
            Some(KeyAction::Complete)
        );
        assert_eq!(
            default_action(KeyStroke::ctrl('o')),
            Some(KeyAction::ToggleTools)
        );
        assert_eq!(
            default_action(KeyStroke::ctrl('t')),
            Some(KeyAction::ToggleThinking)
        );
        assert_eq!(
            default_action(KeyStroke::ctrl('z')),
            Some(KeyAction::Suspend)
        );
        assert_eq!(
            default_action(KeyStroke::new(KeyCode::F(1), KeyModifiers::NONE)),
            Some(KeyAction::Help)
        );
        assert_eq!(default_action(KeyStroke::ctrl('?')), Some(KeyAction::Help));
    }

    #[test]
    fn non_matching_keys_are_unmapped() {
        assert_eq!(default_action(KeyStroke::char('?')), None);
        assert_eq!(default_action(KeyStroke::char('a')), None);
        assert_eq!(default_action(KeyStroke::ctrl('x')), None);
        assert_eq!(
            default_action(KeyStroke::new(KeyCode::Backspace, KeyModifiers::NONE)),
            None
        );
        assert_eq!(
            default_action(KeyStroke::new(KeyCode::F(2), KeyModifiers::NONE)),
            None
        );
    }
}
