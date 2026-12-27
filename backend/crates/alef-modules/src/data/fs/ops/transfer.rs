// SPDX-License-Identifier: MIT OR Apache-2.0
//! Runs a transfer for a call. Without progress the call lasts as long as the work and its
//! cancellation stops it; with progress the call answers with a stream of `TransferProgress` whose
//! end is the end of the work, and closing the stream stops it.
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

use alef_core::{
    registry::{command::Reply, context::CallContext},
    AlefError, ErrorCode,
};
use tokio::sync::watch;

use super::{super::meta::dto::TransferProgress, tree::Watcher};

/// How often the page is told at most.
const PACE: Duration = Duration::from_millis(100);

/// Tells the work to stop when the future that owns it is dropped.
struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

pub(in crate::data::fs) async fn run(
    ctx: &CallContext,
    progress: bool,
    work: impl FnOnce(&Watcher<'_>) -> Result<(), AlefError> + Send + 'static,
) -> Result<Reply, AlefError> {
    let stop = Arc::new(AtomicBool::new(false));
    let owner = StopOnDrop(stop.clone());
    if !progress {
        let cancel = ctx.cancel().clone();
        super::super::blocking(move || {
            work(&Watcher {
                cancelled: &|| cancel.is_cancelled() || stop.load(Ordering::SeqCst),
                report: None,
            })
        })
        .await?;
        drop(owner);
        return Ok(Reply::Json(serde_json::Value::Null));
    }
    let (writer, id) = ctx.streams().open_outgoing();
    let (told, mut news) = watch::channel(TransferProgress::default());
    let mut job = tokio::task::spawn_blocking(move || {
        work(&Watcher {
            cancelled: &|| stop.load(Ordering::SeqCst),
            report: Some(&|done| {
                told.send_replace(done);
            }),
        })
    });
    tokio::spawn(async move {
        let _owner = owner;
        let result = loop {
            tokio::select! {
                biased;
                result = &mut job => break result,
                () = writer.closed() => return,
                () = tokio::time::sleep(PACE) => {
                    if news.has_changed().unwrap_or(false) {
                        let done = *news.borrow_and_update();
                        if writer.send_json(serde_json::json!(done)).await.is_err() {
                            return;
                        }
                    }
                }
            }
        };
        match result {
            Ok(Ok(())) => {
                let done = *news.borrow_and_update();
                let _ = writer.send_json(serde_json::json!(done)).await;
                writer.end();
            }
            Ok(Err(error)) => writer.error(error),
            Err(error) => writer.error(AlefError::new(ErrorCode::Internal, format!("fs: {error}"))),
        }
    });
    crate::json(&serde_json::json!({ "stream": id.0 }))
}
