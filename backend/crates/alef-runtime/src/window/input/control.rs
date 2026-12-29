// SPDX-License-Identifier: MIT OR Apache-2.0
//! Driving a window from outside (`alef run … --control <NAME>`): input goes straight to the page,
//! whatever the keyboard layout, the focus or the real pointer, and a picture comes from the engine.
use std::io;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use servo::{
    Code, DevicePoint, InputEvent, JSValue, Key, KeyState, KeyboardEvent, Location, Modifiers,
    MouseButton, MouseButtonAction, MouseButtonEvent, MouseMoveEvent, NamedKey, WheelDelta,
    WheelEvent, WheelMode,
};

use super::clipboard::clipboard_action;
use crate::ui::UiReply;
use crate::window::state::State;

/// One thing to do to a window. Points and sizes are CSS pixels of the page.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "do", rename_all = "camelCase", deny_unknown_fields)]
pub enum ControlCall {
    /// Writes what the engine draws, once it is up to date, as a PNG file (device pixels).
    Screenshot {
        path: PathBuf,
    },
    Pointer {
        x: f64,
        y: f64,
        action: PointerAction,
        #[serde(default)]
        button: PointerButton,
    },
    /// Positive `dy` scrolls down, positive `dx` to the right.
    Wheel {
        x: f64,
        y: f64,
        dx: f64,
        dy: f64,
    },
    /// A key with its modifiers: `Enter`, `Ctrl+F`, `Shift+ArrowDown`.
    Key {
        chord: String,
    },
    /// Types the text into what has the focus.
    Text {
        text: String,
    },
    /// Runs a script in the page and answers with its value.
    Eval {
        script: String,
    },
    Resize {
        width: f64,
        height: f64,
    },
    Windows,
    Close,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PointerAction {
    Move,
    Down,
    Up,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PointerButton {
    #[default]
    Left,
    Right,
    Middle,
}

fn invalid(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

/// The key named by a chord, its place on a US keyboard and the modifiers held with it.
fn chord(text: &str) -> io::Result<(Key, Code, Modifiers)> {
    // The key itself may be `+`: `Ctrl++`.
    let (held, name) = match text.strip_suffix('+') {
        Some("") => ("", "+"),
        Some(rest) => (rest.strip_suffix('+').unwrap_or(rest), "+"),
        None => text.rsplit_once('+').unwrap_or(("", text)),
    };
    let mut modifiers = Modifiers::empty();
    for word in held.split('+').filter(|word| !word.is_empty()) {
        modifiers |= match word.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => Modifiers::CONTROL,
            "shift" => Modifiers::SHIFT,
            "alt" => Modifiers::ALT,
            "meta" | "cmd" | "win" => Modifiers::META,
            _ => return Err(invalid(format!("Unknown modifier {word:?} in {text:?}"))),
        };
    }
    let mut letters = name.chars();
    if let (Some(letter), None) = (letters.next(), letters.next()) {
        let shown = if modifiers.contains(Modifiers::SHIFT) {
            letter.to_uppercase().to_string()
        } else {
            letter.to_string()
        };
        return Ok((Key::Character(shown), code_of(letter), modifiers));
    }
    if name.eq_ignore_ascii_case("space") {
        return Ok((Key::Character(" ".to_owned()), Code::Space, modifiers));
    }
    match name.parse::<Key>() {
        Ok(Key::Named(key)) if key != NamedKey::Unidentified => Ok((
            Key::Named(key),
            name.parse().unwrap_or(Code::Unidentified),
            modifiers,
        )),
        _ => Err(invalid(format!("Unknown key {name:?} in {text:?}"))),
    }
}

fn code_of(letter: char) -> Code {
    let name = match letter.to_ascii_uppercase() {
        letter @ 'A'..='Z' => format!("Key{letter}"),
        digit @ '0'..='9' => format!("Digit{digit}"),
        ' ' => "Space".to_owned(),
        _ => return Code::Unidentified,
    };
    name.parse().unwrap_or(Code::Unidentified)
}

/// A script value as JSON; what JSON has no word for becomes `null`.
fn json(value: JSValue) -> Value {
    match value {
        JSValue::Undefined | JSValue::Null => Value::Null,
        JSValue::Boolean(value) => value.into(),
        // Whole numbers without `.0`, while they are exact.
        JSValue::Number(value) if value.fract() == 0.0 && value.abs() < 9e15 => {
            (value as i64).into()
        }
        JSValue::Number(value) => value.into(),
        JSValue::String(value)
        | JSValue::Element(value)
        | JSValue::ShadowRoot(value)
        | JSValue::Frame(value)
        | JSValue::Window(value) => value.into(),
        JSValue::Array(values) => values.into_iter().map(json).collect(),
        JSValue::Object(fields) => fields
            .into_iter()
            .map(|(name, value)| (name, json(value)))
            .collect(),
    }
}

impl State {
    /// Does what concerns the page alone; the rest belongs to the host of all windows.
    pub(in crate::window) fn control(
        &mut self,
        call: ControlCall,
        reply: UiReply,
        runtime: &tokio::runtime::Handle,
    ) {
        // A script given to a document on its way in is never answered.
        if !self.page_ready.get() {
            let loading = io::Error::new(io::ErrorKind::WouldBlock, "The page is still loading");
            return reply.finish(Err(loading));
        }
        let done = match call {
            ControlCall::Screenshot { path } => {
                let runtime = runtime.clone();
                self.webview
                    .take_screenshot(None, move |image| match image {
                        Err(error) => reply.finish(Err(io::Error::other(format!("{error:?}")))),
                        // Packing the picture would hold up the window.
                        Ok(image) => drop(runtime.spawn_blocking(move || {
                            let size = serde_json::json!({
                                "path": path, "width": image.width(), "height": image.height(),
                            });
                            let saved = image.save_with_format(&path, image::ImageFormat::Png);
                            reply.finish(saved.map(|()| size).map_err(io::Error::other));
                        })),
                    });
                return;
            }
            ControlCall::Eval { script } => {
                self.webview.evaluate_javascript(script, move |value| {
                    reply.finish(
                        value
                            .map(json)
                            .map_err(|error| io::Error::other(format!("{error:?}"))),
                    );
                });
                return;
            }
            ControlCall::Pointer {
                x,
                y,
                action,
                button,
            } => {
                self.point(x, y, action, button);
                Ok(())
            }
            ControlCall::Wheel { x, y, dx, dy } => {
                let (point, scale) = (self.device_point(x, y), self.page_scale());
                // The engine counts the other way: up and left are positive.
                let delta = WheelDelta {
                    x: -dx * scale,
                    y: -dy * scale,
                    z: 0.0,
                    mode: WheelMode::DeltaPixel,
                };
                self.webview
                    .notify_input_event(InputEvent::Wheel(WheelEvent::new(
                        delta,
                        point.into(),
                        Modifiers::empty(),
                    )));
                Ok(())
            }
            ControlCall::Key { chord: text } => {
                chord(&text).map(|(key, code, modifiers)| self.press(key, code, modifiers))
            }
            ControlCall::Text { text } => {
                for letter in text.chars() {
                    match letter {
                        '\r' => {}
                        '\n' => {
                            self.press(Key::Named(NamedKey::Enter), Code::Enter, Modifiers::empty())
                        }
                        _ => self.press(
                            Key::Character(letter.to_string()),
                            code_of(letter),
                            Modifiers::empty(),
                        ),
                    }
                }
                Ok(())
            }
            ControlCall::Resize { .. } | ControlCall::Windows | ControlCall::Close => {
                Err(io::Error::other("Not a call for one page"))
            }
        };
        reply.finish(done.map(|()| Value::Null));
    }

    fn page_scale(&self) -> f64 {
        self.window.scale_factor() * f64::from(self.webview.page_zoom())
    }

    fn device_point(&self, x: f64, y: f64) -> DevicePoint {
        let scale = self.page_scale();
        DevicePoint::new((x * scale) as f32, (y * scale) as f32)
    }

    fn point(&mut self, x: f64, y: f64, action: PointerAction, button: PointerButton) {
        let point = self.device_point(x, y);
        let action = match action {
            PointerAction::Move => {
                self.webview
                    .notify_input_event(InputEvent::MouseMove(MouseMoveEvent::new(point.into())));
                return;
            }
            PointerAction::Down => MouseButtonAction::Down,
            PointerAction::Up => MouseButtonAction::Up,
        };
        let button = match button {
            PointerButton::Left => MouseButton::Primary,
            PointerButton::Right => MouseButton::Secondary,
            PointerButton::Middle => MouseButton::Auxiliary,
        };
        self.webview
            .notify_input_event(InputEvent::MouseButton(MouseButtonEvent::new(
                action,
                button,
                point.into(),
            )));
    }

    fn press(&mut self, key: Key, code: Code, modifiers: Modifiers) {
        for state in [KeyState::Down, KeyState::Up] {
            let action = (state == KeyState::Down)
                .then(|| clipboard_action(&key, code, modifiers))
                .flatten();
            let id = self.webview.notify_input_event(InputEvent::Keyboard(
                KeyboardEvent::new_without_event(
                    state,
                    key.clone(),
                    code,
                    Location::Standard,
                    modifiers,
                    false,
                    false,
                ),
            ));
            if let Some(action) = action {
                self.clipboard_keys.wait(id, action);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chords_name_a_key_its_place_and_the_modifiers() {
        let read = |text: &str| chord(text).unwrap();
        let none = Modifiers::empty();
        let letter = |text: &str| Key::Character(text.to_owned());
        assert_eq!(read("a"), (letter("a"), Code::KeyA, none));
        assert_eq!(read("7"), (letter("7"), Code::Digit7, none));
        assert_eq!(read("Space"), (letter(" "), Code::Space, none));
        assert_eq!(
            read("Enter"),
            (Key::Named(NamedKey::Enter), Code::Enter, none)
        );
        assert_eq!(
            read("ctrl+f"),
            (letter("f"), Code::KeyF, Modifiers::CONTROL)
        );
        assert_eq!(
            read("Ctrl+Shift+f"),
            (
                letter("F"),
                Code::KeyF,
                Modifiers::CONTROL | Modifiers::SHIFT
            )
        );
        assert_eq!(
            read("Shift+ArrowDown"),
            (
                Key::Named(NamedKey::ArrowDown),
                Code::ArrowDown,
                Modifiers::SHIFT
            )
        );
        assert_eq!(read("+"), (letter("+"), Code::Unidentified, none));
        assert_eq!(
            read("Ctrl++"),
            (letter("+"), Code::Unidentified, Modifiers::CONTROL)
        );
        for wrong in ["", "Hyper+a", "NoSuchKey", "Ctrl+NoSuchKey"] {
            assert!(chord(wrong).is_err(), "{wrong:?}");
        }
    }

    #[test]
    fn script_values_become_json() {
        let value = JSValue::Array(vec![
            JSValue::Number(5.0),
            JSValue::Number(0.5),
            JSValue::Number(f64::NAN),
            JSValue::String("x".to_owned()),
            JSValue::Boolean(true),
            JSValue::Undefined,
        ]);
        assert_eq!(
            json(value),
            serde_json::json!([5, 0.5, null, "x", true, null])
        );
    }

    #[test]
    fn calls_are_read_strictly() {
        let read = |text: &str| serde_json::from_str::<ControlCall>(text);
        assert_eq!(
            read(r#"{"do":"pointer","x":1,"y":2,"action":"down"}"#).unwrap(),
            ControlCall::Pointer {
                x: 1.0,
                y: 2.0,
                action: PointerAction::Down,
                button: PointerButton::Left
            }
        );
        assert!(read(r#"{"do":"text","text":"a","more":1}"#).is_err());
        assert!(read(r#"{"do":"format"}"#).is_err());
    }
}
