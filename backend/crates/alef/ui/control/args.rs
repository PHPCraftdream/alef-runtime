// SPDX-License-Identifier: MIT OR Apache-2.0
//! The command line of `alef control`.
use std::{ffi::OsString, path::PathBuf, time::Duration};

use alef_modules::data::log::Level;
use alef_runtime::PointerButton;

use super::check_name;

pub const USAGE: &str = "alef control <NAME> [--window <LABEL>] <COMMAND>, where NAME is that of `alef run … --control <NAME>`:\n\
  screenshot <FILE.png>        what the window shows\n\
  click <TARGET> [--right|--middle] [--double]\n\
  move <TARGET>\n\
  drag <TARGET> <TARGET>\n\
  scroll <TARGET> <DY> [<DX>]  pixels; down and right are positive\n\
  type <TEXT>                  into what has the focus\n\
  key <KEY>                    Enter, Ctrl+F, Shift+ArrowDown\n\
  eval <SCRIPT>                prints the value of the script\n\
  wait <TARGET> [--timeout <MS>]\n\
  tree                         what is on the page: centre, size, kind, name\n\
  text                         the text of the page\n\
  log [--limit <N>] [--level <debug|info|warn|error>]\n\
                               the last records of the application log with the page console\n\
  size <WIDTH> <HEIGHT>\n\
  windows\n\
  close\n\
TARGET is `X,Y` (CSS pixels), `text=…` (the exact text or label) or a CSS selector";

/// A place on the page.
#[derive(Clone, Debug, PartialEq)]
pub enum Target {
    Point(f64, f64),
    Text(String),
    Selector(String),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Verb {
    Screenshot(PathBuf),
    Click {
        target: Target,
        button: PointerButton,
        double: bool,
    },
    Move(Target),
    Drag(Target, Target),
    Scroll {
        target: Target,
        dx: f64,
        dy: f64,
    },
    Type(String),
    Key(String),
    Eval(String),
    Wait {
        target: Target,
        timeout: Duration,
    },
    Tree,
    Text,
    Size(f64, f64),
    Windows,
    Close,
    Log {
        limit: usize,
        level: Option<Level>,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct ControlCommand {
    pub name: String,
    pub window: Option<String>,
    pub verb: Verb,
}

fn target(text: String) -> Target {
    let point = text.split_once(',').and_then(|(x, y)| {
        let read = |part: &str| {
            part.trim()
                .parse::<f64>()
                .ok()
                .filter(|value| value.is_finite())
        };
        Some(Target::Point(read(x)?, read(y)?))
    });
    match (point, text.strip_prefix("text=")) {
        (Some(point), _) => point,
        (None, Some(shown)) => Target::Text(shown.to_owned()),
        (None, None) => Target::Selector(text),
    }
}

fn number(text: &str) -> Result<f64, String> {
    text.parse::<f64>()
        .ok()
        .filter(|value| value.is_finite())
        .ok_or_else(|| format!("control: {text:?} is not a number"))
}

/// Parses what follows `control`.
pub fn parse(arguments: impl Iterator<Item = OsString>) -> Result<ControlCommand, String> {
    let mut words = arguments.map(|word| {
        word.into_string()
            .map_err(|_| "control: an argument is not valid text".to_owned())
    });
    let mut next = |what: &str| {
        words
            .next()
            .unwrap_or_else(|| Err(format!("control: {what} is required\n{USAGE}")))
    };
    let name = next("<NAME>")?;
    check_name(&name)?;
    let mut verb = next("<COMMAND>")?;
    let mut window = None;
    if verb == "--window" {
        window = Some(next("<LABEL>")?);
        verb = next("<COMMAND>")?;
    }
    let parsed = match verb.as_str() {
        "screenshot" => Verb::Screenshot(PathBuf::from(next("<FILE.png>")?)),
        "click" => {
            let target = target(next("<TARGET>")?);
            let (mut button, mut double) = (PointerButton::Left, false);
            for word in words.by_ref() {
                match word?.as_str() {
                    "--right" => button = PointerButton::Right,
                    "--middle" => button = PointerButton::Middle,
                    "--double" => double = true,
                    other => return Err(format!("control click: unknown argument {other}")),
                }
            }
            Verb::Click {
                target,
                button,
                double,
            }
        }
        "move" => Verb::Move(target(next("<TARGET>")?)),
        "drag" => Verb::Drag(target(next("<TARGET>")?), target(next("<TARGET>")?)),
        "scroll" => {
            let target = target(next("<TARGET>")?);
            let dy = number(&next("<DY>")?)?;
            let dx = words.next().transpose()?.map_or(Ok(0.0), |x| number(&x))?;
            Verb::Scroll { target, dx, dy }
        }
        "type" => Verb::Type(next("<TEXT>")?),
        "key" => Verb::Key(next("<KEY>")?),
        "eval" => Verb::Eval(next("<SCRIPT>")?),
        "wait" => {
            let target = target(next("<TARGET>")?);
            let timeout = match words.next().transpose()?.as_deref() {
                None => 10_000,
                Some("--timeout") => words
                    .next()
                    .transpose()?
                    .and_then(|text| text.parse::<u64>().ok())
                    .ok_or("control wait: --timeout requires milliseconds")?,
                Some(other) => return Err(format!("control wait: unknown argument {other}")),
            };
            Verb::Wait {
                target,
                timeout: Duration::from_millis(timeout),
            }
        }
        "tree" => Verb::Tree,
        "text" => Verb::Text,
        "size" => Verb::Size(number(&next("<WIDTH>")?)?, number(&next("<HEIGHT>")?)?),
        "windows" => Verb::Windows,
        "close" => Verb::Close,
        "log" => {
            let (mut limit, mut level) = (100, None);
            while let Some(flag) = words.next().transpose()? {
                let given = words
                    .next()
                    .transpose()?
                    .ok_or_else(|| format!("control log: {flag} requires a value"))?;
                match flag.as_str() {
                    "--limit" => {
                        limit = given
                            .parse()
                            .map_err(|_| "control log: --limit requires a number".to_owned())?;
                    }
                    "--level" => {
                        level = Some(
                            serde_json::from_value(given.as_str().into())
                                .map_err(|_| format!("control log: unknown level {given:?}"))?,
                        );
                    }
                    other => return Err(format!("control log: unknown argument {other}")),
                }
            }
            Verb::Log { limit, level }
        }
        other => return Err(format!("control: unknown command {other:?}\n{USAGE}")),
    };
    if let Some(extra) = words.next() {
        return Err(format!("control {verb}: unexpected argument {}", extra?));
    }
    Ok(ControlCommand {
        name,
        window,
        verb: parsed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(words: &[&str]) -> Result<ControlCommand, String> {
        parse(words.iter().map(OsString::from))
    }

    #[test]
    fn targets_are_points_texts_and_selectors() {
        assert_eq!(target("12, 3.5".into()), Target::Point(12.0, 3.5));
        assert_eq!(target("text=1,2".into()), Target::Text("1,2".into()));
        assert_eq!(target("h1, h2".into()), Target::Selector("h1, h2".into()));
    }

    #[test]
    fn commands_are_read() {
        let command = read(&["fm", "--window", "main", "click", "text=OK", "--double"]).unwrap();
        assert_eq!(command.name, "fm");
        assert_eq!(command.window.as_deref(), Some("main"));
        assert_eq!(
            command.verb,
            Verb::Click {
                target: Target::Text("OK".into()),
                button: PointerButton::Left,
                double: true
            }
        );
        assert_eq!(
            read(&["fm", "scroll", "5,6", "-40"]).unwrap().verb,
            Verb::Scroll {
                target: Target::Point(5.0, 6.0),
                dx: 0.0,
                dy: -40.0
            }
        );
        assert_eq!(
            read(&["fm", "wait", "#a", "--timeout", "5"]).unwrap().verb,
            Verb::Wait {
                target: Target::Selector("#a".into()),
                timeout: Duration::from_millis(5)
            }
        );
    }

    #[test]
    fn the_log_takes_a_limit_and_a_level() {
        let log = |limit, level| Verb::Log { limit, level };
        assert_eq!(read(&["fm", "log"]).unwrap().verb, log(100, None));
        assert_eq!(
            read(&["fm", "log", "--level", "warn", "--limit", "5"])
                .unwrap()
                .verb,
            log(5, Some(Level::Warn))
        );
        assert!(read(&["fm", "log", "--level", "loud"]).is_err());
        assert!(read(&["fm", "log", "--limit"]).is_err());
    }

    #[test]
    fn malformed_commands_are_refused() {
        for words in [
            &["Fm", "tree"][..],
            &["../x", "tree"],
            &["fm"],
            &["fm", "format"],
            &["fm", "tree", "more"],
            &["fm", "size", "NaN", "1"],
            &["fm", "click"],
            &["fm", "click", "#a", "--left"],
            &["fm", "wait", "#a", "--timeout", "soon"],
        ] {
            assert!(read(words).is_err(), "{words:?}");
        }
    }
}
