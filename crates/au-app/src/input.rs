//! Adapter from winit input events to `au-input` encodings.

use au_input::{Key, KeyModes, Modifiers, NamedKey};
use winit::event::{ElementState, KeyEvent, MouseButton};
use winit::keyboard::{Key as WinitKey, ModifiersState, NamedKey as WinitNamed};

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
    use winit::keyboard::NamedKey as WinitNamed;

    use super::named_key;

    #[test]
    fn named_keys_map_including_space_and_function_keys() {
        assert_eq!(named_key(WinitNamed::Space), Some(NamedKey::Space));
        assert_eq!(named_key(WinitNamed::F1), Some(NamedKey::Function(1)));
        assert_eq!(named_key(WinitNamed::F12), Some(NamedKey::Function(12)));
        assert_eq!(named_key(WinitNamed::ArrowUp), Some(NamedKey::ArrowUp));
        assert_eq!(named_key(WinitNamed::Shift), None);
    }
}
