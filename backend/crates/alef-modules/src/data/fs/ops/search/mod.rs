// SPDX-License-Identifier: MIT OR Apache-2.0
//! `fs.search`: a folder is walked on several threads and what matches is told as it is found. The
//! walk sees what `fs.readDir` and `fs.readFile` would show: every folder and every file that is
//! read goes through the same check of rights as if the application asked for it by name.
use std::{
    path::Path,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};

use alef_core::{
    registry::{command::Reply, context::CallContext},
    AlefError, ErrorCode,
};
use serde::Deserialize;
use tokio::sync::mpsc;

use super::super::{
    meta::dto::{SearchFrame, SearchHit},
    space::Place,
};
use super::FRAME_LIMIT;
use matcher::Matcher;

mod matcher;
mod walk;

#[cfg(test)]
mod tests;

/// How often the page hears of the search, found anything or not.
const PACE: Duration = Duration::from_millis(100);
/// The most hits of one frame.
const FRAME: usize = 500;

/// How the text of a pattern is read.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(in crate::data::fs) enum Kind {
    /// The text as it is.
    #[default]
    Text,
    /// `*` any characters, `?` one; a name is matched whole, and `;` parts several masks.
    Mask,
    Regex,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(in crate::data::fs) struct Pattern {
    pub text: String,
    #[serde(default)]
    pub kind: Kind,
    #[serde(default)]
    pub case_sensitive: bool,
}

/// A range of time in milliseconds since the Unix epoch, ends included; an absent end is open.
#[derive(Debug, Default, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::data::fs) struct Span {
    pub from: Option<f64>,
    pub to: Option<f64>,
}

/// The arguments of `fs.search`; what is absent does not narrow.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::data::fs) struct Query {
    pub path: String,
    pub name: Option<Pattern>,
    pub content: Option<Pattern>,
    pub modified: Option<Span>,
    pub created: Option<Span>,
    pub accessed: Option<Span>,
    /// Whether hidden entries are found and hidden folders are walked.
    #[serde(default)]
    pub hidden: bool,
    /// The search ends when so much is found.
    pub limit: Option<u32>,
}

/// What the walk has done so far; read while it runs.
#[derive(Debug, Default)]
struct Tally {
    /// Entries looked at.
    scanned: AtomicU64,
    /// Folders and files that could not be looked into.
    skipped: AtomicU64,
    /// Whether the search ended at its limit.
    truncated: AtomicBool,
}

impl Tally {
    fn frame(&self, hits: Vec<SearchHit>) -> serde_json::Value {
        let frame = SearchFrame {
            hits,
            scanned: self.scanned.load(Ordering::Relaxed),
            skipped: self.skipped.load(Ordering::Relaxed),
            truncated: self.truncated.load(Ordering::Relaxed),
        };
        serde_json::to_value(&frame).unwrap_or_default()
    }
}

/// Starts the walk of `root` and answers with a stream of `SearchFrame`; closing the stream stops
/// it. `gate` says where a folder or a file met on the way lies, and nothing for a refused one.
pub(in crate::data::fs) fn start(
    ctx: &CallContext,
    root: Place,
    query: &Query,
    gate: impl Fn(&Path) -> Option<Place> + Send + Sync + 'static,
) -> Result<Reply, AlefError> {
    let matcher = Matcher::new(query)?;
    let (writer, id) = ctx.streams().open_outgoing();
    let tally = Arc::new(Tally::default());
    let stop = Arc::new(AtomicBool::new(false));
    let (hits, mut found) = mpsc::channel(FRAME * 2);
    let walking = tokio::task::spawn_blocking({
        let (tally, stop) = (tally.clone(), stop.clone());
        move || {
            walk::walk(root, &matcher, &gate, &tally, &stop, &|hit| {
                hits.blocking_send(hit).is_ok()
            })
        }
    });
    tokio::spawn(async move {
        let mut batch = Vec::new();
        let mut bytes = 0usize;
        let mut tick = tokio::time::interval(PACE);
        loop {
            tokio::select! {
                () = writer.closed() => return stop.store(true, Ordering::SeqCst),
                hit = found.recv() => match hit {
                    Some(hit) => {
                        let size = match serde_json::to_vec(&hit) {
                            Ok(encoded) => encoded.len(),
                            Err(error) => {
                                stop.store(true, Ordering::SeqCst);
                                writer.fail(AlefError::new(ErrorCode::Internal, error.to_string()));
                                return;
                            }
                        };
                        // A frame must stay below the window; close the batch before a hit would
                        // overflow it. One hit heavier than a whole frame is told as an error.
                        if size > FRAME_LIMIT {
                            if !batch.is_empty() {
                                let frame = tally.frame(std::mem::take(&mut batch));
                                let _ = writer.send_json(frame).await;
                            }
                            stop.store(true, Ordering::SeqCst);
                            writer.fail(AlefError::new(
                                ErrorCode::InvalidArgument,
                                "entry exceeds stream frame limit",
                            ));
                            return;
                        }
                        if !batch.is_empty() && bytes + size > FRAME_LIMIT {
                            let frame = tally.frame(std::mem::take(&mut batch));
                            if writer.send_json(frame).await.is_err() {
                                return stop.store(true, Ordering::SeqCst);
                            }
                            bytes = 0;
                        }
                        bytes += size + 1;
                        batch.push(hit);
                        if batch.len() < FRAME {
                            continue;
                        }
                    }
                    None => break,
                },
                _ = tick.tick() => {}
            }
            let frame = tally.frame(std::mem::take(&mut batch));
            bytes = 0;
            if writer.send_json(frame).await.is_err() {
                return stop.store(true, Ordering::SeqCst);
            }
        }
        match walking.await {
            Ok(()) => {
                let _ = writer.send_json(tally.frame(batch)).await;
                writer.end();
            }
            Err(error) => writer.fail(AlefError::new(
                ErrorCode::Internal,
                format!("fs: {error}"),
            )),
        }
    });
    crate::json(&serde_json::json!({ "stream": id.0 }))
}
