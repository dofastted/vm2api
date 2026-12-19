//! Server-sent events infrastructure for the panel (data sources are wired by later packages).
//!
//! * [`PanelStreams`] — the `panelStreams` registry (`server.mjs:2589-2600,2756-2763`): every
//!   `/api/panel/pool/stream`, `/api/panel/scheduler/events` and any `/api/panel/*` request with
//!   `Accept: text/event-stream` is registered; [`PanelStreams::close_all`] ends them on handover
//!   or shutdown so the browser reconnects to the new leader.
//! * [`EventHub`] — replayable broadcast with `epoch:seq` cursors (`?after=` / `Last-Event-ID`),
//!   same validation as `scheduler-core::events::EventRingBuffer::subscribe` (409 `snapshot_required`
//!   on a foreign epoch, a cursor ahead of the ring, or one evicted from it).
//! * [`VisibleSetCache`] — the 5-second per-tenant visible-slot cache of
//!   `pool-seat-stream.mjs:82-97` (256 entries, expired entries swept first).
//! * [`sse_response`] — the streaming body: optional preamble, frames, `: <comment>` heartbeats,
//!   ends on source end, client disconnect, or `close_all`.

use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use http::{HeaderValue, StatusCode, header};
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::sync::{broadcast, watch};

// ------------------------------------------------------------------------------------ registry

/// Registry of open panel streams.
#[derive(Debug)]
pub struct PanelStreams {
    generation: watch::Sender<u64>,
    open: Arc<AtomicUsize>,
}

impl Default for PanelStreams {
    fn default() -> Self {
        Self::new()
    }
}

/// Held by one open stream; dropping it unregisters the stream.
#[derive(Debug)]
pub struct StreamTicket {
    rx: watch::Receiver<u64>,
    start: u64,
    open: Arc<AtomicUsize>,
}

impl StreamTicket {
    /// Resolves once [`PanelStreams::close_all`] runs after this stream registered.
    pub async fn closed(&mut self) {
        loop {
            if *self.rx.borrow_and_update() != self.start {
                return;
            }
            if self.rx.changed().await.is_err() {
                // Registry dropped: treat as closed.
                return;
            }
        }
    }
}

impl Drop for StreamTicket {
    fn drop(&mut self) {
        self.open.fetch_sub(1, Ordering::AcqRel);
    }
}

impl PanelStreams {
    pub fn new() -> Self {
        let (generation, _) = watch::channel(0);
        Self {
            generation,
            open: Arc::new(AtomicUsize::new(0)),
        }
    }

    pub fn register(&self) -> StreamTicket {
        self.open.fetch_add(1, Ordering::AcqRel);
        let rx = self.generation.subscribe();
        let start = *rx.borrow();
        StreamTicket {
            rx,
            start,
            open: self.open.clone(),
        }
    }

    /// `endPanelStreams()`.
    pub fn close_all(&self) {
        self.generation.send_modify(|g| *g += 1);
    }

    pub fn open_count(&self) -> usize {
        self.open.load(Ordering::Acquire)
    }
}

/// Requests that count as panel streams (`server.mjs:2756-2760`).
pub fn is_panel_stream_request(path: &str, accept: &str) -> bool {
    path == "/api/panel/pool/stream"
        || path == "/api/panel/scheduler/events"
        || path == "/api/panel/usage-logs/stream"
        || (path.starts_with("/api/panel/") && accept.contains("text/event-stream"))
}

// ------------------------------------------------------------------------------------ frames

/// One SSE frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SseFrame {
    Event {
        id: Option<String>,
        event: Option<String>,
        data: String,
    },
    /// `: <text>\n\n`.
    Comment(String),
}

impl SseFrame {
    pub fn event(event: impl Into<String>, data: impl Into<String>) -> Self {
        Self::Event {
            id: None,
            event: Some(event.into()),
            data: data.into(),
        }
    }

    pub fn to_bytes(&self) -> Bytes {
        match self {
            SseFrame::Comment(c) => Bytes::from(format!(": {c}\n\n")),
            SseFrame::Event { id, event, data } => {
                let mut out = String::with_capacity(data.len() + 64);
                if let Some(id) = id {
                    out.push_str("id: ");
                    out.push_str(id);
                    out.push('\n');
                }
                if let Some(ev) = event {
                    out.push_str("event: ");
                    out.push_str(ev);
                    out.push('\n');
                }
                for line in data.split('\n') {
                    out.push_str("data: ");
                    out.push_str(line);
                    out.push('\n');
                }
                out.push('\n');
                Bytes::from(out)
            }
        }
    }
}

/// Options for [`sse_response`].
#[derive(Clone)]
pub struct SseOptions {
    /// Written first (`: connected` for scheduler events; none for pool/stream).
    pub preamble: Option<String>,
    /// Heartbeat period and comment text (`ping` every 15 s for pool/stream, `keep-alive` for events).
    pub heartbeat: Duration,
    pub heartbeat_comment: String,
    /// Optional per-frame send deadline for slow consumers; when exceeded, the stream emits
    /// `timeout_frame` (best-effort non-blocking) and closes so the connection cannot stall.
    pub send_timeout: Option<Duration>,
    /// Optional frame attempted (non-blocking) when `send_timeout` expires before closing.
    pub timeout_frame: Option<SseFrame>,
    /// Optional callback invoked when a slow consumer exceeds `send_timeout`.
    pub on_send_timeout: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Optional revocation/abort signal (`true` = terminate immediately, interrupting in-flight
    /// slow sends and discarding any buffered frames not yet flushed to the client).
    pub abort_rx: Option<watch::Receiver<bool>>,
}

impl std::fmt::Debug for SseOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SseOptions")
            .field("preamble", &self.preamble)
            .field("heartbeat", &self.heartbeat)
            .field("heartbeat_comment", &self.heartbeat_comment)
            .field("send_timeout", &self.send_timeout)
            .field("timeout_frame", &self.timeout_frame)
            .field("has_abort_rx", &self.abort_rx.is_some())
            .finish()
    }
}

impl Default for SseOptions {
    fn default() -> Self {
        Self {
            preamble: None,
            heartbeat: Duration::from_secs(15),
            heartbeat_comment: "ping".to_owned(),
            send_timeout: None,
            timeout_frame: None,
            on_send_timeout: None,
            abort_rx: None,
        }
    }
}

async fn wait_aborted(abort_rx: &mut Option<watch::Receiver<bool>>) {
    match abort_rx {
        None => std::future::pending::<()>().await,
        Some(rx) => loop {
            if *rx.borrow_and_update() {
                return;
            }
            if rx.changed().await.is_err() {
                return;
            }
        },
    }
}

async fn send_sse_bytes(
    tx: &tokio::sync::mpsc::Sender<Result<Bytes, std::io::Error>>,
    ticket: &mut StreamTicket,
    abort_rx: &mut Option<watch::Receiver<bool>>,
    bytes: Bytes,
    opts: &SseOptions,
) -> bool {
    if abort_rx.as_ref().is_some_and(|r| *r.borrow()) {
        return false;
    }
    match opts.send_timeout {
        None => {
            tokio::select! {
                biased;
                _ = wait_aborted(abort_rx) => false,
                _ = ticket.closed() => false,
                res = tx.send(Ok(bytes)) => res.is_ok(),
            }
        }
        Some(deadline) => {
            tokio::select! {
                biased;
                _ = wait_aborted(abort_rx) => false,
                _ = ticket.closed() => false,
                res = tx.send(Ok(bytes)) => res.is_ok(),
                _ = tokio::time::sleep(deadline) => {
                    if let Some(cb) = &opts.on_send_timeout {
                        cb();
                    }
                    if let Some(frame) = &opts.timeout_frame {
                        let _ = tx.try_send(Ok(frame.to_bytes()));
                    }
                    false
                }
            }
        }
    }
}

/// Build a streaming `text/event-stream` response (`writeSSEHeaders`, respond.mjs:510-524).
pub fn sse_response<S>(
    mut ticket: StreamTicket,
    frames: S,
    mut opts: SseOptions,
) -> axum::response::Response
where
    S: Stream<Item = SseFrame> + Send + 'static,
{
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(64);
    let mut abort_rx = opts.abort_rx.take();
    let body_abort_rx = abort_rx.clone();
    tokio::spawn(async move {
        if let Some(pre) = &opts.preamble {
            if !send_sse_bytes(
                &tx,
                &mut ticket,
                &mut abort_rx,
                SseFrame::Comment(pre.clone()).to_bytes(),
                &opts,
            )
            .await
            {
                drop(ticket);
                return;
            }
        }
        let mut frames = Box::pin(frames);
        let mut beat =
            tokio::time::interval_at(tokio::time::Instant::now() + opts.heartbeat, opts.heartbeat);
        loop {
            tokio::select! {
                biased;
                _ = wait_aborted(&mut abort_rx) => break,
                _ = ticket.closed() => break,
                _ = tx.closed() => break,
                _ = beat.tick() => {
                    if !send_sse_bytes(
                        &tx,
                        &mut ticket,
                        &mut abort_rx,
                        SseFrame::Comment(opts.heartbeat_comment.clone()).to_bytes(),
                        &opts,
                    ).await {
                        break;
                    }
                }
                next = frames.next() => match next {
                    Some(frame) => {
                        if !send_sse_bytes(&tx, &mut ticket, &mut abort_rx, frame.to_bytes(), &opts).await {
                            break;
                        }
                    }
                    None => break,
                },
            }
        }
        drop(ticket);
    });
    sse_headers(axum::body::Body::from_stream(tokio_stream_from_abortable(
        rx,
        body_abort_rx,
    )))
}

/// A stream whose chunks are already SSE-encoded (the pool hub writes its own frames and pings);
/// ends on source end, client disconnect, or [`PanelStreams::close_all`].
pub fn sse_raw_response<S>(mut ticket: StreamTicket, chunks: S) -> axum::response::Response
where
    S: Stream<Item = Bytes> + Send + 'static,
{
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(16);
    tokio::spawn(async move {
        let mut chunks = Box::pin(chunks);
        loop {
            tokio::select! {
                _ = ticket.closed() => break,
                _ = tx.closed() => break,
                next = chunks.next() => match next {
                    Some(c) => {
                        if tx.send(Ok(c)).await.is_err() {
                            break;
                        }
                    }
                    None => break,
                },
            }
        }
        drop(ticket);
    });
    sse_headers(axum::body::Body::from_stream(tokio_stream_from(rx)))
}

/// Any other panel response registered as a stream (`Accept: text/event-stream`): its body ends
/// on [`PanelStreams::close_all`] (`res.end()` in `endPanelStreams`).
pub fn guard_body(mut ticket: StreamTicket, body: axum::body::Body) -> axum::body::Body {
    let mut data = body.into_data_stream();
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, axum::Error>>(16);
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = ticket.closed() => break,
                _ = tx.closed() => break,
                next = data.next() => match next {
                    Some(c) => {
                        if tx.send(c).await.is_err() {
                            break;
                        }
                    }
                    None => break,
                },
            }
        }
        drop(ticket);
    });
    axum::body::Body::from_stream(tokio_stream_from(rx))
}

/// `writeSSEHeaders(res)` (respond.mjs:510-524).
fn sse_headers(body: axum::body::Body) -> axum::response::Response {
    let mut res = axum::response::Response::new(body);
    *res.status_mut() = StatusCode::OK;
    let h = res.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream; charset=utf-8"),
    );
    h.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-cache, no-transform"),
    );
    h.insert(header::CONNECTION, HeaderValue::from_static("keep-alive"));
    h.insert("x-accel-buffering", HeaderValue::from_static("no"));
    res
}

fn tokio_stream_from<T: Send + 'static>(
    mut rx: tokio::sync::mpsc::Receiver<T>,
) -> impl Stream<Item = T> + Send + 'static {
    futures_util::stream::poll_fn(move |cx| rx.poll_recv(cx))
}

fn tokio_stream_from_abortable<T: Send + 'static>(
    mut rx: tokio::sync::mpsc::Receiver<T>,
    abort_rx: Option<watch::Receiver<bool>>,
) -> impl Stream<Item = T> + Send + 'static {
    futures_util::stream::poll_fn(move |cx| {
        if abort_rx.as_ref().is_some_and(|r| *r.borrow()) {
            return std::task::Poll::Ready(None);
        }
        rx.poll_recv(cx)
    })
}

// ------------------------------------------------------------------------------------ hub

/// A published event.
#[derive(Debug)]
pub struct HubEvent<T> {
    /// `"<epoch>:<seq>"`.
    pub cursor: String,
    pub epoch: String,
    pub seq: u64,
    pub payload: Arc<T>,
}

impl<T> Clone for HubEvent<T> {
    fn clone(&self) -> Self {
        Self {
            cursor: self.cursor.clone(),
            epoch: self.epoch.clone(),
            seq: self.seq,
            payload: self.payload.clone(),
        }
    }
}

/// 409 `snapshot_required` details (`scheduler-pools-routes.mjs:2387-2397`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotRequired {
    pub message: String,
    pub current_epoch: String,
    pub oldest_seq: u64,
    pub latest_seq: u64,
}

impl SnapshotRequired {
    /// The panel's 409 body.
    pub fn body(&self) -> serde_json::Value {
        serde_json::json!({
            "ok": false,
            "error": {
                "code": "snapshot_required",
                "message": self.message,
                "current_epoch": self.current_epoch,
                "oldest_seq": self.oldest_seq,
                "latest_seq": self.latest_seq,
            }
        })
    }
}

struct Ring<T> {
    epoch: String,
    latest_seq: u64,
    buffer: VecDeque<HubEvent<T>>,
}

/// Replayable broadcast hub.
pub struct EventHub<T> {
    capacity: usize,
    ring: Mutex<Ring<T>>,
    tx: broadcast::Sender<HubEvent<T>>,
}

impl<T: Send + Sync + 'static> EventHub<T> {
    pub fn new(epoch: impl Into<String>, capacity: usize) -> Self {
        let capacity = capacity.max(1);
        let (tx, _) = broadcast::channel(capacity);
        Self {
            capacity,
            ring: Mutex::new(Ring {
                epoch: epoch.into(),
                latest_seq: 0,
                buffer: VecDeque::with_capacity(capacity),
            }),
            tx,
        }
    }

    /// New epoch: cursors from the old one become invalid.
    pub fn set_epoch(&self, epoch: impl Into<String>) {
        let epoch = epoch.into();
        let mut g = self.ring.lock();
        if g.epoch != epoch {
            g.epoch = epoch;
            g.latest_seq = 0;
            g.buffer.clear();
        }
    }

    pub fn current_epoch(&self) -> String {
        self.ring.lock().epoch.clone()
    }

    pub fn subscriber_count(&self) -> usize {
        self.tx.receiver_count()
    }

    pub fn publish(&self, payload: T) -> HubEvent<T> {
        let ev = {
            let mut g = self.ring.lock();
            g.latest_seq += 1;
            let ev = HubEvent {
                cursor: format!("{}:{}", g.epoch, g.latest_seq),
                epoch: g.epoch.clone(),
                seq: g.latest_seq,
                payload: Arc::new(payload),
            };
            if g.buffer.len() >= self.capacity {
                g.buffer.pop_front();
            }
            g.buffer.push_back(ev.clone());
            ev
        };
        let _ = self.tx.send(ev.clone());
        ev
    }

    /// Validate `after` and return `(replay, live receiver)`.
    #[allow(clippy::type_complexity)]
    pub fn subscribe(
        &self,
        after: Option<&str>,
    ) -> Result<(Vec<HubEvent<T>>, broadcast::Receiver<HubEvent<T>>), SnapshotRequired> {
        let g = self.ring.lock();
        let oldest = g.buffer.front().map_or(0, |e| e.seq);
        let latest = g.latest_seq;
        let err = |message: String| SnapshotRequired {
            message,
            current_epoch: g.epoch.clone(),
            oldest_seq: oldest,
            latest_seq: latest,
        };
        let replay = match after.map(str::trim).filter(|s| !s.is_empty()) {
            None => Vec::new(),
            Some(cursor) => {
                let Some((epoch, seq)) = cursor.rsplit_once(':') else {
                    return Err(err(format!(
                        "invalid cursor '{cursor}', expected '<epoch>:<seq>'"
                    )));
                };
                let Ok(seq) = seq.parse::<u64>() else {
                    return Err(err(format!("invalid sequence in cursor '{cursor}'")));
                };
                if epoch != g.epoch {
                    return Err(err(format!(
                        "cursor epoch '{epoch}' does not match current epoch '{}'",
                        g.epoch
                    )));
                }
                if seq > latest {
                    return Err(err(format!(
                        "cursor seq {seq} is ahead of latest seq {latest}"
                    )));
                }
                if latest > seq && oldest > seq.saturating_add(1) {
                    return Err(err(format!(
                        "cursor seq {seq} evicted from {}-event ring (oldest={oldest}, latest={latest})",
                        self.capacity
                    )));
                }
                g.buffer.iter().filter(|e| e.seq > seq).cloned().collect()
            }
        };
        Ok((replay, self.tx.subscribe()))
    }

    /// Replay + live events as one stream, each rendered by `render` (return `None` to skip, e.g. a
    /// tenant filter or `?pool_id=`). A lagging subscriber gets one `snapshot_required` event and ends.
    pub fn stream<F>(
        &self,
        after: Option<&str>,
        render: F,
    ) -> Result<impl Stream<Item = SseFrame> + Send + 'static + use<T, F>, SnapshotRequired>
    where
        F: Fn(&HubEvent<T>) -> Option<SseFrame> + Send + Sync + 'static,
    {
        self.stream_with_lag(after, render, || {
            SseFrame::event(
                "snapshot_required",
                r#"{"code":"snapshot_required","message":"event stream lagged"}"#,
            )
        })
    }

    /// [`Self::stream`] with a custom frame for a lagging subscriber.
    pub fn stream_with_lag<F, L>(
        &self,
        after: Option<&str>,
        render: F,
        lag: L,
    ) -> Result<impl Stream<Item = SseFrame> + Send + 'static + use<T, F, L>, SnapshotRequired>
    where
        F: Fn(&HubEvent<T>) -> Option<SseFrame> + Send + Sync + 'static,
        L: Fn() -> SseFrame + Send + Sync + 'static,
    {
        let lag = Arc::new(lag);
        let (replay, rx) = self.subscribe(after)?;
        let render = Arc::new(render);
        let r1 = render.clone();
        let replayed = futures_util::stream::iter(replay).filter_map(move |ev| {
            let out = r1(&ev);
            async move { out }
        });
        let live = futures_util::stream::unfold((rx, false), move |(mut rx, done)| {
            let render = render.clone();
            let lag = lag.clone();
            async move {
                if done {
                    return None;
                }
                loop {
                    match rx.recv().await {
                        Ok(ev) => {
                            if let Some(frame) = render(&ev) {
                                return Some((frame, (rx, false)));
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            return Some((lag(), (rx, true)));
                        }
                        Err(broadcast::error::RecvError::Closed) => return None,
                    }
                }
            }
        });
        Ok(replayed.chain(live))
    }
}

// ------------------------------------------------------------------------------------ tenants

pub const TENANT_VISIBLE_VM_CACHE_TTL_MS: i64 = 5_000;

type VisibleEntries = HashMap<String, (Arc<HashSet<String>>, i64)>;

/// Per-tenant visible-slot cache (`resolveSubscriberVisible`).
#[derive(Default)]
pub struct VisibleSetCache {
    entries: Mutex<VisibleEntries>,
}

impl VisibleSetCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Cached set for `key`, computing it with `load` when missing or expired.
    pub fn get_or_load(
        &self,
        key: &str,
        now: i64,
        ttl_ms: i64,
        load: impl FnOnce() -> HashSet<String>,
    ) -> Arc<HashSet<String>> {
        if let Some((ids, exp)) = self.entries.lock().get(key) {
            if now < *exp {
                return ids.clone();
            }
        }
        let ids = Arc::new(load());
        let mut g = self.entries.lock();
        if g.len() >= 256 {
            g.retain(|_, (_, exp)| *exp > now);
        }
        g.insert(key.to_owned(), (ids.clone(), now + ttl_ms));
        ids
    }

    pub fn clear(&self) {
        self.entries.lock().clear();
    }
}

/// `scopeByVisible(byVm, visible)`: keep only the keys a tenant may see (`None` = everything).
pub fn scope_by_visible(
    by_vm: &serde_json::Map<String, serde_json::Value>,
    visible: Option<&HashSet<String>>,
) -> serde_json::Map<String, serde_json::Value> {
    match visible {
        None => by_vm.clone(),
        Some(v) => by_vm
            .iter()
            .filter(|(k, _)| v.contains(k.as_str()))
            .map(|(k, val)| (k.clone(), val.clone()))
            .collect(),
    }
}
