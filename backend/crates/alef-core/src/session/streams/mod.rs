// SPDX-License-Identifier: MIT OR Apache-2.0
//! Bidirectional stream hub with per-stream outgoing credit and incoming backpressure.
use crate::{
    error::{AlefError, ErrorCode},
    ids::StreamId,
    protocol::{
        credit::{chunk, AcquireError, CreditGate},
        frame::{self, Frame},
    },
};
use bytes::Bytes;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};
use tokio::sync::{mpsc, watch, Notify};

fn closed() -> AlefError {
    AlefError::new(ErrorCode::Closed, "stream closed")
}
fn not_found() -> AlefError {
    AlefError::new(ErrorCode::NotFound, "stream not found")
}
/// A queued frame; JSON payloads are stored already serialized.
enum Outbound {
    Json(Bytes),
    Binary(Bytes),
    End,
    Error(AlefError),
}
impl Outbound {
    fn terminal(&self) -> bool {
        matches!(self, Self::End | Self::Error(_))
    }
    /// Converts to a `Frame` for frame-level readers.
    fn into_frame(self) -> Frame {
        match self {
            Self::Json(payload) => {
                Frame::Json(serde_json::from_slice(&payload).expect("queued JSON frame is valid"))
            }
            Self::Binary(payload) => Frame::Binary(payload),
            Self::End => Frame::End,
            Self::Error(error) => Frame::Error(error),
        }
    }
    /// Wire kind and payload bytes; JSON and binary payloads are not copied.
    fn into_wire(self) -> (u8, Bytes) {
        match self {
            Self::Json(payload) => (frame::KIND_JSON, payload),
            Self::Binary(payload) => (frame::KIND_BINARY, payload),
            Self::End => (frame::KIND_END, Bytes::new()),
            Self::Error(error) => (
                frame::KIND_ERROR,
                Bytes::from(serde_json::to_vec(&error).expect("serialize AlefError")),
            ),
        }
    }
}
struct Outgoing {
    id: StreamId,
    gate: CreditGate,
    /// `None` once terminal; the lock makes "check terminal + enqueue" atomic against termination.
    tx: Mutex<Option<mpsc::UnboundedSender<Outbound>>>,
    closed: Notify,
    rx: Mutex<Option<mpsc::UnboundedReceiver<Outbound>>>,
    chunk: usize,
    /// Set by a terminal that discards pending frames; the reader skips what was queued before it.
    discard_pending: std::sync::atomic::AtomicBool,
}
impl Outgoing {
    fn is_terminal(&self) -> bool {
        self.tx.lock().expect("outgoing mutex poisoned").is_none()
    }
    fn push(&self, frame: Outbound) -> Result<(), AlefError> {
        let tx = self.tx.lock().expect("outgoing mutex poisoned");
        tx.as_ref()
            .ok_or_else(closed)?
            .send(frame)
            .map_err(|_| closed())
    }
    /// Queues the terminal frame once; later pushes fail with Closed.
    fn terminate(&self, frame: Outbound) {
        if let Some(tx) = self.tx.lock().expect("outgoing mutex poisoned").take() {
            self.gate.close();
            let _ = tx.send(frame);
            self.closed.notify_waiters();
        }
    }

    /// Queues the terminal frame once and marks every frame queued before it as discardable: a
    /// canceled media relay ends the stream with `End`, and the reader skips the torn payload
    /// instead of delivering it.
    fn terminate_discarding_pending(&self, frame: Outbound) {
        if let Some(tx) = self.tx.lock().expect("outgoing mutex poisoned").take() {
            self.discard_pending
                .store(true, std::sync::atomic::Ordering::Release);
            self.gate.close();
            let _ = tx.send(frame);
            self.closed.notify_waiters();
        }
    }

    fn is_discarding_pending(&self) -> bool {
        self.discard_pending
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Drops the receiver of a stream the page closed before taking it.
    fn drop_reader(&self) {
        self.rx.lock().expect("outgoing mutex poisoned").take();
    }
}
struct Incoming {
    id: StreamId,
    /// `None` once terminal.
    tx: Mutex<Option<mpsc::Sender<Bytes>>>,
    rx: Mutex<Option<mpsc::Receiver<Bytes>>>,
    reason: Arc<Mutex<Option<AlefError>>>,
    /// Flips to true on termination so a write blocked on backpressure wakes up.
    cancel: watch::Sender<bool>,
    #[cfg(feature = "e2e")]
    accepted: std::sync::atomic::AtomicUsize,
}
impl Incoming {
    fn is_terminal(&self) -> bool {
        self.tx.lock().expect("incoming mutex poisoned").is_none()
    }
    /// Drops the receiver of a stream the page closed before taking it.
    fn drop_reader(&self) {
        self.rx.lock().expect("incoming mutex poisoned").take();
    }
    /// Terminates once; the reason is stored before the channel closes so the reader always sees it.
    fn terminate(&self, reason: Option<AlefError>) {
        #[cfg(feature = "e2e")]
        let end = match &reason {
            None => "End".to_owned(),
            Some(e) => format!("Error: {e}"),
        };
        let mut tx = self.tx.lock().expect("incoming mutex poisoned");
        if tx.is_some() {
            *self.reason.lock().expect("reason mutex poisoned") = reason;
            self.cancel.send_replace(true);
            tx.take();
            #[cfg(feature = "e2e")]
            eprintln!(
                "ALEF_E2E console-incoming id={} accepted={} end={}",
                self.id.0,
                self.accepted.load(std::sync::atomic::Ordering::Relaxed),
                end,
            );
        }
    }
}
struct Entry {
    out: Option<Arc<Outgoing>>,
    input: Option<Arc<Incoming>>,
    taken: bool,
}
impl Entry {
    /// Nothing can reach the stream any more: it has ended and no reader can take its frames, so
    /// the frames that are left live in the channel of the reader, not here; a writer that is
    /// still held fails on it with `Closed` whether the entry is there or not.
    fn retired(&self) -> bool {
        self.taken
            && self.out.as_ref().is_none_or(|o| o.is_terminal())
            && self.input.as_ref().is_none_or(|i| i.is_terminal())
    }
}
/// The entries are swept when they reach this many, and then at twice what is left.
const SWEEP_FLOOR: usize = 64;
struct State {
    next: u64,
    closed: bool,
    entries: HashMap<StreamId, Entry>,
    sweep_at: usize,
}
impl State {
    fn admit(&mut self, id: StreamId, entry: Entry) {
        if self.entries.len() >= self.sweep_at {
            self.entries.retain(|_, entry| !entry.retired());
            self.sweep_at = (self.entries.len() * 2).max(SWEEP_FLOOR);
        }
        self.entries.insert(id, entry);
    }
    /// An id that was handed out and is no longer in the table belongs to a stream that is over.
    fn is_over(&self, id: StreamId) -> bool {
        id.0 >= 1 && id.0 < self.next && !self.entries.contains_key(&id)
    }
}
/// Thread-safe per-session collection of streams.
pub struct StreamHub {
    window: usize,
    chunk: usize,
    state: Mutex<State>,
}
impl StreamHub {
    /// Creates a hub; both sizes must be nonzero.
    pub fn new(window: usize, chunk_size: usize) -> Self {
        assert!(window > 0 && chunk_size > 0, "sizes must be nonzero");
        Self {
            window,
            chunk: chunk_size,
            state: Mutex::new(State {
                next: 1,
                closed: false,
                entries: HashMap::new(),
                sweep_at: SWEEP_FLOOR,
            }),
        }
    }
    fn id(s: &mut State) -> StreamId {
        let id = StreamId(s.next);
        s.next = s.next.checked_add(1).expect("stream id exhausted");
        id
    }
    /// Opens an outgoing runtime-to-page stream.
    pub fn open_outgoing(&self) -> (StreamWriter, StreamId) {
        let mut h = self.state.lock().expect("hub mutex poisoned");
        let id = Self::id(&mut h);
        let (tx, rx) = mpsc::unbounded_channel();
        let o = Arc::new(Outgoing {
            id,
            gate: CreditGate::with_window(self.window),
            tx: Mutex::new(Some(tx)),
            closed: Notify::new(),
            rx: Mutex::new(Some(rx)),
            chunk: self.chunk,
            discard_pending: std::sync::atomic::AtomicBool::new(false),
        });
        if h.closed {
            o.terminate(Outbound::Error(closed()));
        }
        h.admit(
            id,
            Entry {
                out: Some(o.clone()),
                input: None,
                taken: false,
            },
        );
        (StreamWriter { o, done: false }, id)
    }
    /// Opens a bounded page-to-runtime stream.
    pub fn open_incoming(&self) -> (IncomingWriter, StreamId) {
        let mut h = self.state.lock().expect("hub mutex poisoned");
        let id = Self::id(&mut h);
        let (tx, rx) = mpsc::channel((self.window / self.chunk).max(1));
        let i = Arc::new(Incoming {
            id,
            tx: Mutex::new(Some(tx)),
            rx: Mutex::new(Some(rx)),
            reason: Arc::new(Mutex::new(None)),
            cancel: watch::channel(false).0,
            #[cfg(feature = "e2e")]
            accepted: std::sync::atomic::AtomicUsize::new(0),
        });
        if h.closed {
            i.terminate(Some(closed()));
        }
        h.admit(
            id,
            Entry {
                out: None,
                input: Some(i.clone()),
                taken: false,
            },
        );
        (IncomingWriter { i, done: false }, id)
    }
    /// Opens a page-to-runtime stream, returning its reader; the writer stays reachable by id via [`StreamHub::incoming_writer`].
    pub fn open_incoming_reader(&self) -> (IncomingReader, StreamId) {
        let mut h = self.state.lock().expect("hub mutex poisoned");
        let id = Self::id(&mut h);
        let (tx, rx) = mpsc::channel((self.window / self.chunk).max(1));
        let i = Arc::new(Incoming {
            id,
            tx: Mutex::new(Some(tx)),
            rx: Mutex::new(None),
            reason: Arc::new(Mutex::new(None)),
            cancel: watch::channel(false).0,
            #[cfg(feature = "e2e")]
            accepted: std::sync::atomic::AtomicUsize::new(0),
        });
        if h.closed {
            i.terminate(Some(closed()));
        }
        let reader = IncomingReader {
            id,
            rx,
            reason: i.reason.clone(),
            reported: false,
        };
        h.admit(
            id,
            Entry {
                out: None,
                input: Some(i),
                taken: true,
            },
        );
        (reader, id)
    }
    /// Returns a disarmed writer for a hub-retained incoming stream; dropping it does not terminate the stream.
    /// A stream that is over and gone from the table is `Closed`, an id never handed out is `NotFound`.
    pub fn incoming_writer(&self, id: StreamId) -> Result<IncomingWriter, AlefError> {
        let h = self.state.lock().map_err(|_| not_found())?;
        match h.entries.get(&id).and_then(|e| e.input.as_ref()) {
            Some(i) => Ok(IncomingWriter {
                i: i.clone(),
                done: true,
            }),
            None if h.is_over(id) => Err(closed()),
            None => Err(not_found()),
        }
    }
    /// Takes the outgoing reader once.
    pub fn reader(&self, id: StreamId) -> Option<StreamReader> {
        let mut h = self.state.lock().ok()?;
        let e = h.entries.get_mut(&id).filter(|e| e.out.is_some())?;
        if e.taken {
            return None;
        }
        let o = e.out.as_ref()?.clone();
        let rx = o.rx.lock().ok()?.take()?;
        e.taken = true;
        Some(StreamReader {
            id,
            rx,
            outgoing: o.clone(),
            delivered: false,
        })
    }
    /// Takes the incoming reader once.
    pub fn incoming_reader(&self, id: StreamId) -> Option<IncomingReader> {
        let mut h = self.state.lock().ok()?;
        let e = h.entries.get_mut(&id).filter(|e| e.input.is_some())?;
        if e.taken {
            return None;
        }
        let i = e.input.as_ref()?.clone();
        let rx = i.rx.lock().ok()?.take()?;
        let reason = i.reason.clone();
        e.taken = true;
        Some(IncomingReader {
            id,
            rx,
            reason,
            reported: false,
        })
    }
    /// Grants outgoing credit; unknown ids return NotFound, a stream that is over takes it for nothing.
    pub fn ack(&self, id: StreamId, n: usize) -> Result<(), AlefError> {
        let h = self.state.lock().expect("hub mutex poisoned");
        match h.entries.get(&id).and_then(|e| e.out.as_ref()) {
            Some(o) => {
                o.gate.grant(n);
                Ok(())
            }
            None if h.is_over(id) => Ok(()),
            None => Err(not_found()),
        }
    }
    /// Cancels an outgoing or incoming stream after buffered frames; unknown ids return NotFound.
    pub fn close(&self, id: StreamId) -> Result<(), AlefError> {
        let mut h = self.state.lock().expect("hub mutex poisoned");
        if let Some(e) = h.entries.get_mut(&id) {
            if let Some(o) = &e.out {
                o.terminate(Outbound::Error(closed()));
                if !e.taken {
                    o.drop_reader();
                    e.taken = true;
                }
                return Ok(());
            }
            if let Some(i) = &e.input {
                i.terminate(Some(closed()));
                if !e.taken {
                    i.drop_reader();
                    e.taken = true;
                }
                return Ok(());
            }
        }
        if h.is_over(id) {
            return Ok(());
        }
        Err(not_found())
    }
    /// Terminates every stream (session teardown); afterwards new streams start already terminated.
    pub fn close_all(&self) {
        let mut h = self.state.lock().expect("hub mutex poisoned");
        h.closed = true;
        for e in h.entries.values() {
            if let Some(o) = &e.out {
                o.terminate(Outbound::Error(closed()));
            }
            if let Some(i) = &e.input {
                i.terminate(Some(closed()));
            }
        }
    }
    /// Returns outgoing outstanding bytes.
    pub fn outstanding(&self, id: StreamId) -> Option<usize> {
        let h = self.state.lock().ok()?;
        h.entries
            .get(&id)
            .and_then(|e| e.out.as_ref())
            .map(|o| o.gate.outstanding())
    }
    /// Reports whether the hub is closed.
    pub fn is_closed(&self) -> bool {
        self.state.lock().expect("hub mutex poisoned").closed
    }
}
/// Runtime-to-page stream writer; sequential awaits preserve frame order, concurrent writers interleave at frame granularity.
pub struct StreamWriter {
    o: Arc<Outgoing>,
    done: bool,
}
impl StreamWriter {
    /// Returns stream id.
    pub fn id(&self) -> StreamId {
        self.o.id
    }
    /// Waits until the outgoing stream is terminal.
    /// cancel-safe: yes
    pub async fn closed(&self) {
        let notified = self.o.closed.notified();
        tokio::pin!(notified);
        loop {
            notified.as_mut().enable();
            if self.o.is_terminal() {
                return;
            }
            notified.as_mut().await;
            notified.set(self.o.closed.notified());
        }
    }
    /// Acquires payload credit for already-serialized JSON bytes, then queues them without copying.
    pub async fn send_json_bytes(&self, payload: Bytes) -> Result<(), AlefError> {
        self.acquire(payload.len()).await?;
        self.o.push(Outbound::Json(payload))
    }
    /// Serializes JSON once, acquires payload credit, then queues the bytes.
    pub async fn send_json(&self, v: serde_json::Value) -> Result<(), AlefError> {
        let payload = Bytes::from(
            serde_json::to_vec(&v)
                .map_err(|e| AlefError::new(ErrorCode::InvalidArgument, e.to_string()))?,
        );
        self.send_json_bytes(payload).await
    }
    /// Sends binary in credit-controlled chunks.
    pub async fn send_binary(&self, b: Bytes) -> Result<(), AlefError> {
        for p in chunk(b, self.o.chunk) {
            self.acquire(p.len()).await?;
            self.o.push(Outbound::Binary(p))?;
        }
        Ok(())
    }
    async fn acquire(&self, n: usize) -> Result<(), AlefError> {
        if self.o.is_terminal() {
            return Err(closed());
        }
        self.o.gate.acquire(n).await.map_err(|e| match e {
            AcquireError::Closed => closed(),
            AcquireError::TooLarge { .. } => {
                AlefError::new(ErrorCode::InvalidArgument, "payload exceeds window")
            }
        })
    }
    /// Enqueues terminal Error with an explicit reason.
    pub fn fail(mut self, err: AlefError) {
        self.done = true;
        self.o.terminate(Outbound::Error(err));
    }
    /// Enqueues terminal End without credit.
    pub fn end(mut self) {
        self.done = true;
        self.o.terminate(Outbound::End)
    }
    /// Enqueues terminal `End` and drops the frames queued before it (a canceled media relay).
    pub fn end_discarding_pending(mut self) {
        self.done = true;
        self.o.terminate_discarding_pending(Outbound::End)
    }
    /// Enqueues terminal Error.
    pub fn error(mut self, e: AlefError) {
        self.done = true;
        self.o.terminate(Outbound::Error(e))
    }
}
impl Drop for StreamWriter {
    fn drop(&mut self) {
        if !self.done {
            self.o.terminate(Outbound::Error(closed()));
        }
    }
}
/// One outgoing frame split into a 5-byte header chunk and a payload chunk for the wire.
pub(crate) struct WireFrame {
    /// The 5-byte header (kind and little-endian payload length).
    pub(crate) header: Bytes,
    /// Payload bytes; JSON is already serialized and binary is shared.
    pub(crate) payload: Bytes,
    /// Whether this frame terminates the stream.
    pub(crate) terminal: bool,
}
/// Reader for outgoing frames.
pub struct StreamReader {
    id: StreamId,
    rx: mpsc::UnboundedReceiver<Outbound>,
    outgoing: Arc<Outgoing>,
    delivered: bool,
}
impl StreamReader {
    /// Returns stream id.
    pub fn id(&self) -> StreamId {
        self.id
    }
    /// Receives the next queued frame, skipping pending frames behind a discarding terminal.
    async fn recv_outbound(&mut self) -> Option<Outbound> {
        let mut item = self.rx.recv().await;
        // A terminal that discards pending frames hides everything queued before it.
        if self.outgoing.is_discarding_pending() {
            while matches!(&item, Some(seen) if !seen.terminal()) {
                item = self.rx.recv().await;
            }
        }
        let terminal = match &item {
            None => true,
            Some(seen) => seen.terminal(),
        };
        if terminal {
            self.delivered = true;
        }
        item
    }
    /// Reads next frame, then returns None after terminal delivery.
    pub async fn next_frame(&mut self) -> Option<Frame> {
        if self.delivered {
            return None;
        }
        self.recv_outbound().await.map(Outbound::into_frame)
    }
    /// Reads next frame as a header chunk and a payload chunk for the wire.
    pub(crate) async fn next_wire(&mut self) -> Option<WireFrame> {
        if self.delivered {
            return None;
        }
        let item = self.recv_outbound().await?;
        let terminal = item.terminal();
        let (kind, payload) = item.into_wire();
        let header = frame::header(kind, payload.len());
        Some(WireFrame {
            header,
            payload,
            terminal,
        })
    }
}
impl Drop for StreamReader {
    fn drop(&mut self) {
        if !self.delivered {
            self.outgoing.terminate(Outbound::Error(closed()));
        }
    }
}
/// Page-to-runtime stream writer.
pub struct IncomingWriter {
    i: Arc<Incoming>,
    done: bool,
}
impl IncomingWriter {
    /// Returns stream id.
    pub fn id(&self) -> StreamId {
        self.i.id
    }
    /// Writes a chunk with bounded backpressure; termination wakes a blocked write with Closed.
    pub async fn write(&self, b: Bytes) -> Result<(), AlefError> {
        let tx = self
            .i
            .tx
            .lock()
            .expect("incoming mutex poisoned")
            .as_ref()
            .cloned()
            .ok_or_else(closed)?;
        let mut cancelled = self.i.cancel.subscribe();
        #[cfg(feature = "e2e")]
        let len = b.len();
        tokio::select! {
            biased;
            _ = cancelled.wait_for(|c| *c) => Err(closed()),
            sent = tx.send(b) => {
                #[cfg(feature = "e2e")]
                if sent.is_ok() {
                    self.i
                        .accepted
                        .fetch_add(len, std::sync::atomic::Ordering::Relaxed);
                }
                sent.map_err(|_| closed())
            }
        }
    }
    /// Ends input cleanly.
    pub fn end(mut self) {
        self.done = true;
        self.i.terminate(None)
    }
    /// Aborts input after queued chunks with the supplied error.
    pub fn abort(mut self, e: AlefError) {
        self.done = true;
        self.i.terminate(Some(e))
    }
}
impl Drop for IncomingWriter {
    fn drop(&mut self) {
        if !self.done {
            self.i.terminate(Some(closed()));
        }
    }
}

/// Runtime-side reader of a page-to-runtime stream.
pub struct IncomingReader {
    id: StreamId,
    rx: mpsc::Receiver<Bytes>,
    reason: Arc<Mutex<Option<AlefError>>>,
    reported: bool,
}
impl IncomingReader {
    /// Returns stream id.
    pub fn id(&self) -> StreamId {
        self.id
    }
    /// Reads chunks, then reports terminal result once.
    pub async fn recv(&mut self) -> Option<Result<Bytes, AlefError>> {
        if let Some(b) = self.rx.recv().await {
            return Some(Ok(b));
        }
        if self.reported {
            return None;
        }
        self.reported = true;
        self.reason.lock().ok()?.take().map(Err)
    }
}

#[cfg(test)]
mod tests;
