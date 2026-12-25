//! Keyboard, mouse, paste and focus encoding for au-terminal: legacy VT
//! sequences (the kitty keyboard protocol comes later).
//!
//! The crate is independent of `winit` and platform APIs: `au-app` maps
//! window events into [`Key`]/[`MouseEvent`] values, passes the terminal's
//! [`Modes`] and receives the bytes to write to the PTY.

use std::fmt::Write as _;

use au_core::{Modes, MouseMode};

/// Modifier keys held during an input event.
// Each modifier is an independent flag; a bitset would obscure the meaning.
#[allow(clippy::struct_excessive_bools)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Modifiers {
    pub shift: bool,
    pub alt: bool,
    pub control: bool,
    pub super_key: bool,
}

/// A key that has a dedicated VT encoding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NamedKey {
    Enter,
    Backspace,
    Tab,
    Escape,
    Space,
    ArrowUp,
    ArrowDown,
    ArrowLeft,
    ArrowRight,
    Home,
    End,
    Insert,
    Delete,
    PageUp,
    PageDown,
    /// `F1`..=`F12` as 1..=12.
    Function(u8),
}

/// A logical key from the window system.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key<'a> {
    /// Printable text produced by the key (layout-aware, possibly multiple
    /// characters).
    Character(&'a str),
    /// A key with a special encoding.
    Named(NamedKey),
}

/// Terminal modes that change key encoding.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KeyModes {
    /// Application cursor keys (`DECCKM`): arrows and Home/End use `SS3`
    /// (`ESC O`) instead of `CSI`.
    pub app_cursor: bool,
}

impl KeyModes {
    /// Key modes from the terminal's current modes.
    pub fn from_modes(modes: &Modes) -> Self {
        Self {
            app_cursor: modes.app_cursor,
        }
    }
}

/// Encodes a key event into `out`, returning whether it produced bytes.
///
/// Super/Logo shortcuts are not sent to the terminal. Alt prefixes the
/// sequence with `ESC`; Ctrl maps printable characters to their control
/// codes where one exists.
pub fn encode_key(key: Key<'_>, mods: Modifiers, key_modes: KeyModes, out: &mut Vec<u8>) -> bool {
    if mods.super_key {
        return false;
    }
    match key {
        Key::Character(text) => encode_character(text, mods, out),
        Key::Named(named) => {
            encode_named(named, mods, key_modes, out);
            true
        }
    }
}

fn encode_character(text: &str, mods: Modifiers, out: &mut Vec<u8>) -> bool {
    if text.is_empty() {
        return false;
    }
    if mods.alt {
        out.push(0x1b);
    }
    if mods.control
        && let Some(ch) = single_char(text)
        && let Some(code) = ctrl_code(ch)
    {
        out.push(code);
        return true;
    }
    out.extend_from_slice(text.as_bytes());
    true
}

fn single_char(text: &str) -> Option<char> {
    let mut chars = text.chars();
    let ch = chars.next()?;
    chars.next().is_none().then_some(ch)
}

fn encode_named(named: NamedKey, mods: Modifiers, key_modes: KeyModes, out: &mut Vec<u8>) {
    let alt = mods.alt;
    match named {
        NamedKey::Enter => {
            if alt {
                out.push(0x1b);
            }
            out.push(b'\r');
        }
        NamedKey::Backspace => {
            if alt {
                out.push(0x1b);
            }
            out.push(0x7f);
        }
        NamedKey::Tab => {
            if mods.shift {
                out.extend_from_slice(b"\x1b[Z");
            } else {
                if alt {
                    out.push(0x1b);
                }
                out.push(b'\t');
            }
        }
        NamedKey::Escape => out.push(0x1b),
        NamedKey::Space => {
            if alt {
                out.push(0x1b);
            }
            if mods.control {
                out.push(0x00);
            } else {
                out.push(b' ');
            }
        }
        NamedKey::ArrowUp => cursor_key(b'A', mods, key_modes, out),
        NamedKey::ArrowDown => cursor_key(b'B', mods, key_modes, out),
        NamedKey::ArrowRight => cursor_key(b'C', mods, key_modes, out),
        NamedKey::ArrowLeft => cursor_key(b'D', mods, key_modes, out),
        NamedKey::Home => cursor_key(b'H', mods, key_modes, out),
        NamedKey::End => cursor_key(b'F', mods, key_modes, out),
        NamedKey::Insert => tilde_key(2, mods, out),
        NamedKey::Delete => tilde_key(3, mods, out),
        NamedKey::PageUp => tilde_key(5, mods, out),
        NamedKey::PageDown => tilde_key(6, mods, out),
        NamedKey::Function(n) if (1..=4).contains(&n) => {
            let final_byte = b'P' + (n - 1);
            if has_modifier(mods) {
                let mut line = String::new();
                let _ = write!(
                    line,
                    "\x1b[1;{}{}",
                    modifier_param(mods),
                    char::from(final_byte)
                );
                out.extend_from_slice(line.as_bytes());
            } else {
                out.extend_from_slice(&[0x1b, b'O', final_byte]);
            }
        }
        NamedKey::Function(n) => {
            if let Some(number) = function_tilde(n) {
                tilde_key(number, mods, out);
            }
        }
    }
}

/// Writes `CSI <number> ; <modifier> ~` (or without modifier) to `out`.
fn tilde_key(number: u8, mods: Modifiers, out: &mut Vec<u8>) {
    let param = modifier_param(mods);
    let mut line = String::new();
    if param == 1 {
        let _ = write!(line, "\x1b[{number}~");
    } else {
        let _ = write!(line, "\x1b[{number};{param}~");
    }
    out.extend_from_slice(line.as_bytes());
}

fn function_tilde(n: u8) -> Option<u8> {
    Some(match n {
        5 => 15,
        6 => 17,
        7 => 18,
        8 => 19,
        9 => 20,
        10 => 21,
        11 => 23,
        12 => 24,
        _ => return None,
    })
}

/// Cursor-style key: `CSI`/`SS3` letter, or `CSI 1 ; modifier letter`.
fn cursor_key(final_byte: u8, mods: Modifiers, key_modes: KeyModes, out: &mut Vec<u8>) {
    let param = modifier_param(mods);
    if param != 1 {
        let mut line = String::new();
        let _ = write!(line, "\x1b[1;{param}{}", char::from(final_byte));
        out.extend_from_slice(line.as_bytes());
    } else if key_modes.app_cursor {
        out.extend_from_slice(&[0x1b, b'O', final_byte]);
    } else {
        out.extend_from_slice(&[0x1b, b'[', final_byte]);
    }
}

fn has_modifier(mods: Modifiers) -> bool {
    mods.shift || mods.alt || mods.control
}

/// The xterm modifier parameter: 1 + shift + 2*alt + 4*ctrl.
fn modifier_param(mods: Modifiers) -> u8 {
    1 + u8::from(mods.shift) + 2 * u8::from(mods.alt) + 4 * u8::from(mods.control)
}

/// The control code for a Ctrl+<key> combination.
pub fn ctrl_code(ch: char) -> Option<u8> {
    match ch {
        'a'..='z' | 'A'..='Z' => Some((ch.to_ascii_lowercase() as u8) & 0x1f),
        ' ' | '@' => Some(0x00),
        '[' => Some(0x1b),
        '\\' => Some(0x1c),
        ']' => Some(0x1d),
        '^' => Some(0x1e),
        '_' => Some(0x1f),
        _ => None,
    }
}

// ---- mouse reporting ------------------------------------------------------

/// Mouse buttons and wheel directions, matching xterm's button codes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Middle,
    Right,
    WheelUp,
    WheelDown,
    WheelLeft,
    WheelRight,
    /// Motion without a held button.
    None,
}

impl MouseButton {
    fn base_code(self) -> u8 {
        match self {
            Self::Left => 0,
            Self::Middle => 1,
            Self::Right => 2,
            Self::WheelUp => 64,
            Self::WheelDown => 65,
            Self::WheelLeft => 66,
            Self::WheelRight => 67,
            Self::None => 3,
        }
    }

    fn is_wheel(self) -> bool {
        matches!(
            self,
            Self::WheelUp | Self::WheelDown | Self::WheelLeft | Self::WheelRight
        )
    }
}

/// What happened to a mouse button or the pointer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseAction {
    Press,
    Release,
    Motion,
}

/// One mouse event in cell coordinates (0-based).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MouseEvent {
    pub button: MouseButton,
    pub action: MouseAction,
    pub col: u16,
    pub row: u16,
    pub modifiers: Modifiers,
}

/// Encodes a mouse event according to the active reporting mode.
///
/// Returns `false` when the event is not reported (mouse reporting off, or
/// motion filtered out by the active protocol).
pub fn encode_mouse(event: MouseEvent, modes: &Modes, out: &mut Vec<u8>) -> bool {
    if modes.mouse == MouseMode::Off {
        return false;
    }
    let reported = match event.action {
        MouseAction::Motion => match modes.mouse {
            MouseMode::Press | MouseMode::Off => false,
            MouseMode::Drag => event.button != MouseButton::None,
            MouseMode::Motion => true,
        },
        MouseAction::Press | MouseAction::Release => {
            event.button.is_wheel() || event.button != MouseButton::None
        }
    };
    if !reported {
        return false;
    }

    let mut modifiers = 0u8;
    if event.modifiers.shift {
        modifiers += 4;
    }
    if event.modifiers.alt {
        modifiers += 8;
    }
    if event.modifiers.control {
        modifiers += 16;
    }

    let mut code = event.button.base_code();
    match event.action {
        MouseAction::Motion => code += 32,
        MouseAction::Release if !modes.mouse_sgr => code = 3,
        MouseAction::Press | MouseAction::Release => {}
    }
    code += modifiers;

    if modes.mouse_sgr {
        let mut line = String::new();
        let terminator = if event.action == MouseAction::Release {
            'm'
        } else {
            'M'
        };
        let _ = write!(
            line,
            "\x1b[<{code};{};{}{terminator}",
            u32::from(event.col) + 1,
            u32::from(event.row) + 1
        );
        out.extend_from_slice(line.as_bytes());
    } else {
        // Legacy X10 encoding: 32 offset and 1-based coordinates in bytes,
        // clamped to the largest value a byte can carry.
        let col = u8::try_from(event.col + 33).unwrap_or(255);
        let row = u8::try_from(event.row + 33).unwrap_or(255);
        out.extend_from_slice(&[0x1b, b'[', b'M', code + 32, col, row]);
    }
    true
}

// ---- paste and focus ------------------------------------------------------

/// Bracketed paste start/end markers.
pub const PASTE_START: &[u8] = b"\x1b[200~";
pub const PASTE_END: &[u8] = b"\x1b[201~";

/// Encodes pasted text, wrapping it in bracketed-paste markers when the
/// application enabled mode 2004.
pub fn encode_paste(text: &str, bracketed: bool, out: &mut Vec<u8>) {
    if bracketed {
        out.extend_from_slice(PASTE_START);
    }
    out.extend_from_slice(text.as_bytes());
    if bracketed {
        out.extend_from_slice(PASTE_END);
    }
}

/// Encodes a focus in/out event if focus reporting (`1004`) is enabled.
pub fn encode_focus(focused: bool, modes: &Modes, out: &mut Vec<u8>) -> bool {
    if !modes.focus_events {
        return false;
    }
    out.extend_from_slice(if focused { b"\x1b[I" } else { b"\x1b[O" });
    true
}

#[cfg(test)]
mod tests {
    use au_core::{Modes, MouseMode};

    use super::{
        Key, KeyModes, Modifiers, MouseAction, MouseButton, MouseEvent, NamedKey, encode_focus,
        encode_key, encode_mouse, encode_paste,
    };

    fn text(bytes: &[u8]) -> String {
        String::from_utf8_lossy(bytes).into_owned()
    }

    fn key(key: Key<'_>, mods: Modifiers, app_cursor: bool) -> String {
        let mut out = Vec::new();
        let key_modes = KeyModes { app_cursor };
        assert!(encode_key(key, mods, key_modes, &mut out));
        text(&out)
    }

    fn mods(shift: bool, alt: bool, control: bool) -> Modifiers {
        Modifiers {
            shift,
            alt,
            control,
            super_key: false,
        }
    }

    #[test]
    fn printable_text_and_modifiers() {
        assert_eq!(
            key(Key::Character("a"), mods(false, false, false), false),
            "a"
        );
        assert_eq!(
            key(Key::Character("a"), mods(true, false, false), false),
            "a"
        );
        assert_eq!(
            key(Key::Character("a"), mods(false, true, false), false),
            "\x1ba"
        );
        assert_eq!(
            key(Key::Character("c"), mods(false, false, true), false),
            "\x03"
        );
        assert_eq!(
            key(Key::Character("["), mods(false, false, true), false),
            "\x1b"
        );
        assert_eq!(
            key(Key::Character("1"), mods(false, false, true), false),
            "1"
        );
        // Super shortcuts are left to the OS.
        let mut out = Vec::new();
        let super_mods = Modifiers {
            super_key: true,
            ..Modifiers::default()
        };
        assert!(!encode_key(
            Key::Character("c"),
            super_mods,
            KeyModes::default(),
            &mut out
        ));
    }

    #[test]
    fn named_keys_encode_space_and_editing_keys() {
        assert_eq!(
            key(
                Key::Named(NamedKey::Space),
                mods(false, false, false),
                false
            ),
            " "
        );
        assert_eq!(
            key(Key::Named(NamedKey::Space), mods(false, false, true), false),
            "\0"
        );
        assert_eq!(
            key(Key::Named(NamedKey::Space), mods(false, true, false), false),
            "\x1b "
        );
        assert_eq!(
            key(
                Key::Named(NamedKey::Enter),
                mods(false, false, false),
                false
            ),
            "\r"
        );
        assert_eq!(
            key(
                Key::Named(NamedKey::Backspace),
                mods(false, false, false),
                false
            ),
            "\x7f"
        );
        assert_eq!(
            key(Key::Named(NamedKey::Tab), mods(false, false, false), false),
            "\t"
        );
        assert_eq!(
            key(Key::Named(NamedKey::Tab), mods(true, false, false), false),
            "\x1b[Z"
        );
    }

    #[test]
    fn cursor_keys_respect_application_mode_and_modifiers() {
        let normal = KeyModes { app_cursor: false };
        let app = KeyModes { app_cursor: true };
        let mut out = Vec::new();
        encode_key(
            Key::Named(NamedKey::ArrowUp),
            mods(false, false, false),
            normal,
            &mut out,
        );
        assert_eq!(out, b"\x1b[A");
        out.clear();
        encode_key(
            Key::Named(NamedKey::ArrowUp),
            mods(false, false, false),
            app,
            &mut out,
        );
        assert_eq!(out, b"\x1bOA");
        out.clear();
        encode_key(
            Key::Named(NamedKey::ArrowLeft),
            mods(false, false, true),
            app,
            &mut out,
        );
        assert_eq!(out, b"\x1b[1;5D");
        out.clear();
        encode_key(
            Key::Named(NamedKey::Home),
            mods(true, true, true),
            normal,
            &mut out,
        );
        assert_eq!(out, b"\x1b[1;8H");
    }

    #[test]
    fn function_and_tilde_keys() {
        assert_eq!(
            key(
                Key::Named(NamedKey::Function(1)),
                mods(false, false, false),
                false
            ),
            "\x1bOP"
        );
        assert_eq!(
            key(
                Key::Named(NamedKey::Function(4)),
                mods(false, true, false),
                false
            ),
            "\x1b[1;3S"
        );
        assert_eq!(
            key(
                Key::Named(NamedKey::Function(5)),
                mods(false, false, false),
                false
            ),
            "\x1b[15~"
        );
        assert_eq!(
            key(
                Key::Named(NamedKey::Function(12)),
                mods(false, false, true),
                false
            ),
            "\x1b[24;5~"
        );
        assert_eq!(
            key(
                Key::Named(NamedKey::Delete),
                mods(true, false, false),
                false
            ),
            "\x1b[3;2~"
        );
    }

    fn mouse_modes(mode: MouseMode, sgr: bool) -> Modes {
        Modes {
            mouse: mode,
            mouse_sgr: sgr,
            ..Modes::default()
        }
    }

    fn mouse_event(button: MouseButton, action: MouseAction) -> MouseEvent {
        MouseEvent {
            button,
            action,
            col: 2,
            row: 1,
            modifiers: mods(false, false, false),
        }
    }

    #[test]
    fn sgr_mouse_press_release_motion_and_wheel() {
        let modes = mouse_modes(MouseMode::Motion, true);
        let mut out = Vec::new();
        assert!(encode_mouse(
            mouse_event(MouseButton::Left, MouseAction::Press),
            &modes,
            &mut out
        ));
        assert_eq!(out, b"\x1b[<0;3;2M");
        out.clear();
        let release = MouseEvent {
            modifiers: mods(true, true, true),
            ..mouse_event(MouseButton::Left, MouseAction::Release)
        };
        assert!(encode_mouse(release, &modes, &mut out));
        assert_eq!(out, b"\x1b[<28;3;2m");
        out.clear();
        assert!(encode_mouse(
            MouseEvent {
                button: MouseButton::None,
                action: MouseAction::Motion,
                col: 0,
                row: 0,
                modifiers: Modifiers::default(),
            },
            &modes,
            &mut out
        ));
        assert_eq!(out, b"\x1b[<35;1;1M");
        out.clear();
        assert!(encode_mouse(
            mouse_event(MouseButton::WheelUp, MouseAction::Press),
            &modes,
            &mut out
        ));
        assert_eq!(out, b"\x1b[<64;3;2M");
    }

    #[test]
    fn legacy_mouse_uses_byte_coordinates() {
        let modes = mouse_modes(MouseMode::Press, false);
        let mut out = Vec::new();
        assert!(encode_mouse(
            mouse_event(MouseButton::Right, MouseAction::Press),
            &modes,
            &mut out
        ));
        assert_eq!(out, b"\x1b[M\x22\x23\x22");
        out.clear();
        assert!(encode_mouse(
            mouse_event(MouseButton::Right, MouseAction::Release),
            &modes,
            &mut out
        ));
        // Release in legacy mode loses the button identity.
        assert_eq!(out, b"\x1b[M\x23\x23\x22");
    }

    #[test]
    fn mouse_modes_filter_events() {
        let mut out = Vec::new();
        assert!(!encode_mouse(
            mouse_event(MouseButton::Left, MouseAction::Press),
            &mouse_modes(MouseMode::Off, false),
            &mut out
        ));

        // Press mode: no motion, releases and wheels are reported.
        let press = mouse_modes(MouseMode::Press, true);
        assert!(!encode_mouse(
            mouse_event(MouseButton::Left, MouseAction::Motion),
            &press,
            &mut out
        ));
        assert!(encode_mouse(
            mouse_event(MouseButton::WheelDown, MouseAction::Press),
            &press,
            &mut out
        ));

        // Drag mode: motion only while a button is held.
        let drag = mouse_modes(MouseMode::Drag, true);
        assert!(!encode_mouse(
            mouse_event(MouseButton::None, MouseAction::Motion),
            &drag,
            &mut out
        ));
        out.clear();
        assert!(encode_mouse(
            mouse_event(MouseButton::Left, MouseAction::Motion),
            &drag,
            &mut out
        ));
        assert_eq!(out, b"\x1b[<32;3;2M");
    }

    #[test]
    fn paste_and_focus_encoding() {
        let mut out = Vec::new();
        encode_paste("hi\nthere", true, &mut out);
        assert_eq!(out, b"\x1b[200~hi\nthere\x1b[201~");
        out.clear();
        encode_paste("hi", false, &mut out);
        assert_eq!(out, b"hi");

        let mut modes = Modes::default();
        out.clear();
        assert!(!encode_focus(true, &modes, &mut out));
        modes.focus_events = true;
        assert!(encode_focus(true, &modes, &mut out));
        assert_eq!(out, b"\x1b[I");
        out.clear();
        assert!(encode_focus(false, &modes, &mut out));
        assert_eq!(out, b"\x1b[O");
    }
}
