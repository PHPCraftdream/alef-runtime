// SPDX-License-Identifier: MIT OR Apache-2.0
//! The console of the pages in the log of the application, and the reading of that log from outside.
use std::path::Path;
use std::sync::mpsc::{sync_channel, SyncSender};
use std::sync::Arc;
use std::time::Duration;

use alef_modules::data::log::{Level, LogRecord, LogStore, ReadOptions};
use alef_runtime::{PageLevel, PageLog};
use serde_json::{json, Value};

/// Messages waiting to be written; more than that at once are dropped rather than hold up the page.
const WAITING: usize = 1024;

/// How long the end of the application waits for the last messages.
const FLUSH_LIMIT: Duration = Duration::from_secs(1);

enum Message {
    Said(PageLevel, String),
    /// Answered once everything said before it is written.
    Flush(SyncSender<()>),
}

/// Waits for the messages of the pages to be written; the process may end after that.
pub struct PageLogEnd(SyncSender<Message>);

impl PageLogEnd {
    pub fn flush(self) {
        let (done, written) = sync_channel(1);
        if self.0.try_send(Message::Flush(done)).is_ok() {
            let _ = written.recv_timeout(FLUSH_LIMIT);
        }
    }
}

/// Writes what the pages say to the log of the application: warnings and errors (uncaught ones too)
/// always, everything when `all`.
pub fn page_log(app_data: &Path, all: bool) -> Result<(PageLog, PageLogEnd), String> {
    let store = LogStore::new(app_data).map_err(|error| error.to_string())?;
    let (sender, messages) = sync_channel(WAITING);
    std::thread::Builder::new()
        .name("page-log".into())
        .spawn(move || {
            for message in messages {
                let (level, message) = match message {
                    Message::Said(level, message) => (level, message),
                    Message::Flush(done) => {
                        let _ = done.send(());
                        continue;
                    }
                };
                let level = match level {
                    PageLevel::Debug => Level::Debug,
                    PageLevel::Info => Level::Info,
                    PageLevel::Warn => Level::Warn,
                    PageLevel::Error => Level::Error,
                };
                let _ = store.write(level, &message, json!({ "source": "page" }));
            }
        })
        .map_err(|error| error.to_string())?;
    let end = PageLogEnd(sender.clone());
    let log: PageLog = Arc::new(move |level, message| {
        if all || matches!(level, PageLevel::Warn | PageLevel::Error) {
            let _ = sender.try_send(Message::Said(level, message));
        }
    });
    Ok((log, end))
}

/// The last records, oldest first.
pub(super) fn read(store: &LogStore, limit: usize, level: Option<Level>) -> Result<Value, String> {
    let found = store
        .read(ReadOptions { limit, level })
        .map_err(|error| error.to_string())?;
    serde_json::to_value(found.records).map_err(|error| error.to_string())
}

/// One record per line: time, level, message, fields.
pub(super) fn lines(records: Value) -> Result<String, String> {
    let records: Vec<LogRecord> =
        serde_json::from_value(records).map_err(|error| error.to_string())?;
    let line = |record: LogRecord| {
        let level = format!("{:?}", record.level).to_uppercase();
        let fields = match record.fields.is_empty() {
            true => String::new(),
            false => format!(" {}", Value::Object(record.fields)),
        };
        format!("{} {level:5} {}{fields}", record.time, record.message)
    };
    Ok(records.into_iter().map(line).collect::<Vec<_>>().join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_console_reaches_the_log_of_the_application() {
        for (all, expected) in [(false, vec!["w", "e"]), (true, vec!["d", "i", "w", "e"])] {
            let folder = tempfile::tempdir().unwrap();
            let (log, end) = page_log(folder.path(), all).unwrap();
            for (level, message) in [
                (PageLevel::Debug, "d"),
                (PageLevel::Info, "i"),
                (PageLevel::Warn, "w"),
                (PageLevel::Error, "e"),
            ] {
                log(level, message.to_owned());
            }
            end.flush();
            let store = LogStore::new(folder.path()).unwrap();
            let records = read(&store, 100, None).unwrap();
            let seen: Vec<LogRecord> = serde_json::from_value(records).unwrap();
            let messages: Vec<_> = seen.iter().map(|record| record.message.as_str()).collect();
            assert_eq!(messages, expected);
            assert_eq!(seen[0].fields["source"], "page");
            let printed = lines(serde_json::to_value(&seen).unwrap()).unwrap();
            assert!(
                printed.ends_with(r#"ERROR e {"source":"page"}"#),
                "{printed}"
            );
        }
    }
}
