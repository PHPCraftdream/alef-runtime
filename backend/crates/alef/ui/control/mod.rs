// SPDX-License-Identifier: MIT OR Apache-2.0
//! Driving a running application from outside: `alef run … --control <NAME>` opens a local channel
//! (the transport of the broker: this user only, no network port) and `alef control <NAME> …` uses it.
//! For debugging: whoever may use the channel acts with the rights of the application.
pub mod args;
pub mod client;
pub mod log;
mod page;
pub mod server;

use std::path::Path;

use alef_broker::ipc::Endpoint;
use alef_modules::data::log::Level;
use alef_runtime::ControlCall;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// What a client asks.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
enum Request {
    /// Of the window with this label, or of the first one.
    Window {
        label: Option<String>,
        call: ControlCall,
    },
    /// The last records of the log of the application.
    Log { limit: usize, level: Option<Level> },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
enum Answer {
    Value(Value),
    Error(String),
}

/// The channel of the application started with `--control <name>`; `base` is the broker's.
fn endpoint(base: &Path, name: &str) -> Endpoint {
    Endpoint::for_session(base, &format!("alef-control/1 name={name}"))
}

/// A name is short plain text: it is typed and compared, never a path.
pub fn check_name(name: &str) -> Result<(), String> {
    let plain = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-';
    if name.is_empty() || name.len() > 32 || name.starts_with('-') || !name.bytes().all(plain) {
        return Err("--control NAME is 1 to 32 characters of a-z, 0-9 and -".to_owned());
    }
    Ok(())
}
