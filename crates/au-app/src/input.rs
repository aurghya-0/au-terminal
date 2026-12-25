//! Minimal key encoding for M1.
//!
//! Full terminal input encoding (legacy and kitty keyboard protocol, mouse
//! reporting, bracketed paste) is M4's job in `au-input`; this covers what an
//! interactive shell needs to be usable.

use winit::event::{ElementState, KeyEvent};
use winit::keyboard::{Key, ModifiersState, NamedKey};

/// Encodes a winit key event into the bytes a terminal application expects.
pub(crate) fn encode_key(event: &KeyEvent, mods: ModifiersState) -> Option<Vec<u8>> {
    if event.state != ElementState::Pressed {
        return None;
    }

    match &event.logical_key {
        Key::Character(text) => encode_character(text, mods),
        Key::Named(named) => encode_named(*named, mods),
        _ => None,
    }
}

/// Encodes printable text, applying Ctrl and Alt conventions.
fn encode_character(text: &str, mods: ModifiersState) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    if mods.alt_key() {
        out.push(0x1b);
    }
    if mods.control_key() {
        let ch = text.chars().next()?;
        match ctrl_code(ch) {
            Some(code) => out.push(code),
            // Ctrl with a key that has no control code: drop the modifier.
            None => out.extend_from_slice(text.as_bytes()),
        }
    } else {
        out.extend_from_slice(text.as_bytes());
    }
    Some(out)
}

/// Encodes special keys such as arrows, Enter or Tab.
fn encode_named(named: NamedKey, mods: ModifiersState) -> Option<Vec<u8>> {
    let alt = mods.alt_key();
    let mut out = Vec::new();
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
            if mods.shift_key() {
                out.extend_from_slice(b"\x1b[Z");
            } else {
                out.push(b'\t');
            }
        }
        NamedKey::Space => {
            if alt {
                out.push(0x1b);
            }
            if mods.control_key() {
                out.push(0x00);
            } else {
                out.push(b' ');
            }
        }
        NamedKey::Escape => out.push(0x1b),
        NamedKey::ArrowUp => out.extend_from_slice(&csi_letter(b'A', mods)),
        NamedKey::ArrowDown => out.extend_from_slice(&csi_letter(b'B', mods)),
        NamedKey::ArrowRight => out.extend_from_slice(&csi_letter(b'C', mods)),
        NamedKey::ArrowLeft => out.extend_from_slice(&csi_letter(b'D', mods)),
        NamedKey::Home => out.extend_from_slice(&csi_letter(b'H', mods)),
        NamedKey::End => out.extend_from_slice(&csi_letter(b'F', mods)),
        NamedKey::Insert => out.extend_from_slice(&csi_tilde(2, mods)),
        NamedKey::Delete => out.extend_from_slice(&csi_tilde(3, mods)),
        NamedKey::PageUp => out.extend_from_slice(&csi_tilde(5, mods)),
        NamedKey::PageDown => out.extend_from_slice(&csi_tilde(6, mods)),
        _ => return None,
    }
    Some(out)
}

/// The xterm modifier parameter: 1 + shift + 2*alt + 4*ctrl.
fn modifier_param(mods: ModifiersState) -> u8 {
    let mut param = 1;
    if mods.shift_key() {
        param += 1;
    }
    if mods.alt_key() {
        param += 2;
    }
    if mods.control_key() {
        param += 4;
    }
    param
}

/// `CSI <letter>` or, with modifiers, `CSI 1 ; <mod> <letter>`.
fn csi_letter(final_byte: u8, mods: ModifiersState) -> Vec<u8> {
    let param = modifier_param(mods);
    if param == 1 {
        vec![0x1b, b'[', final_byte]
    } else {
        format!("\x1b[1;{param}{}", char::from(final_byte)).into_bytes()
    }
}

/// `CSI <number> ~` or, with modifiers, `CSI <number> ; <mod> ~`.
fn csi_tilde(number: u8, mods: ModifiersState) -> Vec<u8> {
    let param = modifier_param(mods);
    if param == 1 {
        format!("\x1b[{number}~").into_bytes()
    } else {
        format!("\x1b[{number};{param}~").into_bytes()
    }
}

/// The control code for a Ctrl+<key> combination.
fn ctrl_code(ch: char) -> Option<u8> {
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

#[cfg(test)]
mod tests {
    use super::{csi_letter, csi_tilde, ctrl_code, encode_named};
    use winit::keyboard::{ModifiersState, NamedKey};

    #[test]
    fn named_keys_encode_space_with_modifiers() {
        assert_eq!(
            encode_named(NamedKey::Space, ModifiersState::empty()),
            Some(b" ".to_vec())
        );
        assert_eq!(
            encode_named(NamedKey::Space, ModifiersState::CONTROL),
            Some(vec![0x00])
        );
        assert_eq!(
            encode_named(NamedKey::Space, ModifiersState::ALT),
            Some(vec![0x1b, b' '])
        );
    }

    #[test]
    fn control_codes_match_ascii_conventions() {
        assert_eq!(ctrl_code('c'), Some(0x03));
        assert_eq!(ctrl_code('C'), Some(0x03));
        assert_eq!(ctrl_code(' '), Some(0x00));
        assert_eq!(ctrl_code('['), Some(0x1b));
        assert_eq!(ctrl_code('1'), None);
    }

    #[test]
    fn cursor_keys_embed_modifiers() {
        assert_eq!(csi_letter(b'A', ModifiersState::empty()), b"\x1b[A");
        assert_eq!(csi_letter(b'A', ModifiersState::SHIFT), b"\x1b[1;2A");
        assert_eq!(csi_letter(b'D', ModifiersState::CONTROL), b"\x1b[1;5D");
        assert_eq!(
            csi_letter(b'C', ModifiersState::ALT | ModifiersState::CONTROL),
            b"\x1b[1;7C"
        );
    }

    #[test]
    fn tilde_keys_embed_modifiers() {
        assert_eq!(csi_tilde(3, ModifiersState::empty()), b"\x1b[3~");
        assert_eq!(csi_tilde(5, ModifiersState::SHIFT), b"\x1b[5;2~");
    }
}
