//! Adapter from winit input events to `au-input` encodings.

use au_input::{Key, KeyModes, Modifiers, NamedKey};
use winit::event::{ElementState, KeyEvent, MouseButton};
use winit::keyboard::{Key as WinitKey, ModifiersState, NamedKey as WinitNamed};

/// Editing shortcut handled by the terminal itself (not sent to the PTY).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Shortcut {
    /// Copy the active selection to the clipboard (Ctrl+Shift+C / Cmd+C).
    Copy,
    /// Paste the clipboard into the PTY (Ctrl+Shift+V / Cmd+V).
    Paste,
    /// Open a new tab in this window (Ctrl+Shift+T / Cmd+T).
    NewTab,
    /// Close the active tab, closing the window if it was the last one
    /// (Ctrl+Shift+W / Cmd+W).
    CloseTab,
    /// Open a new terminal window (Ctrl+Shift+N / Cmd+N).
    NewWindow,
    /// Focus the next tab (Ctrl+Tab / Ctrl+PageDown / Cmd+Shift+]).
    NextTab,
    /// Focus the previous tab (Ctrl+Shift+Tab / Ctrl+PageUp / Cmd+Shift+[).
    PreviousTab,
}

/// Viewport scrolling key handled by the terminal when mouse reporting is off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ViewScroll {
    LineUp,
    LineDown,
    PageUp,
    PageDown,
    Top,
    Bottom,
}

/// Recognizes terminal editing, tab and window shortcuts before they reach
/// `au-input`.
pub(crate) fn shortcut(key: &WinitKey, state: ModifiersState) -> Option<Shortcut> {
    if state.alt_key() {
        return None;
    }
    let control = state.control_key();
    let shift = state.shift_key();
    let super_key = state.super_key();
    let chord = (control && shift && !super_key) || (super_key && !control && !shift);
    match key {
        WinitKey::Character(text) if chord => {
            if text.eq_ignore_ascii_case("c") {
                Some(Shortcut::Copy)
            } else if text.eq_ignore_ascii_case("v") {
                Some(Shortcut::Paste)
            } else if text.eq_ignore_ascii_case("t") {
                Some(Shortcut::NewTab)
            } else if text.eq_ignore_ascii_case("w") {
                Some(Shortcut::CloseTab)
            } else if text.eq_ignore_ascii_case("n") {
                Some(Shortcut::NewWindow)
            } else {
                None
            }
        }
        WinitKey::Character(text)
            if super_key && !control && shift && matches!(text.as_str(), "]" | "}") =>
        {
            Some(Shortcut::NextTab)
        }
        WinitKey::Character(text)
            if super_key && !control && shift && matches!(text.as_str(), "[" | "{") =>
        {
            Some(Shortcut::PreviousTab)
        }
        WinitKey::Named(WinitNamed::Insert) if control && !shift => Some(Shortcut::Copy),
        WinitKey::Named(WinitNamed::Insert) if shift && !control => Some(Shortcut::Paste),
        WinitKey::Named(WinitNamed::Tab) if control && !super_key => {
            if shift {
                Some(Shortcut::PreviousTab)
            } else {
                Some(Shortcut::NextTab)
            }
        }
        WinitKey::Named(WinitNamed::PageDown) if control && !super_key => Some(Shortcut::NextTab),
        WinitKey::Named(WinitNamed::PageUp) if control && !super_key => Some(Shortcut::PreviousTab),
        _ => None,
    }
}

/// Answers an OSC 52 confirmation prompt: `Some(true)` allows the request,
/// `Some(false)` denies it, and `None` means the key is not an answer.
pub(crate) fn clipboard_prompt_answer(key: &WinitKey) -> Option<bool> {
    match key {
        WinitKey::Character(text) if text.eq_ignore_ascii_case("y") => Some(true),
        WinitKey::Character(text) if text.eq_ignore_ascii_case("n") => Some(false),
        WinitKey::Named(WinitNamed::Enter) => Some(true),
        WinitKey::Named(WinitNamed::Escape) => Some(false),
        _ => None,
    }
}

/// Recognizes keys that scroll the scrollback view.
///
/// `PageUp`/`PageDown` scroll by a page; `Shift`+arrows scroll one line and
/// `Shift+Home`/`Shift+End` jump to the top/bottom. Ctrl/Alt/Super combos are
/// left to the application.
pub(crate) fn scroll_shortcut(key: &WinitKey, state: ModifiersState) -> Option<ViewScroll> {
    if state.control_key() || state.alt_key() || state.super_key() {
        return None;
    }
    let shift = state.shift_key();
    match key {
        WinitKey::Named(WinitNamed::PageUp) => Some(ViewScroll::PageUp),
        WinitKey::Named(WinitNamed::PageDown) => Some(ViewScroll::PageDown),
        WinitKey::Named(WinitNamed::ArrowUp) if shift => Some(ViewScroll::LineUp),
        WinitKey::Named(WinitNamed::ArrowDown) if shift => Some(ViewScroll::LineDown),
        WinitKey::Named(WinitNamed::Home) if shift => Some(ViewScroll::Top),
        WinitKey::Named(WinitNamed::End) if shift => Some(ViewScroll::Bottom),
        _ => None,
    }
}

/// Encodes a winit key event into terminal input bytes.
pub(crate) fn encode_key(
    event: &KeyEvent,
    state: ModifiersState,
    modes: KeyModes,
    out: &mut Vec<u8>,
) -> bool {
    if event.state != ElementState::Pressed {
        return false;
    }
    let modifiers = modifiers(state);
    match &event.logical_key {
        WinitKey::Character(text) => {
            au_input::encode_key(Key::Character(text), modifiers, modes, out)
        }
        WinitKey::Named(named) => named_key(*named)
            .is_some_and(|named| au_input::encode_key(Key::Named(named), modifiers, modes, out)),
        _ => false,
    }
}

/// Converts winit's modifier state.
pub(crate) fn modifiers(state: ModifiersState) -> Modifiers {
    Modifiers {
        shift: state.shift_key(),
        alt: state.alt_key(),
        control: state.control_key(),
        super_key: state.super_key(),
    }
}

/// Maps a winit named key to an `au-input` named key.
pub(crate) fn named_key(named: WinitNamed) -> Option<NamedKey> {
    Some(match named {
        WinitNamed::Enter => NamedKey::Enter,
        WinitNamed::Backspace => NamedKey::Backspace,
        WinitNamed::Tab => NamedKey::Tab,
        WinitNamed::Escape => NamedKey::Escape,
        WinitNamed::Space => NamedKey::Space,
        WinitNamed::ArrowUp => NamedKey::ArrowUp,
        WinitNamed::ArrowDown => NamedKey::ArrowDown,
        WinitNamed::ArrowLeft => NamedKey::ArrowLeft,
        WinitNamed::ArrowRight => NamedKey::ArrowRight,
        WinitNamed::Home => NamedKey::Home,
        WinitNamed::End => NamedKey::End,
        WinitNamed::Insert => NamedKey::Insert,
        WinitNamed::Delete => NamedKey::Delete,
        WinitNamed::PageUp => NamedKey::PageUp,
        WinitNamed::PageDown => NamedKey::PageDown,
        WinitNamed::F1 => NamedKey::Function(1),
        WinitNamed::F2 => NamedKey::Function(2),
        WinitNamed::F3 => NamedKey::Function(3),
        WinitNamed::F4 => NamedKey::Function(4),
        WinitNamed::F5 => NamedKey::Function(5),
        WinitNamed::F6 => NamedKey::Function(6),
        WinitNamed::F7 => NamedKey::Function(7),
        WinitNamed::F8 => NamedKey::Function(8),
        WinitNamed::F9 => NamedKey::Function(9),
        WinitNamed::F10 => NamedKey::Function(10),
        WinitNamed::F11 => NamedKey::Function(11),
        WinitNamed::F12 => NamedKey::Function(12),
        _ => return None,
    })
}

/// Maps a winit mouse button to an `au-input` button (wheel buttons are
/// synthesized from scroll events, not button events).
pub(crate) fn mouse_button(button: MouseButton) -> Option<au_input::MouseButton> {
    Some(match button {
        MouseButton::Left => au_input::MouseButton::Left,
        MouseButton::Middle => au_input::MouseButton::Middle,
        MouseButton::Right => au_input::MouseButton::Right,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use au_input::NamedKey;
    use winit::keyboard::{Key as WinitKey, ModifiersState, NamedKey as WinitNamed};

    use super::{
        Shortcut, ViewScroll, clipboard_prompt_answer, named_key, scroll_shortcut, shortcut,
    };

    #[test]
    fn named_keys_map_including_space_and_function_keys() {
        assert_eq!(named_key(WinitNamed::Space), Some(NamedKey::Space));
        assert_eq!(named_key(WinitNamed::F1), Some(NamedKey::Function(1)));
        assert_eq!(named_key(WinitNamed::F12), Some(NamedKey::Function(12)));
        assert_eq!(named_key(WinitNamed::ArrowUp), Some(NamedKey::ArrowUp));
        assert_eq!(named_key(WinitNamed::Shift), None);
    }

    #[test]
    fn copy_and_paste_shortcuts() {
        let ctrl_shift = ModifiersState::CONTROL | ModifiersState::SHIFT;
        let cmd = ModifiersState::SUPER;
        let c = WinitKey::Character("C".into());
        let v = WinitKey::Character("V".into());

        assert_eq!(shortcut(&c, ctrl_shift), Some(Shortcut::Copy));
        assert_eq!(shortcut(&v, ctrl_shift), Some(Shortcut::Paste));
        assert_eq!(shortcut(&c, cmd), Some(Shortcut::Copy));
        assert_eq!(shortcut(&v, cmd), Some(Shortcut::Paste));
        assert_eq!(
            shortcut(
                &WinitKey::Named(WinitNamed::Insert),
                ModifiersState::CONTROL
            ),
            Some(Shortcut::Copy)
        );
        assert_eq!(
            shortcut(&WinitKey::Named(WinitNamed::Insert), ModifiersState::SHIFT),
            Some(Shortcut::Paste)
        );

        // Ctrl+C is still SIGINT for the shell; plain letters are not shortcuts.
        assert_eq!(shortcut(&c, ModifiersState::CONTROL), None);
        assert_eq!(
            shortcut(&WinitKey::Character("c".into()), ModifiersState::empty()),
            None
        );
        assert_eq!(shortcut(&c, ctrl_shift | ModifiersState::ALT), None);
    }

    #[test]
    fn tab_and_window_shortcuts() {
        let ctrl_shift = ModifiersState::CONTROL | ModifiersState::SHIFT;
        let cmd = ModifiersState::SUPER;
        let key = |text: &str| WinitKey::Character(text.into());

        assert_eq!(shortcut(&key("t"), ctrl_shift), Some(Shortcut::NewTab));
        assert_eq!(shortcut(&key("T"), cmd), Some(Shortcut::NewTab));
        assert_eq!(shortcut(&key("w"), ctrl_shift), Some(Shortcut::CloseTab));
        assert_eq!(shortcut(&key("W"), cmd), Some(Shortcut::CloseTab));
        assert_eq!(shortcut(&key("n"), ctrl_shift), Some(Shortcut::NewWindow));
        assert_eq!(shortcut(&key("N"), cmd), Some(Shortcut::NewWindow));
        assert_eq!(
            shortcut(&key("]"), cmd | ModifiersState::SHIFT),
            Some(Shortcut::NextTab)
        );
        assert_eq!(
            shortcut(&key("{"), cmd | ModifiersState::SHIFT),
            Some(Shortcut::PreviousTab)
        );
        assert_eq!(
            shortcut(&WinitKey::Named(WinitNamed::Tab), ModifiersState::CONTROL),
            Some(Shortcut::NextTab)
        );
        assert_eq!(
            shortcut(
                &WinitKey::Named(WinitNamed::Tab),
                ModifiersState::CONTROL | ModifiersState::SHIFT
            ),
            Some(Shortcut::PreviousTab)
        );
        assert_eq!(
            shortcut(
                &WinitKey::Named(WinitNamed::PageDown),
                ModifiersState::CONTROL
            ),
            Some(Shortcut::NextTab)
        );
        assert_eq!(
            shortcut(
                &WinitKey::Named(WinitNamed::PageUp),
                ModifiersState::CONTROL
            ),
            Some(Shortcut::PreviousTab)
        );

        // Plain keys stay with the shell.
        assert_eq!(shortcut(&key("t"), ModifiersState::CONTROL), None);
        assert_eq!(shortcut(&key("w"), ModifiersState::CONTROL), None);
        assert_eq!(shortcut(&key("n"), ModifiersState::CONTROL), None);
        assert_eq!(shortcut(&key("t"), ModifiersState::empty()), None);
    }

    #[test]
    fn scroll_shortcuts_use_pages_shift_arrows_and_shift_home_end() {
        let shift = ModifiersState::SHIFT;
        assert_eq!(
            scroll_shortcut(
                &WinitKey::Named(WinitNamed::PageUp),
                ModifiersState::empty()
            ),
            Some(ViewScroll::PageUp)
        );
        assert_eq!(
            scroll_shortcut(&WinitKey::Named(WinitNamed::PageDown), shift),
            Some(ViewScroll::PageDown)
        );
        assert_eq!(
            scroll_shortcut(&WinitKey::Named(WinitNamed::ArrowUp), shift),
            Some(ViewScroll::LineUp)
        );
        assert_eq!(
            scroll_shortcut(&WinitKey::Named(WinitNamed::ArrowDown), shift),
            Some(ViewScroll::LineDown)
        );
        assert_eq!(
            scroll_shortcut(&WinitKey::Named(WinitNamed::Home), shift),
            Some(ViewScroll::Top)
        );
        assert_eq!(
            scroll_shortcut(&WinitKey::Named(WinitNamed::End), shift),
            Some(ViewScroll::Bottom)
        );
        // Unshifted arrows and Ctrl combos stay with the application.
        assert_eq!(
            scroll_shortcut(
                &WinitKey::Named(WinitNamed::ArrowUp),
                ModifiersState::empty()
            ),
            None
        );
        assert_eq!(
            scroll_shortcut(
                &WinitKey::Named(WinitNamed::PageUp),
                ModifiersState::CONTROL
            ),
            None
        );
    }

    #[test]
    fn clipboard_prompt_accepts_y_n_enter_and_escape() {
        assert_eq!(
            clipboard_prompt_answer(&WinitKey::Character("y".into())),
            Some(true)
        );
        assert_eq!(
            clipboard_prompt_answer(&WinitKey::Character("Y".into())),
            Some(true)
        );
        assert_eq!(
            clipboard_prompt_answer(&WinitKey::Character("n".into())),
            Some(false)
        );
        assert_eq!(
            clipboard_prompt_answer(&WinitKey::Named(WinitNamed::Enter)),
            Some(true)
        );
        assert_eq!(
            clipboard_prompt_answer(&WinitKey::Named(WinitNamed::Escape)),
            Some(false)
        );
        assert_eq!(
            clipboard_prompt_answer(&WinitKey::Character("a".into())),
            None
        );
    }
}
