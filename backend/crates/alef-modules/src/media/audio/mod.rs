// SPDX-License-Identifier: MIT OR Apache-2.0
//! The `audio` commands: opening a sink the page writes its samples to. Opening needs the `audio`
//! permission; the samples arrive as the body of `audio.write` and are only counted, never kept.
use std::{future::Future, pin::Pin, sync::Arc, sync::Mutex, time::Duration};

use alef_core::session::BlockingExecutor;
use alef_core::{
    ids::{ResourceId, StreamId},
    registry::{context::CallContext, dispatch::Registry},
    security::permissions::Permission,
    session::resources::Resource,
    AlefError, ErrorCode,
};
use bytes::Bytes;
use serde::Deserialize;
use serde_json::json;

use crate::{json, media::invalid};

use super::{device::backend::AudioBackend, substituted};

/// The fold's outcome, published exactly once by the publisher task: `Ok(())` after the input
/// drained, or the error the fold ended with (a refused chunk, a panic, a canceled job). Closers
/// only wait for the cell; a timeout never writes into it, so a later closer waits on the same
/// completion instead of reporting partial statistics.
#[derive(Default)]
struct DoneState {
    outcome: Mutex<Option<Result<(), AlefError>>>,
    notify: tokio::sync::Notify,
}

impl DoneState {
    /// Publishes the first outcome; later publications (there should be none) are ignored.
    fn publish(&self, outcome: Result<(), AlefError>) {
        let mut cell = self.outcome.lock().unwrap_or_else(|e| e.into_inner());
        if cell.is_none() {
            *cell = Some(outcome);
        }
        drop(cell);
        self.notify.notify_waiters();
    }

    /// Resolves with the published outcome; never resolves while the fold is still running.
    async fn settled(&self) -> Result<(), AlefError> {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(outcome) = self
                .outcome
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
            {
                return outcome;
            }
            notified.as_mut().await;
        }
    }
}

/// How long a close waits for the fold to drain before it answers `TIMEOUT`.
const DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// How long the resource cleanup waits for each step (the fold, the forwarder, the publisher).
const CLEANUP_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// How long `audio.close` waits for the playback ring to drain into the device.
const PLAYBACK_DRAIN_TIMEOUT: Duration = Duration::from_secs(1);

/// Awaits both tasks of an opened sink, then removes and drops the resource (the drain above
/// already did its teardown work; its close would wait on the same `closing` lock).
async fn tear_down(ctx: &CallContext, id: ResourceId) {
    let (forwarder, publisher) = ctx
        .resources()
        .with_as::<AudioSinkHandle, _>(id, |handle| {
            (
                handle
                    .forwarder
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take(),
                handle
                    .publisher
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take(),
            )
        })
        .unwrap_or((None, None));
    let _ = tokio::time::timeout(DRAIN_TIMEOUT, async move {
        if let Some(forwarder) = forwarder {
            let _ = forwarder.await;
        }
        if let Some(publisher) = publisher {
            let _ = publisher.await;
        }
    })
    .await;
    if let Ok(resource) = ctx.resources().take(id) {
        drop(resource);
    }
}

/// A sink the page opened. The checksum runs in an admitted blocking job (the fold) that owns
/// the sink writes for the stream's lifetime; closing it (explicitly, or at the teardown of the
/// session) terminates the input, drains everything the consumer accepted, waits for the fold's
/// outcome and joins both tasks, so a later write answers `Closed`. Closes serialize on
/// `closing`: a concurrent close waits on the same completion instead of bypassing it.
struct AudioSinkHandle {
    sink: super::device::backend::AudioSink,
    stream_id: StreamId,
    /// The fold's shared completion; closers wait on it and never take it away.
    done: Arc<DoneState>,
    closing: Arc<tokio::sync::Mutex<()>>,
    /// The chunk forwarder; kept so the teardown can await it.
    forwarder: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// The fold's publisher: holds the fold's result receiver from spawn, so the executor never
    /// sees the receiver dropped while the fold is still queued, and turns the fold's outcome
    /// (write error, panic, cancellation) into the shared cell.
    publisher: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl Resource for AudioSinkHandle {
    fn close(self: Box<Self>) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        Box::pin(async move {
            let _guard = self.closing.lock().await;
            // Closing the output ring up front unblocks a fold stuck on a full ring without
            // waiting for the playback drain.
            if let Some(ring) = self.sink.output() {
                ring.close();
            }
            // Session::close terminates the streams before the resources; the forwarder then ends,
            // the fold drains the handoff and the publisher records the outcome. A fold that is
            // still unsettled after the wait is cut off here: aborting the forwarder drops the
            // reader (the input ends) and the handoff sender (the fold ends after what it holds),
            // and an abandoned publisher is aborted too, so no task outlives the resource.
            let settled = tokio::time::timeout(CLEANUP_WAIT, self.done.settled())
                .await
                .is_ok();
            let forwarder = self
                .forwarder
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            if let Some(forwarder) = forwarder {
                if !settled {
                    forwarder.abort();
                }
                let _ = tokio::time::timeout(CLEANUP_WAIT, forwarder).await;
            }
            let publisher = self
                .publisher
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            if let Some(mut publisher) = publisher {
                if tokio::time::timeout(CLEANUP_WAIT, &mut publisher)
                    .await
                    .is_err()
                {
                    publisher.abort();
                }
            }
            let _ = self.sink.try_close();
        })
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteArgs {
    sink: u64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CloseArgs {
    sink: u64,
}

pub(crate) fn register(
    registry: &mut Registry,
    backend: Arc<dyn AudioBackend>,
) -> Result<(), AlefError> {
    register_on(registry, backend, crate::media::executor())
}

/// The same commands on an explicit budget; the tests use an isolated one.
pub(crate) fn register_on(
    registry: &mut Registry,
    backend: Arc<dyn AudioBackend>,
    executor: &BlockingExecutor,
) -> Result<(), AlefError> {
    let executor = executor.clone();
    let open = backend.clone();
    registry
        .command::<()>("audio.open")?
        .permission(Permission::Audio, |_| None)
        .substitutes()
        .handler(move |ctx, ()| {
            let backend = open.clone();
            let executor = executor.clone();
            async move {
                substituted(&ctx, "audio")?;
                // The sink opens on the budget, and the fold job is admitted before the consumer
                // exists, so a full budget refuses with `Busy` and nothing is created.
                let sink = executor.submit(move || backend.open())?.result().await??;
                let (mut reader, stream_id) = ctx.streams().open_incoming_reader();
                // A small handoff: the fold may fall a few chunks behind, and then the bounded
                // incoming stream slows the page instead of buffering without limit.
                let (chunks_tx, mut chunks_rx) = tokio::sync::mpsc::channel::<Bytes>(8);
                let done = Arc::new(DoneState::default());
                let folding = sink.clone();
                let fold = match executor.submit(move || {
                    // The fold owns the checksum for the stream's lifetime: every accepted chunk
                    // is written here, off the Tokio worker, until the input ends or the sink
                    // refuses.
                    loop {
                        match chunks_rx.blocking_recv() {
                            Some(chunk) => {
                                if let Err(error) = folding.write(&chunk) {
                                    break Err(error);
                                }
                            }
                            None => break Ok(()),
                        }
                    }
                }) {
                    Ok(fold) => fold,
                    Err(error) => {
                        let _ = ctx.streams().close(stream_id);
                        return Err(error);
                    }
                };
                // The publisher holds the fold's result receiver from spawn (so a queued fold is
                // never skipped) and turns the fold's outcome into the shared cell.
                let publisher = tokio::spawn({
                    let done = done.clone();
                    async move {
                        let outcome = fold.result().await.and_then(|outcome| outcome);
                        done.publish(outcome);
                    }
                });
                let forwarder = tokio::spawn(async move {
                    while let Some(Ok(chunk)) = reader.recv().await {
                        if chunks_tx.send(chunk).await.is_err() {
                            break;
                        }
                    }
                });
                let sink_id = match ctx.resources().insert(Box::new(AudioSinkHandle {
                    sink: sink.clone(),
                    stream_id,
                    done,
                    closing: Arc::new(tokio::sync::Mutex::new(())),
                    forwarder: Mutex::new(Some(forwarder)),
                    publisher: Mutex::new(Some(publisher)),
                })) {
                    Ok(sink_id) => sink_id,
                    // The box drops and the tasks cascade to an end: the stream closes, the
                    // forwarder ends, the sender drops, the fold ends, the publisher publishes.
                    Err(error) => {
                        let _ = ctx.streams().close(stream_id);
                        return Err(error);
                    }
                };
                json(&json!({ "sink": sink_id.0, "stream": stream_id.0, "rate": sink.rate() }))
            }
        })?;
    registry
        .command::<WriteArgs>("audio.write")?
        .handler(move |ctx, args| async move {
            let body = ctx
                .body()
                .ok_or_else(|| invalid("audio.write needs its samples as the body".to_owned()))?
                .clone();
            let sink = ctx
                .resources()
                .with_as::<AudioSinkHandle, _>(ResourceId(args.sink), |handle| handle.sink.clone())
                .map_err(|_| {
                    AlefError::new(ErrorCode::Closed, "the audio sink is closed already")
                })?;
            let written = crate::media::executor()
                .submit(move || sink.write(&body))?
                .result()
                .await??;
            json(&json!({ "sink": args.sink, "samples": written }))
        })?;
    registry
        .command::<CloseArgs>("audio.close")?
        .handler(move |ctx, args| async move {
            let id = ResourceId(args.sink);
            // Close drains the queued writes first and refuses unknown or foreign ids with
            // NOT_FOUND, leaving the resource alone.
            let (sink, stream_id, done, closing) =
                ctx.resources()
                    .with_as::<AudioSinkHandle, _>(id, |handle| {
                        (
                            handle.sink.clone(),
                            handle.stream_id,
                            handle.done.clone(),
                            handle.closing.clone(),
                        )
                    })?;
            // One closer at a time: a concurrent close waits here and reports the same outcome.
            let _guard = closing.lock().await;
            // Terminate the input; the reader drains what is queued, the forwarder finishes, the
            // fold drains the handoff and the publisher records the outcome.
            ctx.streams().close(stream_id)?;
            // A timeout leaves the cell and both task handles in the resource: a later close (or
            // the teardown) waits on the same completion instead of reporting partial statistics.
            match tokio::time::timeout(DRAIN_TIMEOUT, done.settled()).await {
                Err(_elapsed) => {
                    return Err(AlefError::new(
                        ErrorCode::Timeout,
                        "the audio sink did not drain in time",
                    ));
                }
                // A receiver error is never swallowed: a canceled or panicked fold is a real
                // error. Closers already waiting on the guard read it from the same cell; once
                // the resource is gone a later closer gets `NOT_FOUND`, like any closed id.
                Ok(Err(error)) => {
                    tear_down(&ctx, id).await;
                    return Err(error);
                }
                Ok(Ok(())) => {}
            }
            // Let the device consume what was queued before the sink closes; never on teardown.
            let drain_sink = sink.clone();
            let _ = tokio::task::spawn_blocking(move || {
                drain_sink.drain_output(PLAYBACK_DRAIN_TIMEOUT);
            })
            .await;
            // The drain above did the teardown work; drop the resource without closing it again
            // (its close would wait on the same `closing` lock).
            tear_down(&ctx, id).await;
            let overruns = sink.output().map(|ring| ring.overruns()).unwrap_or(0);
            let (samples, checksum) = sink.try_close()?;
            // The checksum goes out as hex: a u64 does not survive a JSON number exactly.
            json(&json!({
                "sink": args.sink,
                "samples": samples,
                "checksum": super::device::backend::AudioSink::checksum_hex(checksum),
                "overruns": overruns,
            }))
        })?;
    Ok(())
}

#[cfg(test)]
mod tests;
