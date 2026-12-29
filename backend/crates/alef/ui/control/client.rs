// SPDX-License-Identifier: MIT OR Apache-2.0
//! The side of `alef control`: turns a command into calls and prints the answer.
use std::path::Path;
use std::time::{Duration, Instant};

use alef_broker::ipc::{token::load_existing_token, Client};
use alef_runtime::{ControlCall, PointerAction, PointerButton};
use serde_json::Value;

use super::args::{ControlCommand, Target, Verb};
use super::{endpoint, log, page, Answer, Request};

/// Longer than the application lets one call take.
const ANSWER_LIMIT: Duration = Duration::from_secs(40);
const POLL: Duration = Duration::from_millis(100);

struct Channel {
    client: Client,
    window: Option<String>,
}

impl Channel {
    fn open(base: &Path, command: &ControlCommand) -> Result<Self, String> {
        let absent = |why: String| {
            format!(
                "no application answers to --control {} ({why})",
                command.name
            )
        };
        let endpoint = endpoint(base, &command.name);
        let token = load_existing_token(&endpoint).map_err(|e| absent(e.to_string()))?;
        let mut client = Client::connect(&endpoint, &token).map_err(|e| absent(e.to_string()))?;
        client
            .set_read_timeout(Some(ANSWER_LIMIT))
            .map_err(|e| e.to_string())?;
        Ok(Self {
            client,
            window: command.window.clone(),
        })
    }

    fn call(&mut self, call: ControlCall) -> Result<Value, String> {
        self.ask(&Request::Window {
            label: self.window.clone(),
            call,
        })
    }

    fn ask(&mut self, request: &Request) -> Result<Value, String> {
        let body = serde_json::to_vec(request).map_err(|e| e.to_string())?;
        self.client.send_raw(&body).map_err(|e| e.to_string())?;
        let answer = self.client.recv_raw().map_err(|e| e.to_string())?;
        match serde_json::from_slice(&answer).map_err(|e| e.to_string())? {
            Answer::Value(value) => Ok(value),
            Answer::Error(error) => Err(error),
        }
    }

    fn eval(&mut self, script: impl Into<String>) -> Result<Value, String> {
        self.call(ControlCall::Eval {
            script: script.into(),
        })
    }

    /// The middle of the target, or `None` when the page does not show it.
    fn find(&mut self, target: &Target) -> Result<Option<(f64, f64)>, String> {
        if let Target::Point(x, y) = target {
            return Ok(Some((*x, *y)));
        }
        let place = self.eval(page::locate(target))?;
        Ok(place[0].as_f64().zip(place[1].as_f64()))
    }

    fn at(&mut self, target: &Target) -> Result<(f64, f64), String> {
        self.find(target)?
            .ok_or_else(|| format!("the page does not show {target:?}"))
    }

    fn pointer(
        &mut self,
        (x, y): (f64, f64),
        action: PointerAction,
        button: PointerButton,
    ) -> Result<(), String> {
        self.call(ControlCall::Pointer {
            x,
            y,
            action,
            button,
        })
        .map(drop)
    }
}

/// Runs the command; the result is what to print.
pub fn run(base: &Path, command: ControlCommand) -> Result<String, String> {
    if let Verb::Wait { target, timeout } = &command.verb {
        return wait(base, &command, target, *timeout);
    }
    let mut app = Channel::open(base, &command)?;
    let left = PointerButton::Left;
    let value = match command.verb {
        Verb::Screenshot(path) => {
            let path = std::path::absolute(&path).map_err(|e| e.to_string())?;
            app.call(ControlCall::Screenshot { path })?
        }
        Verb::Click {
            target,
            button,
            double,
        } => {
            let at = app.at(&target)?;
            app.pointer(at, PointerAction::Move, button)?;
            for _ in 0..=u8::from(double) {
                app.pointer(at, PointerAction::Down, button)?;
                app.pointer(at, PointerAction::Up, button)?;
            }
            Value::Null
        }
        Verb::Move(target) => {
            let at = app.at(&target)?;
            app.pointer(at, PointerAction::Move, left)?;
            Value::Null
        }
        Verb::Drag(from, to) => {
            let (from, to) = (app.at(&from)?, app.at(&to)?);
            app.pointer(from, PointerAction::Move, left)?;
            app.pointer(from, PointerAction::Down, left)?;
            // Pages start a drag after a few pixels, so it goes in steps.
            for step in 1..=10 {
                let part = f64::from(step) / 10.0;
                let at = (
                    from.0 + (to.0 - from.0) * part,
                    from.1 + (to.1 - from.1) * part,
                );
                app.pointer(at, PointerAction::Move, left)?;
            }
            app.pointer(to, PointerAction::Up, left)?;
            Value::Null
        }
        Verb::Scroll { target, dx, dy } => {
            let (x, y) = app.at(&target)?;
            app.call(ControlCall::Wheel { x, y, dx, dy })?
        }
        Verb::Type(text) => app.call(ControlCall::Text { text })?,
        Verb::Key(chord) => app.call(ControlCall::Key { chord })?,
        Verb::Eval(script) => app.eval(script)?,
        Verb::Tree => app.eval(page::TREE)?,
        Verb::Text => app.eval(page::TEXT)?,
        Verb::Size(width, height) => app.call(ControlCall::Resize { width, height })?,
        Verb::Windows => app.call(ControlCall::Windows)?,
        Verb::Close => app.call(ControlCall::Close)?,
        Verb::Log { limit, level } => {
            return log::lines(app.ask(&Request::Log { limit, level })?);
        }
        Verb::Wait { .. } => Value::Null,
    };
    Ok(match value {
        Value::Null => String::new(),
        Value::String(text) => text,
        value => value.to_string(),
    })
}

/// Waits for the application to answer and for the page to show the target.
fn wait(
    base: &Path,
    command: &ControlCommand,
    target: &Target,
    timeout: Duration,
) -> Result<String, String> {
    let deadline = Instant::now() + timeout;
    let mut app = None;
    loop {
        // The page may be between two documents: any failure is tried again until the deadline.
        let failure = match app.take().map_or_else(|| Channel::open(base, command), Ok) {
            Err(error) => error,
            Ok(mut open) => {
                let found = match target {
                    Target::Point(..) => open.eval("document.readyState").map(|_| Some((0.0, 0.0))),
                    _ => open.find(target),
                };
                match found {
                    Ok(Some(_)) => return Ok(String::new()),
                    Ok(None) => {
                        app = Some(open);
                        format!("the page does not show {target:?}")
                    }
                    Err(error) => error,
                }
            }
        };
        if Instant::now() >= deadline {
            return Err(format!("timed out: {failure}"));
        }
        std::thread::sleep(POLL);
    }
}
