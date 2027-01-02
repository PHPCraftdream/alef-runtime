// SPDX-License-Identifier: MIT OR Apache-2.0
//! Translating winit key values into the engine's ones.
use servo::{Key, NamedKey};
use winit::keyboard::{Key as WinitKey, NamedKey as WinitNamedKey};

/// The engine key of a winit logical key: the standard value, so space is the character `" "`
/// and the Windows/Command key is `Meta`.
pub(in crate::window) fn logical_key(key: WinitKey) -> Key {
    match key {
        WinitKey::Character(text) => Key::Character(text.to_string()),
        WinitKey::Named(WinitNamedKey::Space) => Key::Character(" ".to_owned()),
        WinitKey::Named(WinitNamedKey::Super) => Key::Named(NamedKey::Meta),
        WinitKey::Named(named) => format!("{named:?}")
            .parse()
            .unwrap_or(Key::Named(NamedKey::Unidentified)),
        WinitKey::Unidentified(_) | WinitKey::Dead(_) => Key::Named(NamedKey::Unidentified),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use servo::NamedKey as ServoNamedKey;

    #[test]
    fn space_is_the_space_character() {
        assert_eq!(
            logical_key(WinitKey::Named(WinitNamedKey::Space)),
            Key::Character(" ".to_owned())
        );
    }

    #[test]
    fn super_is_meta() {
        assert_eq!(
            logical_key(WinitKey::Named(WinitNamedKey::Super)),
            Key::Named(ServoNamedKey::Meta)
        );
    }

    #[test]
    fn characters_and_named_keys_keep_their_value() {
        assert_eq!(
            logical_key(WinitKey::Character("a".into())),
            Key::Character("a".to_owned())
        );
        for (winit, servo) in [
            (WinitNamedKey::Enter, ServoNamedKey::Enter),
            (WinitNamedKey::Tab, ServoNamedKey::Tab),
            (WinitNamedKey::ArrowDown, ServoNamedKey::ArrowDown),
            (WinitNamedKey::Backspace, ServoNamedKey::Backspace),
            (WinitNamedKey::Escape, ServoNamedKey::Escape),
            (WinitNamedKey::Shift, ServoNamedKey::Shift),
            (WinitNamedKey::Control, ServoNamedKey::Control),
            (WinitNamedKey::Alt, ServoNamedKey::Alt),
            (WinitNamedKey::Meta, ServoNamedKey::Meta),
        ] {
            assert_eq!(
                logical_key(WinitKey::Named(winit)),
                Key::Named(servo),
                "{winit:?}"
            );
        }
    }

    #[test]
    fn an_unknown_key_is_unidentified() {
        assert_eq!(
            logical_key(WinitKey::Dead(Some('^'))),
            Key::Named(ServoNamedKey::Unidentified)
        );
    }
}
