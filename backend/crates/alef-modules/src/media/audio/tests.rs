use super::*;
use crate::media::virtuals::VirtualAudio;
use alef_core::{
    protocol::call::Limits,
    registry::{command::Reply, context::CallContext},
    security::{
        consent::Consent,
        manifest,
        permissions::{PathVars, PermissionSet},
    },
    session::{session::Session, session::SessionManager},
};
use bytes::Bytes;

const WAIT: std::time::Duration = std::time::Duration::from_secs(10);

async fn session() -> Arc<Session> {
    SessionManager::new(Arc::new(|| "test-token".to_owned()), Limits::default())
        .begin_document(1)
        .await
}

fn path_vars() -> PathVars {
    let path = std::env::temp_dir();
    PathVars {
        app_data: path.clone(),
        app_config: path.clone(),
        app_cache: path.clone(),
        home: path.clone(),
        documents: path.clone(),
        downloads: path.clone(),
        desktop: path.clone(),
        temp: path.clone(),
        app: Some(path),
    }
}

fn permissions(audio: bool) -> Arc<PermissionSet> {
    let policy: manifest::Permissions = serde_json::from_value(json!({
        "fs": {"read": [], "write": []},
        "cli": {},
        "net": {"http": [], "socket": []},
        "shell": {"openExternal": []},
        "clipboard": {"read": false},
        "shortcut": {"global": false},
        "secrets": false,
        "app": {"env": []},
        "audio": audio,
    }))
    .unwrap();
    Arc::new(
        PermissionSet::from_manifest(&policy, &path_vars())
            .unwrap()
            .with_consent(Consent::allow_all()),
    )
}

async fn opened() -> (Registry, CallContext, u64) {
    let mut registry = Registry::default();
    register(&mut registry, Arc::new(VirtualAudio)).unwrap();
    let ctx = CallContext::new(session().await, permissions(true));
    let reply = registry
        .dispatch("audio.open", ctx.clone(), serde_json::Value::Null)
        .await
        .expect("the open must succeed");
    let Reply::Json(reply) = reply else {
        panic!("expected a JSON reply");
    };
    (registry, ctx, reply["sink"].as_u64().unwrap())
}

/// An audio backend that hands out one real sink and remembers it, so a test can install the
/// write gate on the very sink the fold owns.
/// An audio backend whose sink reports a negotiated device rate.
#[derive(Debug)]
struct RatedAudio;

impl AudioBackend for RatedAudio {
    fn open(&self) -> Result<crate::media::device::backend::AudioSink, AlefError> {
        let sink = crate::media::device::backend::AudioSink::new();
        sink.set_rate(48_000);
        Ok(sink)
    }
}

#[derive(Debug, Default)]
struct GatedAudio {
    created: Mutex<Option<crate::media::device::backend::AudioSink>>,
}

impl AudioBackend for GatedAudio {
    fn open(&self) -> Result<crate::media::device::backend::AudioSink, AlefError> {
        let sink = crate::media::device::backend::AudioSink::new();
        *self.created.lock().unwrap_or_else(|e| e.into_inner()) = Some(sink.clone());
        Ok(sink)
    }
}

/// A latch that holds the fold's writes until the test sends a release (or drops the sender,
/// which a failing test does); once open it stays open for every later write. The flag turns
/// true when the fold first reaches the gate, so a test can tell that work is really pending.
fn write_gate() -> (
    std::sync::mpsc::Sender<()>,
    std::sync::Arc<dyn Fn() + Send + Sync>,
    Arc<std::sync::atomic::AtomicBool>,
) {
    use std::sync::atomic::{AtomicBool, Ordering};
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let release_rx = Arc::new(Mutex::new(release_rx));
    let opened = Arc::new(AtomicBool::new(false));
    let entered = Arc::new(AtomicBool::new(false));
    let gate = {
        let entered = entered.clone();
        Arc::new(move || {
            entered.store(true, Ordering::SeqCst);
            if opened.load(Ordering::SeqCst) {
                return;
            }
            let _ = release_rx.lock().unwrap_or_else(|e| e.into_inner()).recv();
            opened.store(true, Ordering::SeqCst);
        })
    };
    (release_tx, gate, entered)
}

/// Waits until the fold is parked in the gate, so the queued work is really pending.
async fn parked(entered: &std::sync::atomic::AtomicBool) {
    tokio::time::timeout(WAIT, async {
        while !entered.load(std::sync::atomic::Ordering::SeqCst) {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the fold never reached the gate");
}

/// Opens a sink on a gated backend behind a budget-of-one executor, so the fold's admission
/// is observable; answers the registry, the context, the backend and the sink and stream ids.
async fn opened_gated() -> (Registry, CallContext, Arc<GatedAudio>, u64, u64) {
    let mut registry = Registry::default();
    let gated = Arc::new(GatedAudio::default());
    let executor =
        BlockingExecutor::new(std::num::NonZeroUsize::new(1).expect("non-zero test limit"));
    register_on(&mut registry, gated.clone(), &executor).unwrap();
    let ctx = CallContext::new(session().await, permissions(true));
    let reply = registry
        .dispatch("audio.open", ctx.clone(), serde_json::Value::Null)
        .await
        .expect("the open must succeed");
    let Reply::Json(reply) = reply else {
        panic!("expected a JSON reply");
    };
    (
        registry,
        ctx,
        gated,
        reply["sink"].as_u64().unwrap(),
        reply["stream"].as_u64().unwrap(),
    )
}

fn fnv(bytes: &[u8]) -> u64 {
    let mut checksum = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        checksum ^= u64::from(*byte);
        checksum = checksum.wrapping_mul(0x0000_0100_0000_01b3);
    }
    checksum
}

#[tokio::test]
async fn written_samples_are_counted_and_the_checksum_is_reported_as_hex() {
    let (registry, ctx, sink) = opened().await;
    let first = Bytes::from(vec![0u8, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]);
    let reply = registry
        .dispatch(
            "audio.write",
            ctx.clone().with_body(Some(first.clone())),
            json!({"sink": sink}),
        )
        .await
        .expect("the first write must succeed");
    let Reply::Json(reply) = reply else {
        panic!("expected a JSON reply");
    };
    assert_eq!(reply["samples"], 4);
    let invalid = registry
        .dispatch(
            "audio.write",
            ctx.clone().with_body(Some(Bytes::from_static(&[1, 2, 3]))),
            json!({"sink": sink}),
        )
        .await
        .expect_err("a 3-byte body must be refused");
    assert_eq!(invalid.code, ErrorCode::InvalidArgument);
    let second = Bytes::from(vec![16u8, 17, 18, 19, 20, 21, 22, 23]);
    let reply = registry
        .dispatch(
            "audio.write",
            ctx.clone().with_body(Some(second.clone())),
            json!({"sink": sink}),
        )
        .await
        .expect("the second write must succeed");
    let Reply::Json(reply) = reply else {
        panic!("expected a JSON reply");
    };
    assert_eq!(reply["samples"], 6);
    let mut heard = first.to_vec();
    heard.extend_from_slice(&second);
    let reply = registry
        .dispatch("audio.close", ctx.clone(), json!({"sink": sink}))
        .await
        .expect("the close must succeed");
    let Reply::Json(reply) = reply else {
        panic!("expected a JSON close reply");
    };
    assert_eq!(
        reply["checksum"].as_str().unwrap(),
        crate::media::device::backend::AudioSink::checksum_hex(fnv(&heard))
    );
    let error = registry
        .dispatch(
            "audio.write",
            ctx.clone().with_body(Some(first)),
            json!({"sink": sink}),
        )
        .await
        .expect_err("a closed sink must refuse");
    assert_eq!(error.code, ErrorCode::Closed);
    tokio::time::timeout(WAIT, ctx.session.close())
        .await
        .expect("the session must close in time");
}

#[tokio::test]
async fn audio_close_drains_the_writes_queued_before_it() {
    let (registry, ctx, gated, sink, stream) = opened_gated().await;
    let retained = gated
        .created
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .expect("the open must have created a sink")
        .clone();
    let (release_tx, gate, entered) = write_gate();
    retained.set_write_gate(gate);
    let writer = ctx
        .streams()
        .incoming_writer(StreamId(stream))
        .expect("the stream must be there");
    let mut queued = Vec::new();
    for first in 0u8..8 {
        let chunk = vec![
            first,
            first.wrapping_add(1),
            first.wrapping_add(2),
            first.wrapping_add(3),
        ];
        queued.extend_from_slice(&chunk);
        tokio::time::timeout(WAIT, writer.write(Bytes::from(chunk)))
            .await
            .expect("the write must go through in time")
            .expect("the write must succeed");
    }
    // The fold is parked in the gate with chunk 1 and the rest queued: the close must wait
    // for the drain instead of reporting the partial statistics.
    let closing = {
        let registry = registry.clone();
        let ctx = ctx.clone();
        tokio::spawn(async move {
            tokio::time::timeout(
                WAIT,
                registry.dispatch("audio.close", ctx, json!({"sink": sink})),
            )
            .await
        })
    };
    parked(&entered).await;
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(
        !closing.is_finished(),
        "the close answered while writes were still queued"
    );
    release_tx.send(()).expect("the gate must still be waiting");
    let outcome = tokio::time::timeout(WAIT, closing)
        .await
        .expect("the close must finish in time")
        .expect("the close task must not panic")
        .expect("the close task must answer in time")
        .expect("the close must succeed");
    let Reply::Json(reply) = outcome else {
        panic!("expected a JSON close reply");
    };
    assert_eq!(reply["samples"], 8);
    assert_eq!(
        reply["checksum"].as_str().unwrap(),
        crate::media::device::backend::AudioSink::checksum_hex(fnv(&queued))
    );
    tokio::time::timeout(WAIT, ctx.session.close())
        .await
        .expect("the session must close in time");
}

#[tokio::test]
async fn writing_after_an_explicit_close_is_refused() {
    let (registry, ctx, sink) = opened().await;
    let reply = registry
        .dispatch("audio.close", ctx.clone(), json!({"sink": sink}))
        .await
        .expect("the close must succeed");
    let Reply::Json(reply) = reply else {
        panic!("expected a JSON close reply");
    };
    assert_eq!(reply["samples"], 0);
    let error = registry
        .dispatch(
            "audio.write",
            ctx.clone()
                .with_body(Some(Bytes::from_static(&[0, 0, 0, 0]))),
            json!({"sink": sink}),
        )
        .await
        .expect_err("a closed sink must refuse");
    assert_eq!(error.code, ErrorCode::Closed);
    tokio::time::timeout(WAIT, ctx.session.close())
        .await
        .expect("the session must close in time");
}

#[tokio::test]
async fn writing_to_an_unknown_sink_is_closed() {
    let (registry, ctx, _sink) = opened().await;
    let error = registry
        .dispatch(
            "audio.write",
            ctx.clone()
                .with_body(Some(Bytes::from_static(&[0, 0, 0, 0]))),
            json!({"sink": 999}),
        )
        .await
        .expect_err("an unknown sink must refuse");
    assert_eq!(error.code, ErrorCode::Closed);
    tokio::time::timeout(WAIT, ctx.session.close())
        .await
        .expect("the session must close in time");
}

async fn reply_of(
    registry: &Registry,
    ctx: &CallContext,
    command: &str,
    args: serde_json::Value,
) -> serde_json::Value {
    let reply = registry
        .dispatch(command, ctx.clone(), args)
        .await
        .expect("the command must succeed");
    let Reply::Json(reply) = reply else {
        panic!("expected a JSON reply");
    };
    reply
}

#[tokio::test]
async fn concurrent_closes_both_observe_the_final_statistics() {
    let (registry, ctx, _sink) = opened().await;
    let reply = reply_of(&registry, &ctx, "audio.open", serde_json::Value::Null).await;
    let id = reply["sink"].as_u64().unwrap();
    let stream = reply["stream"].as_u64().unwrap();
    let writer = ctx
        .streams()
        .incoming_writer(StreamId(stream))
        .expect("the stream must be there");
    let mut queued = Vec::new();
    for first in 0u8..8 {
        let chunk = vec![
            first,
            first.wrapping_add(1),
            first.wrapping_add(2),
            first.wrapping_add(3),
        ];
        queued.extend_from_slice(&chunk);
        tokio::time::timeout(WAIT, writer.write(Bytes::from(chunk)))
            .await
            .expect("the write must go through in time")
            .expect("the write must succeed");
    }
    let (first, second) = tokio::join!(
        registry.dispatch("audio.close", ctx.clone(), json!({"sink": id})),
        registry.dispatch("audio.close", ctx.clone(), json!({"sink": id})),
    );
    let Reply::Json(first) = first.expect("the first close must succeed") else {
        panic!("expected a JSON close reply");
    };
    let Reply::Json(second) = second.expect("the second close must succeed") else {
        panic!("expected a JSON close reply");
    };
    let expected = crate::media::device::backend::AudioSink::checksum_hex(fnv(&queued));
    for reply in [&first, &second] {
        assert_eq!(reply["samples"], 8);
        assert_eq!(reply["checksum"].as_str().unwrap(), expected);
    }
    tokio::time::timeout(WAIT, ctx.session.close())
        .await
        .expect("the session must close in time");
}

#[tokio::test]
async fn audio_open_reports_the_configured_rate() {
    let (registry, ctx, _sink) = opened().await;
    let reply = reply_of(&registry, &ctx, "audio.open", serde_json::Value::Null).await;
    assert!(reply.get("rate").is_some());
    assert!(reply["rate"].is_null());
    let mut rated = Registry::default();
    register(&mut rated, Arc::new(RatedAudio)).unwrap();
    let rated_ctx = CallContext::new(session().await, permissions(true));
    let reply = reply_of(&rated, &rated_ctx, "audio.open", serde_json::Value::Null).await;
    assert_eq!(reply["rate"], 48_000);
    tokio::time::timeout(WAIT, ctx.session.close())
        .await
        .expect("the session must close in time");
    tokio::time::timeout(WAIT, rated_ctx.session.close())
        .await
        .expect("the rated session must close in time");
}

#[tokio::test]
async fn a_full_audio_budget_refuses_audio_open_with_busy() {
    let executor =
        BlockingExecutor::new(std::num::NonZeroUsize::new(1).expect("non-zero test limit"));
    let mut registry = Registry::default();
    register_on(&mut registry, Arc::new(VirtualAudio), &executor).unwrap();
    let ctx = CallContext::new(session().await, permissions(true));
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let blocker = executor
        .submit(move || {
            let _ = release_rx.recv_timeout(std::time::Duration::from_secs(10));
        })
        .expect("the blocker must be admitted");
    let error = registry
        .dispatch("audio.open", ctx.clone(), serde_json::Value::Null)
        .await
        .expect_err("a full budget must refuse the open");
    assert_eq!(error.code, ErrorCode::Busy);
    release_tx.send(()).expect("the blocker must be waiting");
    tokio::time::timeout(WAIT, blocker.result())
        .await
        .expect("the blocker must finish in time")
        .expect("the blocker must succeed");
    tokio::time::timeout(WAIT, ctx.session.close())
        .await
        .expect("the session must close in time");
}

#[tokio::test]
async fn teardown_joins_a_consumer_with_queued_writes() {
    let (registry, ctx, gated, _sink, stream) = opened_gated().await;
    let retained = gated
        .created
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .expect("the open must have created a sink")
        .clone();
    let (release_tx, gate, entered) = write_gate();
    retained.set_write_gate(gate);
    let writer = ctx
        .streams()
        .incoming_writer(StreamId(stream))
        .expect("the stream must be there");
    let mut queued = Vec::new();
    for first in 0u8..8 {
        let chunk = vec![
            first,
            first.wrapping_add(1),
            first.wrapping_add(2),
            first.wrapping_add(3),
        ];
        queued.extend_from_slice(&chunk);
        tokio::time::timeout(WAIT, writer.write(Bytes::from(chunk)))
            .await
            .expect("the write must go through in time")
            .expect("the write must succeed");
    }
    // The fold is parked in the gate with chunk 1 and the rest queued, so the teardown has
    // real work to join; only after the gate is released may it finish.
    let teardown = tokio::spawn({
        let teardown_session = ctx.session.clone();
        async move { tokio::time::timeout(WAIT, teardown_session.close()).await }
    });
    parked(&entered).await;
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(
        !teardown.is_finished(),
        "the teardown finished while writes were still queued"
    );
    release_tx.send(()).expect("the gate must still be waiting");
    tokio::time::timeout(WAIT, teardown)
        .await
        .expect("the teardown must finish in time")
        .expect("the teardown task must not panic")
        .expect("the session must close in time");
    // Every queued chunk was written before the sink closed.
    assert_eq!(retained.stats(), (8, fnv(&queued)));
    // The fold's admission permit is free: a new session can open on the same executor.
    let second_ctx = CallContext::new(
        SessionManager::new(Arc::new(|| "test-token".to_owned()), Limits::default())
            .begin_document(2)
            .await,
        permissions(true),
    );
    let reply = reply_of(
        &registry,
        &second_ctx,
        "audio.open",
        serde_json::Value::Null,
    )
    .await;
    assert!(reply["sink"].as_u64().is_some());
    assert!(reply["stream"].as_u64().is_some());
    tokio::time::timeout(WAIT, second_ctx.session.close())
        .await
        .expect("the second session must close in time");
}

#[tokio::test]
async fn a_timed_out_close_does_not_let_a_later_close_report_partial_statistics() {
    let (registry, ctx, gated, sink, stream) = opened_gated().await;
    let retained = gated
        .created
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .expect("the open must have created a sink")
        .clone();
    let (release_tx, gate, entered) = write_gate();
    retained.set_write_gate(gate);
    let writer = ctx
        .streams()
        .incoming_writer(StreamId(stream))
        .expect("the stream must be there");
    let mut queued = Vec::new();
    for first in 0u8..8 {
        let chunk = vec![
            first,
            first.wrapping_add(1),
            first.wrapping_add(2),
            first.wrapping_add(3),
        ];
        queued.extend_from_slice(&chunk);
        tokio::time::timeout(WAIT, writer.write(Bytes::from(chunk)))
            .await
            .expect("the write must go through in time")
            .expect("the write must succeed");
    }
    let first = {
        let registry = registry.clone();
        let ctx = ctx.clone();
        tokio::spawn(async move {
            tokio::time::timeout(
                WAIT,
                registry.dispatch("audio.close", ctx, json!({"sink": sink})),
            )
            .await
        })
    };
    parked(&entered).await;
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    // The second close waits on the same completion behind the first one; it must never
    // report the partial 8-chunk statistics as a success.
    let second = {
        let registry = registry.clone();
        let ctx = ctx.clone();
        tokio::spawn(async move {
            tokio::time::timeout(
                std::time::Duration::from_secs(12),
                registry.dispatch("audio.close", ctx, json!({"sink": sink})),
            )
            .await
        })
    };
    let first = tokio::time::timeout(std::time::Duration::from_secs(15), first)
        .await
        .expect("the first close must finish in time")
        .expect("the first close task must not panic")
        .expect("the first close task must answer in time")
        .expect_err("the first close must time out");
    assert_eq!(first.code, ErrorCode::Timeout);
    let second = tokio::time::timeout(std::time::Duration::from_secs(15), second)
        .await
        .expect("the second close must finish in time")
        .expect("the second close task must not panic")
        .expect("the second close task must answer in time")
        .expect_err("the second close must time out too");
    assert_eq!(second.code, ErrorCode::Timeout);
    release_tx.send(()).expect("the gate must still be waiting");
    let reply = reply_of(&registry, &ctx, "audio.close", json!({"sink": sink})).await;
    assert_eq!(reply["samples"], 8);
    assert_eq!(
        reply["checksum"].as_str().unwrap(),
        crate::media::device::backend::AudioSink::checksum_hex(fnv(&queued))
    );
    tokio::time::timeout(WAIT, ctx.session.close())
        .await
        .expect("the session must close in time");
}

/// An audio backend whose sink owns a real output ring and records whether the halt hook
/// observed the ring empty.
struct RingedAudio {
    ring: Mutex<Option<Arc<crate::media::system::samples::PcmRing>>>,
    drained: Arc<std::sync::atomic::AtomicBool>,
}

impl Default for RingedAudio {
    fn default() -> Self {
        Self {
            ring: Mutex::new(None),
            drained: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }
}

impl std::fmt::Debug for RingedAudio {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RingedAudio")
            .finish_non_exhaustive()
    }
}

impl AudioBackend for RingedAudio {
    fn open(&self) -> Result<crate::media::device::backend::AudioSink, AlefError> {
        use std::sync::atomic::Ordering;
        let sink = crate::media::device::backend::AudioSink::new();
        let ring = Arc::new(crate::media::system::samples::PcmRing::new(8));
        *self.ring.lock().unwrap_or_else(|e| e.into_inner()) = Some(ring.clone());
        sink.attach_output(ring.clone());
        let drained = self.drained.clone();
        sink.attach_halt(Box::new(move || {
            drained.store(ring.is_empty(), Ordering::SeqCst);
        }));
        sink.set_rate(48_000);
        Ok(sink)
    }
}

#[tokio::test]
async fn audio_close_drains_playback_ring_before_halting_device() {
    use std::sync::atomic::Ordering;
    let mut registry = Registry::default();
    let backend = Arc::new(RingedAudio::default());
    register(&mut registry, backend.clone()).unwrap();
    let ctx = CallContext::new(session().await, permissions(true));
    let reply = reply_of(&registry, &ctx, "audio.open", serde_json::Value::Null).await;
    let sink = reply["sink"].as_u64().unwrap();
    let ring = backend
        .ring
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .expect("the open must have created a ring");
    let samples: Vec<u8> = [0.25f32, 0.5, -0.25, 1.0]
        .iter()
        .flat_map(|sample| sample.to_le_bytes())
        .collect();
    let reply = registry
        .dispatch(
            "audio.write",
            ctx.clone().with_body(Some(Bytes::from(samples))),
            json!({"sink": sink}),
        )
        .await
        .expect("the write must succeed");
    let Reply::Json(reply) = reply else {
        panic!("expected a JSON reply");
    };
    assert_eq!(reply["samples"], 4);
    // A consumer thread drains the ring while the close waits for the playback drain.
    let drainer = {
        let ring = ring.clone();
        std::thread::spawn(move || {
            let mut buffer = [0.0f32; 2];
            while !ring.is_empty() {
                ring.read(&mut buffer);
                std::thread::yield_now();
            }
        })
    };
    let reply = reply_of(&registry, &ctx, "audio.close", json!({"sink": sink})).await;
    drainer.join().expect("the drainer must not panic");
    assert!(
        backend.drained.load(Ordering::SeqCst),
        "the halt hook must observe an empty ring"
    );
    assert_eq!(reply["overruns"], 0);
    tokio::time::timeout(WAIT, ctx.session.close())
        .await
        .expect("the session must close in time");
}
