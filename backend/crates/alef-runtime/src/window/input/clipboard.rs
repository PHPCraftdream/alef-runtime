// SPDX-License-Identifier: MIT OR Apache-2.0
//! Copy, cut and paste in a document. Servo does not read them from the keys: the embedder sends an
//! editing action, here once the page has seen the key and has not taken it for itself.
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use servo::{
    ClipboardAction, Code, InputEvent, InputEventId, InputEventResult, Key, Modifiers, NamedKey,
    WebView,
};

/// The clipboard keys the page has not answered yet.
#[derive(Clone, Default)]
pub(crate) struct ClipboardKeys(Rc<RefCell<HashMap<InputEventId, ClipboardAction>>>);

impl ClipboardKeys {
    pub(crate) fn wait(&self, id: InputEventId, action: ClipboardAction) {
        self.0.borrow_mut().insert(id, action);
    }

    /// The page has handled an event: does the action of its key unless the page took the key.
    pub(crate) fn handled(&self, webview: &WebView, id: InputEventId, result: InputEventResult) {
        let action = self.0.borrow_mut().remove(&id);
        let taken = InputEventResult::DefaultPrevented | InputEventResult::DispatchFailed;
        if let Some(action) = action.filter(|_| !result.intersects(taken)) {
            webview.notify_input_event(InputEvent::EditingAction(action));
        }
    }
}

/// What a pressed key asks of the clipboard.
pub(crate) fn clipboard_action(
    key: &Key,
    code: Code,
    modifiers: Modifiers,
) -> Option<ClipboardAction> {
    if modifiers.contains(Modifiers::ALT) {
        return None;
    }
    let mac = cfg!(target_os = "macos");
    let command = modifiers.contains(if mac {
        Modifiers::META
    } else {
        Modifiers::CONTROL
    });
    let shift = modifiers.contains(Modifiers::SHIFT);
    let letter = match key {
        Key::Named(NamedKey::Insert) if !mac && command && !shift => 'c',
        Key::Named(NamedKey::Insert) if !mac && shift && !command => 'v',
        Key::Named(NamedKey::Delete) if !mac && shift && !command => 'x',
        // The letter of the layout; a layout without Latin letters (Russian, Hebrew) goes by the
        // place of the key.
        Key::Character(text) if command && !shift => match text.chars().next()? {
            letter if letter.is_ascii() => letter.to_ascii_lowercase(),
            _ => match code {
                Code::KeyC => 'c',
                Code::KeyX => 'x',
                Code::KeyV => 'v',
                _ => return None,
            },
        },
        _ => return None,
    };
    match letter {
        'c' => Some(ClipboardAction::Copy),
        'x' => Some(ClipboardAction::Cut),
        'v' => Some(ClipboardAction::Paste),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn character(text: &str) -> Key {
        Key::Character(text.to_owned())
    }

    #[test]
    fn the_clipboard_keys_work_in_any_layout() {
        let command = if cfg!(target_os = "macos") {
            Modifiers::META
        } else {
            Modifiers::CONTROL
        };
        for (text, code, action) in [
            ("c", Code::KeyC, ClipboardAction::Copy),
            ("x", Code::KeyX, ClipboardAction::Cut),
            ("v", Code::KeyV, ClipboardAction::Paste),
            // Russian layout on the same keys.
            ("с", Code::KeyC, ClipboardAction::Copy),
            ("м", Code::KeyV, ClipboardAction::Paste),
            // A Latin layout that moved the letters: the letter counts, not the place.
            ("v", Code::Period, ClipboardAction::Paste),
        ] {
            assert_eq!(
                clipboard_action(&character(text), code, command),
                Some(action)
            );
        }
        assert_eq!(
            clipboard_action(&character("v"), Code::KeyV, Modifiers::empty()),
            None
        );
        assert_eq!(
            clipboard_action(&character("v"), Code::KeyV, command | Modifiers::ALT),
            None
        );
        assert_eq!(clipboard_action(&character("a"), Code::KeyA, command), None);
    }
}
