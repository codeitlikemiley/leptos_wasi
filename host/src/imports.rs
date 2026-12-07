//! `wasi:http` imports for the lean adapter's core module.
//!
//! The per-request resources of the buffered path (request, headers,
//! response, body, streams, outparam) are fixed handles below
//! [`TABLE_BASE`], so the fast path never touches a table. Resources a guest
//! can create several of (timers, outbound requests and their responses)
//! live in [`Table`].

use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::rng::{MAX_RANDOM_BYTES, WorkerRng};
use crate::tls::ConnWriter;
use bytes::Bytes;
use tokio::sync::{Notify, mpsc};
use tokio::time::Instant;
use wasmtime::{
    AsContextMut, Caller, Linker, Memory, Result, StoreLimits, TypedFunc,
};

const HTTP: &str = "wasi:http/types@0.2.12";
const STREAMS: &str = "wasi:io/streams@0.2.12";
const STREAMS_0: &str = "wasi:io/streams@0.2.0";
const POLL: &str = "wasi:io/poll@0.2.12";

pub(crate) const INCOMING_REQUEST: u32 = 1;
pub(crate) const RESPONSE_OUTPARAM: u32 = 10;
const REQUEST_HEADERS: u32 = 2;
const REQUEST_BODY: u32 = 3;
const REQUEST_BODY_STREAM: u32 = 4;
const OUTGOING_RESPONSE: u32 = 6;
const RESPONSE_BODY: u32 = 7;
const RESPONSE_BODY_STREAM: u32 = 8;
const STDERR: u32 = 9;
const TABLE_BASE: u32 = 100;

/// `error-code` discriminants from `wasi:http/types`.
const ERROR_DESTINATION_NOT_FOUND: u8 = 2;
const ERROR_CONNECTION_REFUSED: u8 = 6;
const ERROR_CONNECTION_TIMEOUT: u8 = 8;
const ERROR_TLS_CERTIFICATE: u8 = 13;
const ERROR_URI_INVALID: u8 = 19;
const ERROR_INTERNAL: u8 = 38;

/// Maximum outbound request body buffered by the host (16 MiB).
const MAX_OUTBOUND_BODY: usize = 16 * 1024 * 1024;
/// Maximum outbound response body buffered by the host (32 MiB).
const MAX_OUTBOUND_RESPONSE_BODY: usize = 32 * 1024 * 1024;
/// Maximum total bytes stored in a single guest `Fields` resource (64 KiB).
const MAX_FIELDS_BYTES: usize = 64 * 1024;
/// Maximum number of header entries in a single guest `Fields` resource.
const MAX_FIELDS_ENTRIES: usize = 256;
/// Maximum aggregate bytes across all live `Fields` resources in one instance (256 KiB).
const MAX_TOTAL_FIELDS_BYTES: usize = 256 * 1024;
/// Maximum number of simultaneously live `Fields` resources in one instance.
const MAX_LIVE_FIELDS: usize = 64;
/// Default outbound HTTP request timeout when guest `request-options` omits one.
const DEFAULT_OUTBOUND_TIMEOUT: Duration = Duration::from_secs(30);
/// Hard cap on guest-requested outbound HTTP timeout.
const MAX_OUTBOUND_TIMEOUT: Duration = Duration::from_secs(120);

type HeaderPairs = Vec<(String, Vec<u8>)>;
type Outcome = std::result::Result<(u16, HeaderPairs, Bytes), u8>;

#[derive(Default)]
struct OutboundBodyInner {
    buf: Vec<u8>,
    finished: bool,
    aborted: bool,
}

#[derive(Default)]
struct OutboundBodyState {
    inner: Mutex<OutboundBodyInner>,
    notify: Notify,
}

impl OutboundBodyState {
    #[cfg(test)]
    fn from_bytes(bytes: Vec<u8>) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(OutboundBodyInner {
                buf: bytes,
                finished: true,
                aborted: false,
            }),
            notify: Notify::new(),
        })
    }

    fn finish(&self) {
        if let Ok(mut inner) = self.inner.lock() {
            inner.finished = true;
        }
        self.notify.notify_waiters();
    }

    fn abort_if_unfinished(&self) {
        let changed = self.inner.lock().is_ok_and(|mut inner| {
            if inner.finished {
                false
            } else {
                inner.finished = true;
                inner.aborted = true;
                true
            }
        });
        if changed {
            self.notify.notify_waiters();
        }
    }

    async fn take_when_finished(&self) -> std::result::Result<Vec<u8>, u8> {
        loop {
            let notified = self.notify.notified();
            {
                let mut inner =
                    self.inner.lock().map_err(|_| ERROR_INTERNAL)?;
                if inner.finished {
                    if inner.aborted {
                        return Err(ERROR_INTERNAL);
                    }
                    return Ok(std::mem::take(&mut inner.buf));
                }
            }
            notified.await;
        }
    }
}

/// Outbound HTTP request payload built from WASI resources and passed to `reqwest`.
struct OutboundSpec {
    method: String,
    url: String,
    headers: HeaderPairs,
    body: Arc<OutboundBodyState>,
    connect_timeout: Option<Duration>,
    first_byte_timeout: Option<Duration>,
    between_bytes_timeout: Option<Duration>,
}

/// An outbound request in flight; the spawned task fills `outcome`.
#[derive(Default)]
pub(crate) struct Pending {
    outcome: Mutex<Option<Outcome>>,
}

impl Pending {
    fn is_done(&self) -> bool {
        self.outcome
            .lock()
            .map_or(true, |outcome| outcome.is_some())
    }
}

/// Failure reported by the host-side streaming request-body reader.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StreamBodyError {
    BadFraming,
    TooLarge,
    TimedOut,
    Disconnected,
}

/// Host-side streaming request body fed by a per-connection reader task.
pub(crate) struct RequestBodyStream {
    rx: mpsc::Receiver<std::result::Result<Vec<u8>, StreamBodyError>>,
    buf: Vec<u8>,
    offset: usize,
    closed: bool,
    error: Option<StreamBodyError>,
}

enum StreamRead {
    Bytes(Vec<u8>),
    Closed,
    Failed,
}

impl RequestBodyStream {
    pub(crate) fn new(
        rx: mpsc::Receiver<std::result::Result<Vec<u8>, StreamBodyError>>,
    ) -> Self {
        Self {
            rx,
            buf: Vec::new(),
            offset: 0,
            closed: false,
            error: None,
        }
    }

    pub(crate) fn error(&self) -> Option<StreamBodyError> {
        self.error
    }

    pub(crate) fn is_eof(&mut self) -> bool {
        self.poll_try_fill();
        self.closed && self.offset == self.buf.len() && self.error.is_none()
    }

    fn poll_try_fill(&mut self) {
        if self.offset < self.buf.len() || self.closed || self.error.is_some() {
            return;
        }
        self.buf.clear();
        self.offset = 0;
        loop {
            match self.rx.try_recv() {
                Ok(Ok(chunk)) if chunk.is_empty() => {}
                Ok(Ok(chunk)) => {
                    self.buf = chunk;
                    return;
                }
                Ok(Err(err)) => {
                    self.error = Some(err);
                    self.closed = true;
                    return;
                }
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    self.closed = true;
                    return;
                }
                Err(mpsc::error::TryRecvError::Empty) => return,
            }
        }
    }

    fn is_ready(&mut self) -> bool {
        self.poll_try_fill();
        self.offset < self.buf.len() || self.closed || self.error.is_some()
    }

    fn take_buffered(&mut self, max: usize) -> Option<Vec<u8>> {
        if self.offset >= self.buf.len() {
            return None;
        }
        let available = self.buf.len() - self.offset;
        let take = available.min(max);
        let out = if self.offset == 0 && take == self.buf.len() {
            std::mem::take(&mut self.buf)
        } else {
            let slice = self.buf[self.offset..self.offset + take].to_vec();
            self.offset += take;
            if self.offset == self.buf.len() {
                self.buf.clear();
                self.offset = 0;
            }
            slice
        };
        Some(out)
    }

    fn read_nonblocking(&mut self, max: usize) -> StreamRead {
        self.poll_try_fill();
        if let Some(bytes) = self.take_buffered(max) {
            return StreamRead::Bytes(bytes);
        }
        if self.error.is_some() {
            StreamRead::Failed
        } else if self.closed {
            StreamRead::Closed
        } else {
            StreamRead::Bytes(Vec::new())
        }
    }

    async fn read_blocking(&mut self, max: usize) -> StreamRead {
        loop {
            if let Some(bytes) = self.take_buffered(max) {
                return StreamRead::Bytes(bytes);
            }
            if self.error.is_some() {
                return StreamRead::Failed;
            }
            if self.closed {
                return StreamRead::Closed;
            }
            match self.rx.recv().await {
                Some(Ok(chunk)) if chunk.is_empty() => {}
                Some(Ok(chunk)) => {
                    self.buf = chunk;
                    self.offset = 0;
                }
                Some(Err(err)) => {
                    self.error = Some(err);
                    self.closed = true;
                    return StreamRead::Failed;
                }
                None => {
                    self.closed = true;
                    return StreamRead::Closed;
                }
            }
        }
    }
}

enum Resource {
    Fields(HeaderPairs),
    OutgoingRequest {
        method: String,
        scheme: Option<String>,
        authority: Option<String>,
        path: Option<String>,
        headers: HeaderPairs,
        body: Arc<OutboundBodyState>,
        body_taken: bool,
    },
    OutgoingBody(Arc<OutboundBodyState>),
    OutputStream(Arc<OutboundBodyState>),
    RequestOptions {
        connect_timeout: Option<Duration>,
        first_byte_timeout: Option<Duration>,
        between_bytes_timeout: Option<Duration>,
    },
    Future {
        pending: Arc<Pending>,
        taken: bool,
    },
    IncomingResponse {
        status: u16,
        headers: HeaderPairs,
        body: Option<Bytes>,
    },
    IncomingBody(Option<Bytes>),
    InputStream(Bytes),
    Timer(Instant),
    FutureReady(Arc<Pending>),
    RequestBodyReady,
    StreamError,
    AlwaysReady,
}

fn pairs_bytes(pairs: &HeaderPairs) -> usize {
    pairs
        .iter()
        .map(|(k, v)| k.len().saturating_add(v.len()))
        .sum()
}

#[derive(Default)]
pub(crate) struct Table {
    slots: Vec<Option<Resource>>,
    free: Vec<usize>,
    fields_bytes: usize,
    live_fields: usize,
}

impl Table {
    fn push(&mut self, resource: Resource) -> u32 {
        let index = if let Some(index) = self.free.pop() {
            self.slots[index] = Some(resource);
            index
        } else {
            self.slots.push(Some(resource));
            self.slots.len() - 1
        };
        TABLE_BASE + u32::try_from(index).expect("fewer than 2^32 resources")
    }

    fn push_fields(&mut self, pairs: HeaderPairs) -> Result<u32> {
        let bytes = pairs_bytes(&pairs);
        if self.live_fields >= MAX_LIVE_FIELDS
            || self.fields_bytes.saturating_add(bytes) > MAX_TOTAL_FIELDS_BYTES
        {
            wasmtime::bail!("guest header allocation exceeded instance limit");
        }
        self.live_fields += 1;
        self.fields_bytes = self.fields_bytes.saturating_add(bytes);
        Ok(self.push(Resource::Fields(pairs)))
    }

    fn get_mut(&mut self, handle: u32) -> Option<&mut Resource> {
        let index = addr(handle.checked_sub(TABLE_BASE)?);
        self.slots.get_mut(index)?.as_mut()
    }

    fn remove(&mut self, handle: u32) -> Option<Resource> {
        let index = addr(handle.checked_sub(TABLE_BASE)?);
        let resource = self.slots.get_mut(index)?.take();
        if let Some(Resource::Fields(ref pairs)) = resource {
            self.live_fields = self.live_fields.saturating_sub(1);
            self.fields_bytes =
                self.fields_bytes.saturating_sub(pairs_bytes(pairs));
        }
        if resource.is_some() {
            self.free.push(index);
        }
        resource
    }

    pub(crate) fn clear(&mut self) {
        self.slots.clear();
        self.free.clear();
        self.fields_bytes = 0;
        self.live_fields = 0;
    }
}

/// Tracks time a streamed request's guest spends suspended waiting for
/// request-body bytes so upload time is excluded from the guest execution
/// timeout without letting CPU-bound guests overrun their execution budget.
pub(crate) struct BodyWaitTracker {
    origin: Instant,
    exec_timeout: Duration,
    epoch_tick: Option<Duration>,
    total_ns: AtomicU64,
    /// `elapsed_ns + 1` while currently awaiting request-body bytes, or `0`.
    waiting_since_ns: AtomicU64,
}

impl BodyWaitTracker {
    pub(crate) fn new(
        origin: Instant,
        exec_timeout: Duration,
        epoch_tick: Option<Duration>,
    ) -> Self {
        Self {
            origin,
            exec_timeout,
            epoch_tick,
            total_ns: AtomicU64::new(0),
            waiting_since_ns: AtomicU64::new(0),
        }
    }

    fn elapsed_ns(&self) -> u64 {
        u64::try_from(self.origin.elapsed().as_nanos()).unwrap_or(u64::MAX)
    }

    pub(crate) fn enter(&self) -> BodyWaitGuard<'_> {
        let start = self.elapsed_ns();
        self.waiting_since_ns
            .store(start.saturating_add(1), Ordering::Release);
        BodyWaitGuard {
            tracker: self,
            start_ns: start,
        }
    }

    pub(crate) fn waited(&self) -> Duration {
        let total = self.total_ns.load(Ordering::Acquire);
        let since = self.waiting_since_ns.load(Ordering::Acquire);
        let extra = if since == 0 {
            0
        } else {
            self.elapsed_ns().saturating_sub(since - 1)
        };
        Duration::from_nanos(total.saturating_add(extra))
    }

    pub(crate) fn is_waiting(&self) -> bool {
        self.waiting_since_ns.load(Ordering::Acquire) != 0
    }

    pub(crate) fn remaining_epoch_ticks(&self) -> Option<u64> {
        let tick_ns = self.epoch_tick?.as_nanos();
        let exec_elapsed = self.origin.elapsed().saturating_sub(self.waited());
        let remaining = self.exec_timeout.saturating_sub(exec_elapsed);
        // Round up and add one tick so a shared epoch tick arriving
        // immediately after `set_epoch_deadline` cannot cut the remaining
        // execution budget short.
        let ticks = u64::try_from(remaining.as_nanos().div_ceil(tick_ns))
            .unwrap_or(u64::MAX)
            .saturating_add(1);
        Some(ticks)
    }
}

pub(crate) struct BodyWaitGuard<'a> {
    tracker: &'a BodyWaitTracker,
    start_ns: u64,
}

impl Drop for BodyWaitGuard<'_> {
    fn drop(&mut self) {
        let delta = self.tracker.elapsed_ns().saturating_sub(self.start_ns);
        self.tracker.total_ns.fetch_add(delta, Ordering::AcqRel);
        self.tracker.waiting_since_ns.store(0, Ordering::Release);
    }
}

pub(crate) struct Host {
    pub memory: Option<Memory>,
    pub realloc: Option<TypedFunc<(u32, u32, u32, u32), u32>>,
    pub limits: StoreLimits,
    pub client: reqwest::Client,
    pub notify: Arc<Notify>,
    pub table: Table,
    pub method: Vec<u8>,
    pub target: Vec<u8>,
    /// Guest copy of `target`, allocated before the call so the fast path
    /// makes no nested wasm call (and needs no second fiber stack).
    pub target_at: Option<u32>,
    pub headers: Vec<u8>,
    pub body: Vec<u8>,
    pub body_read: bool,
    pub body_stream: Option<RequestBodyStream>,
    pub body_wait: Option<Arc<BodyWaitTracker>>,
    pub responded: bool,
    pub status: u16,
    pub response_headers: Vec<u8>,
    /// The guest's `content-length`, sent only in answer to `HEAD`.
    pub declared_length: Option<u64>,
    pub response_body: Vec<u8>,
    /// Set once a response head with `transfer-encoding: chunked` was sent.
    pub streaming: bool,
    /// The connection, lent to the store for the duration of one request so
    /// a response can be streamed while the guest waits on host I/O.
    pub writer: Option<ConnWriter>,
    /// Optional `Alt-Svc` header value advertised on TCP HTTPS responses when
    /// HTTP/3 is active.
    pub alt_svc: Option<Arc<str>>,
    /// Explicitly configured guest environment variables (`wasi:cli/environment`).
    pub env: Arc<[(String, String)]>,
    /// Lazily OS-seeded per-instance `ChaCha20` CSPRNG for `wasi:random`.
    pub rng: Option<Box<WorkerRng>>,
    #[cfg(feature = "count-calls")]
    pub calls: u32,
}

impl Host {
    pub(crate) fn new(
        limits: StoreLimits,
        client: reqwest::Client,
        env: Arc<[(String, String)]>,
    ) -> Self {
        Self {
            memory: None,
            realloc: None,
            limits,
            client,
            notify: Arc::default(),
            table: Table::default(),
            method: Vec::new(),
            target: Vec::new(),
            target_at: None,
            headers: Vec::new(),
            body: Vec::new(),
            body_read: false,
            body_stream: None,
            body_wait: None,
            responded: false,
            status: 500,
            response_headers: Vec::new(),
            declared_length: None,
            response_body: Vec::new(),
            streaming: false,
            writer: None,
            alt_svc: None,
            env,
            rng: None,
            #[cfg(feature = "count-calls")]
            calls: 0,
        }
    }

    pub(crate) fn rng_mut(&mut self) -> Result<&mut WorkerRng> {
        if self.rng.is_none() {
            self.rng = Some(Box::new(WorkerRng::new()?));
        }
        self.rng
            .as_deref_mut()
            .ok_or_else(|| wasmtime::format_err!("rng not initialized"))
    }

    pub(crate) fn write_head(&self, out: &mut Vec<u8>, framing: Framing) {
        let _ =
            write!(out, "HTTP/1.1 {} {}\r\n", self.status, reason(self.status));
        out.extend_from_slice(&self.response_headers);
        if self.method == b"HEAD" {
            if let Some(length) = self.declared_length {
                let _ = write!(out, "content-length: {length}\r\n");
            }
            out.extend_from_slice(b"\r\n");
        } else if framing == Framing::Chunked {
            out.extend_from_slice(b"transfer-encoding: chunked\r\n\r\n");
        } else {
            let _ = write!(
                out,
                "content-length: {}\r\n\r\n",
                self.response_body.len()
            );
        }
    }
}

/// How a response body is delimited on the wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Framing {
    /// `content-length`, or no body.
    Length,
    /// `transfer-encoding: chunked`, for a body still being produced.
    Chunked,
}

pub(crate) fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        204 => "No Content",
        301 => "Moved Permanently",
        302 => "Found",
        303 => "See Other",
        304 => "Not Modified",
        307 => "Temporary Redirect",
        308 => "Permanent Redirect",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        411 => "Length Required",
        413 => "Content Too Large",
        417 => "Expectation Failed",
        418 => "I'm a teapot",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "",
    }
}

pub(crate) fn write_chunk(out: &mut Vec<u8>, bytes: &[u8]) {
    if !bytes.is_empty() {
        let _ = write!(out, "{:x}\r\n", bytes.len());
        out.extend_from_slice(bytes);
        out.extend_from_slice(b"\r\n");
    }
}

type Cx<'a> = Caller<'a, Host>;

fn memory<'a>(cx: &'a mut Cx<'_>) -> &'a mut [u8] {
    let memory = cx.data().memory.expect("memory export");
    memory.data_mut(cx)
}

/// Converts a guest address or length; Wasmtime only runs on 64-bit hosts.
pub(crate) fn addr(value: u32) -> usize {
    usize::try_from(value).expect("usize holds every u32")
}

/// Converts a host length to a guest length.
pub(crate) fn guest_len(len: usize) -> Result<u32> {
    u32::try_from(len)
        .map_err(|_| wasmtime::format_err!("{len} bytes exceed guest memory"))
}

fn range<'a>(cx: &'a mut Cx<'_>, at: u32, len: usize) -> Result<&'a mut [u8]> {
    let start = addr(at);
    memory(cx)
        .get_mut(start..start + len)
        .ok_or_else(|| wasmtime::format_err!("guest pointer out of bounds"))
}

fn slice<'a>(cx: &'a mut Cx<'_>, at: u32, len: u32) -> Result<&'a [u8]> {
    Ok(range(cx, at, addr(len))?)
}

fn w8(cx: &mut Cx<'_>, at: u32, value: u8) -> Result<()> {
    range(cx, at, 1)?[0] = value;
    Ok(())
}

fn w32(cx: &mut Cx<'_>, at: u32, value: u32) -> Result<()> {
    range(cx, at, 4)?.copy_from_slice(&value.to_le_bytes());
    Ok(())
}

fn w64(cx: &mut Cx<'_>, at: u32, value: u64) -> Result<()> {
    range(cx, at, 8)?.copy_from_slice(&value.to_le_bytes());
    Ok(())
}

fn r32(cx: &mut Cx<'_>, at: u32) -> Result<u32> {
    let bytes = range(cx, at, 4)?;
    Ok(u32::from_le_bytes(
        bytes.try_into().expect("range returns 4 bytes"),
    ))
}

fn string(cx: &mut Cx<'_>, at: u32, len: u32) -> Result<String> {
    Ok(String::from_utf8_lossy(slice(cx, at, len)?).into_owned())
}

async fn alloc(cx: &mut Cx<'_>, align: u32, len: u32) -> Result<u32> {
    if len == 0 {
        return Ok(align);
    }
    let realloc = cx.data().realloc.clone().expect("cabi_realloc export");
    realloc.call_async(&mut *cx, (0, 0, align, len)).await
}

async fn put(cx: &mut Cx<'_>, bytes: &[u8]) -> Result<u32> {
    let at = alloc(cx, 1, guest_len(bytes.len())?).await?;
    range(cx, at, bytes.len())?.copy_from_slice(bytes);
    Ok(at)
}

/// Writes `result<own<T>, E>` = `ok(handle)` at `ret`.
fn ok_handle(cx: &mut Cx<'_>, ret: u32, handle: u32) -> Result<()> {
    w8(cx, ret, 0)?;
    w32(cx, ret + 4, handle)
}

/// Writes `result<list<u8>, stream-error>` for one read of `bytes`.
async fn read_result(
    cx: &mut Cx<'_>,
    ret: u32,
    bytes: Option<&[u8]>,
) -> Result<()> {
    if let Some(bytes) = bytes {
        let at = put(cx, bytes).await?;
        w8(cx, ret, 0)?;
        w32(cx, ret + 4, at)?;
        w32(cx, ret + 8, guest_len(bytes.len())?)?;
    } else {
        w8(cx, ret, 1)?;
        w8(cx, ret + 4, 1)?; // stream-error::closed
    }
    Ok(())
}

async fn write_stream_read(
    cx: &mut Cx<'_>,
    ret: u32,
    outcome: StreamRead,
) -> Result<()> {
    match outcome {
        StreamRead::Bytes(bytes) => read_result(cx, ret, Some(&bytes)).await,
        StreamRead::Closed => read_result(cx, ret, None).await,
        StreamRead::Failed => {
            let err_handle = cx.data_mut().table.push(Resource::StreamError);
            w8(cx, ret, 1)?;
            w8(cx, ret + 4, 0)?; // stream-error::last-operation-failed
            w32(cx, ret + 8, err_handle)
        }
    }
}

enum ReadMode {
    NonBlocking,
    Blocking,
}

async fn read(
    cx: &mut Cx<'_>,
    this: u32,
    max: u64,
    ret: u32,
    mode: ReadMode,
) -> Result<()> {
    let max = usize::try_from(max).unwrap_or(usize::MAX).min(1 << 20);
    if this == REQUEST_BODY_STREAM {
        if let Some(mut stream) = cx.data_mut().body_stream.take() {
            let tracker = cx.data().body_wait.clone();
            let outcome = match mode {
                ReadMode::Blocking => {
                    let _guard = tracker.as_deref().map(BodyWaitTracker::enter);
                    stream.read_blocking(max).await
                }
                ReadMode::NonBlocking => stream.read_nonblocking(max),
            };
            cx.data_mut().body_stream = Some(stream);
            if matches!(mode, ReadMode::Blocking)
                && let Some(ticks) = tracker
                    .as_deref()
                    .and_then(BodyWaitTracker::remaining_epoch_ticks)
            {
                cx.as_context_mut().set_epoch_deadline(ticks);
            }
            return write_stream_read(cx, ret, outcome).await;
        }
        if cx.data().body_read || cx.data().body.is_empty() {
            return read_result(cx, ret, None).await;
        }
        cx.data_mut().body_read = true;
        let body = std::mem::take(&mut cx.data_mut().body);
        let result = read_result(cx, ret, Some(&body)).await;
        cx.data_mut().body = body;
        return result;
    }
    let chunk = match cx.data_mut().table.get_mut(this) {
        Some(Resource::InputStream(data)) if !data.is_empty() => {
            Some(data.split_to(max.min(data.len())))
        }
        _ => None,
    };
    read_result(cx, ret, chunk.as_deref()).await
}

/// Sends the response produced so far, switching to chunked encoding, so
/// a client sees streamed output while the guest waits.
async fn flush_streamed(cx: &mut Cx<'_>) -> Result<()> {
    let host = cx.data_mut();
    if !host.responded || (host.streaming && host.response_body.is_empty()) {
        return Ok(());
    }
    let Some(mut writer) = host.writer.take() else {
        return Ok(());
    };
    let written = if writer.is_framed() {
        let mut res = Ok(());
        if !host.streaming {
            if let Some(alt_svc) = host.alt_svc.clone() {
                crate::maybe_append_alt_svc_headers(
                    &mut host.response_headers,
                    &alt_svc,
                );
            }
            let status = host.status;
            let declared_length = host.declared_length;
            let headers = std::mem::take(&mut host.response_headers);
            res = writer
                .framed_send_head(status, &headers, declared_length)
                .await;
            cx.data_mut().response_headers = headers;
            cx.data_mut().streaming = true;
        }
        let is_head = cx.data().method == b"HEAD";
        let body = std::mem::take(&mut cx.data_mut().response_body);
        if res.is_ok() && !is_head && !body.is_empty() {
            res = writer
                .framed_send_chunk(&body, crate::h2::StreamEnd::More)
                .await;
        }
        res
    } else {
        let mut out = Vec::new();
        if !host.streaming {
            if let Some(alt_svc) = host.alt_svc.clone() {
                crate::maybe_append_alt_svc_headers(
                    &mut host.response_headers,
                    &alt_svc,
                );
            }
            host.write_head(&mut out, Framing::Chunked);
            host.streaming = true;
        }
        if host.method != b"HEAD" {
            write_chunk(&mut out, &host.response_body);
        }
        host.response_body.clear();
        writer.write_all(&out).await
    };
    cx.data_mut().writer = Some(writer);
    // A closed client is reported when the response is finished.
    let _ = written;
    Ok(())
}

fn spawn_request(cx: &mut Cx<'_>, spec: OutboundSpec) -> Arc<Pending> {
    let pending = Arc::new(Pending::default());
    let (client, notify) =
        (cx.data().client.clone(), Arc::clone(&cx.data().notify));
    let task = Arc::clone(&pending);
    tokio::spawn(async move {
        let outcome = execute_outbound(&client, spec).await;
        if let Ok(mut slot) = task.outcome.lock() {
            *slot = Some(outcome);
        }
        notify.notify_one();
    });
    pending
}

async fn execute_outbound(
    client: &reqwest::Client,
    spec: OutboundSpec,
) -> Outcome {
    let Ok(method) = reqwest::Method::from_bytes(spec.method.as_bytes()) else {
        return Err(ERROR_URI_INVALID);
    };
    let overall_deadline = Instant::now() + MAX_OUTBOUND_TIMEOUT;
    let body_wait = spec
        .first_byte_timeout
        .or(spec.connect_timeout)
        .unwrap_or(DEFAULT_OUTBOUND_TIMEOUT)
        .min(MAX_OUTBOUND_TIMEOUT);
    let body_bytes =
        match tokio::time::timeout(body_wait, spec.body.take_when_finished())
            .await
        {
            Ok(Ok(bytes)) => bytes,
            Ok(Err(code)) => return Err(code),
            Err(_) => return Err(ERROR_CONNECTION_TIMEOUT),
        };
    let mut builder = client.request(method, &spec.url);
    for (name, value) in &spec.headers {
        if is_forbidden_outbound_header(name) {
            continue;
        }
        let Ok(header_name) =
            reqwest::header::HeaderName::from_bytes(name.as_bytes())
        else {
            return Err(ERROR_INTERNAL);
        };
        let Ok(header_value) = reqwest::header::HeaderValue::from_bytes(value)
        else {
            return Err(ERROR_INTERNAL);
        };
        builder = builder.header(header_name, header_value);
    }
    if !body_bytes.is_empty() {
        builder = builder.body(body_bytes);
    }
    let remaining = overall_deadline.saturating_duration_since(Instant::now());
    let first_byte_budget = spec
        .first_byte_timeout
        .unwrap_or(DEFAULT_OUTBOUND_TIMEOUT)
        .min(MAX_OUTBOUND_TIMEOUT)
        .min(remaining);
    let first_byte_deadline = Instant::now() + first_byte_budget;
    let mut response = match tokio::time::timeout_at(
        first_byte_deadline,
        builder.send(),
    )
    .await
    {
        Ok(Ok(resp)) => resp,
        Ok(Err(error)) => return Err(error_code(&error)),
        Err(_) => return Err(ERROR_CONNECTION_TIMEOUT),
    };
    let status = response.status().as_u16();
    let headers: HeaderPairs = response
        .headers()
        .iter()
        .map(|(k, v)| (k.as_str().to_owned(), v.as_bytes().to_vec()))
        .collect();
    if let Some(len) = response.content_length()
        && usize::try_from(len).is_ok_and(|n| n > MAX_OUTBOUND_RESPONSE_BODY)
    {
        return Err(ERROR_INTERNAL);
    }
    let chunk_timeout = spec
        .between_bytes_timeout
        .unwrap_or(DEFAULT_OUTBOUND_TIMEOUT)
        .min(MAX_OUTBOUND_TIMEOUT);
    let body = read_outbound_body(
        &mut response,
        first_byte_deadline,
        overall_deadline,
        chunk_timeout,
    )
    .await?;
    Ok((status, headers, Bytes::from(body)))
}

async fn read_outbound_body(
    response: &mut reqwest::Response,
    first_byte_deadline: Instant,
    overall_deadline: Instant,
    chunk_timeout: Duration,
) -> std::result::Result<Vec<u8>, u8> {
    let mut body = Vec::new();
    let mut received_first_byte = false;
    loop {
        let now = Instant::now();
        let remaining = overall_deadline.saturating_duration_since(now);
        if remaining.is_zero() {
            return Err(ERROR_CONNECTION_TIMEOUT);
        }
        let step_timeout = if received_first_byte {
            chunk_timeout.min(remaining)
        } else {
            first_byte_deadline
                .saturating_duration_since(now)
                .min(remaining)
        };
        let chunk =
            match tokio::time::timeout(step_timeout, response.chunk()).await {
                Ok(Ok(chunk)) => chunk,
                Ok(Err(error)) => return Err(error_code(&error)),
                Err(_) => return Err(ERROR_CONNECTION_TIMEOUT),
            };
        let Some(chunk) = chunk else {
            break;
        };
        if !chunk.is_empty() {
            received_first_byte = true;
        }
        if body.len().saturating_add(chunk.len()) > MAX_OUTBOUND_RESPONSE_BODY {
            return Err(ERROR_INTERNAL);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn is_forbidden_outbound_header(name: &str) -> bool {
    name.eq_ignore_ascii_case("host")
        || name.eq_ignore_ascii_case("content-length")
        || name.eq_ignore_ascii_case("transfer-encoding")
        || name.eq_ignore_ascii_case("connection")
        || name.eq_ignore_ascii_case("keep-alive")
        || name.eq_ignore_ascii_case("upgrade")
}

fn error_code(error: &reqwest::Error) -> u8 {
    if error.is_timeout() {
        ERROR_CONNECTION_TIMEOUT
    } else if error.is_connect() {
        let message = format!("{error:?}");
        if message.contains("dns error") {
            ERROR_DESTINATION_NOT_FOUND
        } else if message.contains("InvalidCertificate") {
            ERROR_TLS_CERTIFICATE
        } else {
            ERROR_CONNECTION_REFUSED
        }
    } else if error.is_builder() {
        ERROR_URI_INVALID
    } else {
        ERROR_INTERNAL
    }
}

/// Writes `result<own<future-incoming-response>, error-code>` or the
/// `option<result<result<own<incoming-response>, error-code>, ()>>` payload
/// of an error code at `at`.
fn error_at(cx: &mut Cx<'_>, at: u32, code: u8) -> Result<()> {
    w8(cx, at, code)?;
    if code == ERROR_INTERNAL {
        w8(cx, at + 8, 0)?; // internal-error(none)
    }
    Ok(())
}

/// Registers every import the adapter's core module uses.
#[expect(
    clippy::too_many_lines,
    reason = "a flat table of imports reads best in one place"
)]
pub(crate) fn link(linker: &mut Linker<Host>) -> Result<()> {
    // Incoming request.
    linker.func_wrap_async(
        HTTP,
        "[method]incoming-request.path-with-query",
        |mut cx: Cx<'_>, (_this, ret): (u32, u32)| {
            Box::new(async move {
                let target = std::mem::take(&mut cx.data_mut().target);
                let at = match cx.data_mut().target_at.take() {
                    Some(at) => Ok(at),
                    None => put(&mut cx, &target).await,
                };
                let len = guest_len(target.len())?;
                cx.data_mut().target = target;
                w8(&mut cx, ret, 1)?;
                w32(&mut cx, ret + 4, at?)?;
                w32(&mut cx, ret + 8, len)?;
                Ok(())
            })
        },
    )?;
    linker.func_wrap_async(
        HTTP,
        "[method]incoming-request.method",
        |mut cx: Cx<'_>, (_this, ret): (u32, u32)| {
            Box::new(async move {
                const NAMES: [&[u8]; 9] = [
                    b"GET", b"HEAD", b"POST", b"PUT", b"DELETE", b"CONNECT",
                    b"OPTIONS", b"TRACE", b"PATCH",
                ];
                let method = std::mem::take(&mut cx.data_mut().method);
                let known =
                    NAMES.iter().position(|name| *name == method.as_slice());
                let result = match known {
                    Some(index) => w8(&mut cx, ret, u8::try_from(index)?),
                    None => match put(&mut cx, &method).await {
                        Ok(at) => w8(&mut cx, ret, 9)
                            .and_then(|()| w32(&mut cx, ret + 4, at))
                            .and_then(|()| guest_len(method.len()))
                            .and_then(|len| w32(&mut cx, ret + 8, len)),
                        Err(error) => Err(error),
                    },
                };
                cx.data_mut().method = method;
                result
            })
        },
    )?;
    linker.func_wrap(
        HTTP,
        "[method]incoming-request.headers",
        |_: Cx<'_>, _this: u32| -> u32 { REQUEST_HEADERS },
    )?;
    linker.func_wrap_async(
        HTTP,
        "[method]fields.entries",
        |mut cx: Cx<'_>, (this, ret): (u32, u32)| {
            Box::new(async move {
                if this == REQUEST_HEADERS {
                    let headers = std::mem::take(&mut cx.data_mut().headers);
                    let result = entries(&mut cx, &headers, ret).await;
                    cx.data_mut().headers = headers;
                    return result;
                }
                let pairs = match cx.data_mut().table.get_mut(this) {
                    Some(Resource::Fields(pairs)) => pairs.clone(),
                    _ => Vec::new(),
                };
                entries_from_pairs(&mut cx, &pairs, ret).await
            })
        },
    )?;
    linker.func_wrap_async(
        HTTP,
        "[method]fields.get",
        |mut cx: Cx<'_>, (this, ptr, len, ret): (u32, u32, u32, u32)| {
            Box::new(async move {
                let name = slice(&mut cx, ptr, len)?.to_vec();
                let values: Vec<Vec<u8>> = if this == REQUEST_HEADERS {
                    collect_header_values(&cx.data().headers, &name)
                } else {
                    match cx.data_mut().table.get_mut(this) {
                        Some(Resource::Fields(pairs)) => pairs
                            .iter()
                            .filter(|(k, _)| {
                                k.as_bytes().eq_ignore_ascii_case(&name)
                            })
                            .map(|(_, v)| v.clone())
                            .collect(),
                        _ => Vec::new(),
                    }
                };
                write_byte_list(&mut cx, &values, ret).await
            })
        },
    )?;
    linker.func_wrap(
        HTTP,
        "[method]fields.has",
        |mut cx: Cx<'_>, this: u32, ptr: u32, len: u32| -> Result<u32> {
            let name = slice(&mut cx, ptr, len)?.to_vec();
            if this == REQUEST_HEADERS {
                return Ok(u32::from(has_header(&cx.data().headers, &name)));
            }
            let found = match cx.data_mut().table.get_mut(this) {
                Some(Resource::Fields(pairs)) => pairs
                    .iter()
                    .any(|(k, _)| k.as_bytes().eq_ignore_ascii_case(&name)),
                _ => false,
            };
            Ok(u32::from(found))
        },
    )?;
    linker.func_wrap(
        HTTP,
        "[method]fields.set",
        |mut cx: Cx<'_>,
         this: u32,
         name_ptr: u32,
         name_len: u32,
         list_ptr: u32,
         list_len: u32,
         ret: u32|
         -> Result<()> {
            let name = string(&mut cx, name_ptr, name_len)?;
            if !is_valid_header_name(&name) {
                w8(&mut cx, ret, 1)?;
                return w8(&mut cx, ret + 1, 0);
            }
            let count = addr(list_len);
            if count > MAX_FIELDS_ENTRIES {
                wasmtime::bail!("guest header entry count exceeded host limit");
            }
            let mut values = Vec::with_capacity(count);
            let mut added_bytes = 0_usize;
            for index in 0..list_len {
                let entry = list_ptr + index * 8;
                let (vptr, vlen) =
                    (r32(&mut cx, entry)?, r32(&mut cx, entry + 4)?);
                added_bytes = added_bytes
                    .saturating_add(name.len())
                    .saturating_add(addr(vlen));
                if added_bytes > MAX_FIELDS_BYTES {
                    wasmtime::bail!(
                        "guest header allocation exceeded host limit"
                    );
                }
                values.push(slice(&mut cx, vptr, vlen)?.to_vec());
            }
            let table = &mut cx.data_mut().table;
            let total_before = table.fields_bytes;
            if let Some(Resource::Fields(pairs)) = table.get_mut(this) {
                let old_bytes = pairs_bytes(pairs);
                let kept_count = pairs
                    .iter()
                    .filter(|(k, _)| !k.eq_ignore_ascii_case(&name))
                    .count();
                let kept_bytes: usize = pairs
                    .iter()
                    .filter(|(k, _)| !k.eq_ignore_ascii_case(&name))
                    .map(|(k, v)| k.len() + v.len())
                    .sum();
                let new_bytes = kept_bytes.saturating_add(added_bytes);
                let new_total = total_before
                    .saturating_sub(old_bytes)
                    .saturating_add(new_bytes);
                if kept_count + values.len() > MAX_FIELDS_ENTRIES
                    || new_bytes > MAX_FIELDS_BYTES
                    || new_total > MAX_TOTAL_FIELDS_BYTES
                {
                    wasmtime::bail!(
                        "guest header allocation exceeded host limit"
                    );
                }
                pairs.retain(|(k, _)| !k.eq_ignore_ascii_case(&name));
                for val in values {
                    pairs.push((name.clone(), val));
                }
                table.fields_bytes = new_total;
                w8(&mut cx, ret, 0)
            } else {
                w8(&mut cx, ret, 1)?;
                w8(&mut cx, ret + 1, 2) // immutable
            }
        },
    )?;
    linker.func_wrap(
        HTTP,
        "[method]fields.append",
        |mut cx: Cx<'_>,
         this: u32,
         name_ptr: u32,
         name_len: u32,
         val_ptr: u32,
         val_len: u32,
         ret: u32|
         -> Result<()> {
            let name = string(&mut cx, name_ptr, name_len)?;
            if !is_valid_header_name(&name) {
                w8(&mut cx, ret, 1)?;
                return w8(&mut cx, ret + 1, 0);
            }
            let val_len_usize = addr(val_len);
            if name.len().saturating_add(val_len_usize) > MAX_FIELDS_BYTES {
                wasmtime::bail!("guest header allocation exceeded host limit");
            }
            let val = slice(&mut cx, val_ptr, val_len)?.to_vec();
            let table = &mut cx.data_mut().table;
            let total_before = table.fields_bytes;
            if let Some(Resource::Fields(pairs)) = table.get_mut(this) {
                let cur_bytes = pairs_bytes(pairs);
                let delta = name.len().saturating_add(val.len());
                if pairs.len() >= MAX_FIELDS_ENTRIES
                    || cur_bytes.saturating_add(delta) > MAX_FIELDS_BYTES
                    || total_before.saturating_add(delta)
                        > MAX_TOTAL_FIELDS_BYTES
                {
                    wasmtime::bail!(
                        "guest header allocation exceeded host limit"
                    );
                }
                pairs.push((name, val));
                table.fields_bytes = total_before.saturating_add(delta);
                w8(&mut cx, ret, 0)
            } else {
                w8(&mut cx, ret, 1)?;
                w8(&mut cx, ret + 1, 2) // immutable
            }
        },
    )?;
    linker.func_wrap(
        HTTP,
        "[method]fields.delete",
        |mut cx: Cx<'_>,
         this: u32,
         name_ptr: u32,
         name_len: u32,
         ret: u32|
         -> Result<()> {
            let name = string(&mut cx, name_ptr, name_len)?;
            let table = &mut cx.data_mut().table;
            let total_before = table.fields_bytes;
            if let Some(Resource::Fields(pairs)) = table.get_mut(this) {
                let before = pairs_bytes(pairs);
                pairs.retain(|(k, _)| !k.eq_ignore_ascii_case(&name));
                let after = pairs_bytes(pairs);
                table.fields_bytes =
                    total_before.saturating_sub(before.saturating_sub(after));
                w8(&mut cx, ret, 0)
            } else {
                w8(&mut cx, ret, 1)?;
                w8(&mut cx, ret + 1, 2) // immutable
            }
        },
    )?;
    linker.func_wrap(
        HTTP,
        "[method]fields.clone",
        |mut cx: Cx<'_>, this: u32| -> Result<u32> {
            let pairs = if this == REQUEST_HEADERS {
                parse_raw_headers(&cx.data().headers)
            } else {
                match cx.data_mut().table.get_mut(this) {
                    Some(Resource::Fields(pairs)) => pairs.clone(),
                    _ => Vec::new(),
                }
            };
            cx.data_mut().table.push_fields(pairs)
        },
    )?;
    linker.func_wrap(
        HTTP,
        "[method]incoming-request.consume",
        |mut cx: Cx<'_>, _this: u32, ret: u32| {
            ok_handle(&mut cx, ret, REQUEST_BODY)
        },
    )?;
    linker.func_wrap(
        HTTP,
        "[method]incoming-body.stream",
        |mut cx: Cx<'_>, this: u32, ret: u32| {
            if this == REQUEST_BODY {
                return ok_handle(&mut cx, ret, REQUEST_BODY_STREAM);
            }
            let table = &mut cx.data_mut().table;
            let body = match table.get_mut(this) {
                Some(Resource::IncomingBody(body)) => body.take(),
                _ => None,
            };
            match body {
                Some(body) => {
                    let handle = table.push(Resource::InputStream(body));
                    ok_handle(&mut cx, ret, handle)
                }
                None => w8(&mut cx, ret, 1),
            }
        },
    )?;
    linker.func_wrap_async(
        STREAMS,
        "[method]input-stream.read",
        |mut cx: Cx<'_>, (this, len, ret): (u32, u64, u32)| {
            Box::new(async move {
                read(&mut cx, this, len, ret, ReadMode::NonBlocking).await
            })
        },
    )?;
    linker.func_wrap_async(
        STREAMS,
        "[method]input-stream.blocking-read",
        |mut cx: Cx<'_>, (this, len, ret): (u32, u64, u32)| {
            Box::new(async move {
                read(&mut cx, this, len, ret, ReadMode::Blocking).await
            })
        },
    )?;
    linker.func_wrap(
        STREAMS,
        "[method]input-stream.subscribe",
        |mut cx: Cx<'_>, this: u32| -> u32 {
            let resource = if this == REQUEST_BODY_STREAM
                && cx.data().body_stream.is_some()
            {
                Resource::RequestBodyReady
            } else {
                Resource::AlwaysReady
            };
            cx.data_mut().table.push(resource)
        },
    )?;

    // Outgoing response and independent `fields.from-list`.
    linker.func_wrap(
        HTTP,
        "[static]fields.from-list",
        |mut cx: Cx<'_>, list: u32, len: u32, ret: u32| -> Result<()> {
            let count = addr(len);
            if count > MAX_FIELDS_ENTRIES {
                wasmtime::bail!("guest header entry count exceeded host limit");
            }
            let mut pairs = Vec::with_capacity(count);
            let mut total_bytes = 0_usize;
            for index in 0..len {
                let entry = list + index * 16;
                let (name_ptr, name_len) =
                    (r32(&mut cx, entry)?, r32(&mut cx, entry + 4)?);
                let (val_ptr, val_len) =
                    (r32(&mut cx, entry + 8)?, r32(&mut cx, entry + 12)?);
                total_bytes = total_bytes
                    .saturating_add(addr(name_len))
                    .saturating_add(addr(val_len));
                if total_bytes > MAX_FIELDS_BYTES {
                    wasmtime::bail!(
                        "guest header allocation exceeded host limit"
                    );
                }
                let name = string(&mut cx, name_ptr, name_len)?;
                if !is_valid_header_name(&name) {
                    w8(&mut cx, ret, 1)?;
                    return w8(&mut cx, ret + 4, 0);
                }
                let val = slice(&mut cx, val_ptr, val_len)?.to_vec();
                pairs.push((name, val));
            }
            let handle = cx.data_mut().table.push_fields(pairs)?;
            ok_handle(&mut cx, ret, handle)
        },
    )?;
    linker.func_wrap(
        HTTP,
        "[constructor]outgoing-response",
        |mut cx: Cx<'_>, fields: u32| -> u32 {
            let pairs = match cx.data_mut().table.remove(fields) {
                Some(Resource::Fields(pairs)) => pairs,
                _ => Vec::new(),
            };
            let host = cx.data_mut();
            host.response_headers.clear();
            let mut declared = None;
            for (name, value) in pairs {
                // The host owns message framing.
                if name.eq_ignore_ascii_case("content-length") {
                    declared = std::str::from_utf8(&value)
                        .ok()
                        .and_then(|v| v.trim().parse().ok());
                    continue;
                }
                if name.eq_ignore_ascii_case("transfer-encoding") {
                    continue;
                }
                host.response_headers.extend_from_slice(name.as_bytes());
                host.response_headers.extend_from_slice(b": ");
                host.response_headers.extend_from_slice(&value);
                host.response_headers.extend_from_slice(b"\r\n");
            }
            host.declared_length = declared;
            host.status = 200;
            OUTGOING_RESPONSE
        },
    )?;
    linker.func_wrap(
        HTTP,
        "[method]outgoing-response.set-status-code",
        |mut cx: Cx<'_>, _this: u32, code: u32| -> u32 {
            let Ok(code) = u16::try_from(code) else {
                return 1;
            };
            cx.data_mut().status = code;
            0
        },
    )?;
    linker.func_wrap(
        HTTP,
        "[method]outgoing-response.body",
        |mut cx: Cx<'_>, _this: u32, ret: u32| {
            ok_handle(&mut cx, ret, RESPONSE_BODY)
        },
    )?;
    linker.func_wrap(
        HTTP,
        "[method]outgoing-body.write",
        |mut cx: Cx<'_>, this: u32, ret: u32| {
            if this == RESPONSE_BODY {
                return ok_handle(&mut cx, ret, RESPONSE_BODY_STREAM);
            }
            let table = &mut cx.data_mut().table;
            let buf = match table.get_mut(this) {
                Some(Resource::OutgoingBody(buf)) => Some(Arc::clone(buf)),
                _ => None,
            };
            match buf {
                Some(buf) => {
                    let handle = table.push(Resource::OutputStream(buf));
                    ok_handle(&mut cx, ret, handle)
                }
                None => w8(&mut cx, ret, 1),
            }
        },
    )?;
    linker.func_wrap(
        HTTP,
        "[static]response-outparam.set",
        |mut cx: Cx<'_>,
         _: u32,
         is_err: u32,
         _: u32,
         _: u32,
         _: u64,
         _: u32,
         _: u32,
         _: u32,
         _: u32| {
            let host = cx.data_mut();
            host.responded = true;
            if is_err != 0 {
                host.status = 500;
                host.response_headers.clear();
                host.declared_length = None;
            }
        },
    )?;
    linker.func_wrap(
        STREAMS,
        "[method]output-stream.check-write",
        |mut cx: Cx<'_>, this: u32, ret: u32| {
            let avail: u64 = if this == RESPONSE_BODY_STREAM {
                65_536
            } else if let Some(Resource::OutputStream(state)) =
                cx.data_mut().table.get_mut(this)
            {
                let used = state
                    .inner
                    .lock()
                    .map_or(MAX_OUTBOUND_BODY, |b| b.buf.len());
                u64::try_from(
                    MAX_OUTBOUND_BODY.saturating_sub(used).min(65_536),
                )
                .unwrap_or(0)
            } else {
                0
            };
            w8(&mut cx, ret, 0)?;
            w64(&mut cx, ret + 8, avail)
        },
    )?;
    linker.func_wrap(
        STREAMS,
        "[method]output-stream.write",
        |mut cx: Cx<'_>,
         this: u32,
         ptr: u32,
         len: u32,
         ret: u32|
         -> Result<()> {
            write_output_stream(&mut cx, this, ptr, len, ret)
        },
    )?;
    linker.func_wrap(
        STREAMS,
        "[method]output-stream.flush",
        |mut cx: Cx<'_>, _this: u32, ret: u32| w8(&mut cx, ret, 0),
    )?;
    linker.func_wrap(
        STREAMS,
        "[method]output-stream.blocking-flush",
        |mut cx: Cx<'_>, _this: u32, ret: u32| w8(&mut cx, ret, 0),
    )?;
    linker.func_wrap(
        STREAMS,
        "[method]output-stream.blocking-write-and-flush",
        |mut cx: Cx<'_>,
         this: u32,
         ptr: u32,
         len: u32,
         ret: u32|
         -> Result<()> {
            write_output_stream(&mut cx, this, ptr, len, ret)
        },
    )?;
    linker.func_wrap(
        HTTP,
        "[static]outgoing-body.finish",
        |mut cx: Cx<'_>, body: u32, has: u32, trailers: u32, ret: u32| {
            if body >= TABLE_BASE
                && let Some(Resource::OutgoingBody(state)) =
                    cx.data_mut().table.remove(body)
            {
                state.finish();
            }
            if has != 0 && trailers >= TABLE_BASE {
                cx.data_mut().table.remove(trailers);
            }
            w8(&mut cx, ret, 0)
        },
    )?;

    // Host I/O: timers, outbound HTTP and `poll`.
    linker.func_wrap(
        "wasi:clocks/monotonic-clock@0.2.12",
        "subscribe-duration",
        |mut cx: Cx<'_>, nanos: u64| -> u32 {
            let at = Instant::now() + std::time::Duration::from_nanos(nanos);
            cx.data_mut().table.push(Resource::Timer(at))
        },
    )?;
    linker.func_wrap_async(
        POLL,
        "poll",
        |mut cx: Cx<'_>, (list, len, ret): (u32, u32, u32)| {
            Box::new(async move { poll(&mut cx, list, len, ret).await })
        },
    )?;
    linker.func_wrap(
        HTTP,
        "[constructor]fields",
        |mut cx: Cx<'_>| -> Result<u32> {
            cx.data_mut().table.push_fields(Vec::new())
        },
    )?;
    linker.func_wrap(
        HTTP,
        "[constructor]outgoing-request",
        |mut cx: Cx<'_>, fields: u32| -> u32 {
            let headers = match cx.data_mut().table.remove(fields) {
                Some(Resource::Fields(pairs)) => pairs,
                _ => Vec::new(),
            };
            cx.data_mut().table.push(Resource::OutgoingRequest {
                method: "GET".to_owned(),
                scheme: None,
                authority: None,
                path: None,
                headers,
                body: Arc::new(OutboundBodyState::default()),
                body_taken: false,
            })
        },
    )?;
    linker.func_wrap(
        HTTP,
        "[method]outgoing-request.set-method",
        |mut cx: Cx<'_>,
         this: u32,
         kind: u32,
         ptr: u32,
         len: u32|
         -> Result<u32> {
            let method = match kind {
                0 => "GET".to_owned(),
                1 => "HEAD".to_owned(),
                2 => "POST".to_owned(),
                3 => "PUT".to_owned(),
                4 => "DELETE".to_owned(),
                5 => "CONNECT".to_owned(),
                6 => "OPTIONS".to_owned(),
                7 => "TRACE".to_owned(),
                8 => "PATCH".to_owned(),
                9 => {
                    let custom = string(&mut cx, ptr, len)?;
                    if custom.is_empty()
                        || reqwest::Method::from_bytes(custom.as_bytes())
                            .is_err()
                    {
                        return Ok(1);
                    }
                    custom
                }
                _ => return Ok(1),
            };
            match cx.data_mut().table.get_mut(this) {
                Some(Resource::OutgoingRequest { method: slot, .. }) => {
                    *slot = method;
                    Ok(0)
                }
                _ => Ok(1),
            }
        },
    )?;
    linker.func_wrap(
        HTTP,
        "[method]outgoing-request.headers",
        |mut cx: Cx<'_>, this: u32| -> Result<u32> {
            let pairs = match cx.data_mut().table.get_mut(this) {
                Some(Resource::OutgoingRequest { headers, .. }) => {
                    headers.clone()
                }
                _ => Vec::new(),
            };
            cx.data_mut().table.push_fields(pairs)
        },
    )?;
    linker.func_wrap(
        HTTP,
        "[method]outgoing-request.body",
        |mut cx: Cx<'_>, this: u32, ret: u32| {
            let table = &mut cx.data_mut().table;
            let body = match table.get_mut(this) {
                Some(Resource::OutgoingRequest {
                    body, body_taken, ..
                }) if !*body_taken => {
                    *body_taken = true;
                    Some(Arc::clone(body))
                }
                _ => None,
            };
            match body {
                Some(buf) => {
                    let handle = table.push(Resource::OutgoingBody(buf));
                    ok_handle(&mut cx, ret, handle)
                }
                None => w8(&mut cx, ret, 1),
            }
        },
    )?;
    linker.func_wrap(
        HTTP,
        "[constructor]request-options",
        |mut cx: Cx<'_>| -> u32 {
            cx.data_mut().table.push(Resource::RequestOptions {
                connect_timeout: None,
                first_byte_timeout: None,
                between_bytes_timeout: None,
            })
        },
    )?;
    linker.func_wrap(
        HTTP,
        "[method]request-options.set-connect-timeout",
        |mut cx: Cx<'_>, this: u32, some: u32, _nanos: u64| -> u32 {
            // The shared reqwest client cannot enforce per-request TCP connect
            // timeouts; return WASI `Err(())` (unsupported) when set to `Some`.
            if some != 0 {
                return 1;
            }
            set_request_timeout(&mut cx, this, 0, None)
        },
    )?;
    linker.func_wrap(
        HTTP,
        "[method]request-options.set-first-byte-timeout",
        |mut cx: Cx<'_>, this: u32, some: u32, nanos: u64| -> u32 {
            set_request_timeout(
                &mut cx,
                this,
                1,
                (some != 0).then(|| Duration::from_nanos(nanos)),
            )
        },
    )?;
    linker.func_wrap(
        HTTP,
        "[method]request-options.set-between-bytes-timeout",
        |mut cx: Cx<'_>, this: u32, some: u32, nanos: u64| -> u32 {
            set_request_timeout(
                &mut cx,
                this,
                2,
                (some != 0).then(|| Duration::from_nanos(nanos)),
            )
        },
    )?;
    linker.func_wrap(
        HTTP,
        "[method]outgoing-request.set-scheme",
        |mut cx: Cx<'_>,
         this: u32,
         some: u32,
         kind: u32,
         ptr: u32,
         len: u32|
         -> Result<u32> {
            let value = match (some, kind) {
                (0, _) => None,
                (_, 0) => Some("http".to_owned()),
                (_, 1) => Some("https".to_owned()),
                _ => Some(string(&mut cx, ptr, len)?),
            };
            Ok(set_part(&mut cx, this, |scheme, _, _| *scheme = value))
        },
    )?;
    linker.func_wrap(
        HTTP,
        "[method]outgoing-request.set-authority",
        |mut cx: Cx<'_>,
         this: u32,
         some: u32,
         ptr: u32,
         len: u32|
         -> Result<u32> {
            let value =
                (some != 0).then(|| string(&mut cx, ptr, len)).transpose()?;
            Ok(set_part(&mut cx, this, |_, authority, _| {
                *authority = value;
            }))
        },
    )?;
    linker.func_wrap(
        HTTP,
        "[method]outgoing-request.set-path-with-query",
        |mut cx: Cx<'_>,
         this: u32,
         some: u32,
         ptr: u32,
         len: u32|
         -> Result<u32> {
            let value =
                (some != 0).then(|| string(&mut cx, ptr, len)).transpose()?;
            Ok(set_part(&mut cx, this, |_, _, path| *path = value))
        },
    )?;
    linker.func_wrap(
        "wasi:http/outgoing-handler@0.2.12",
        "handle",
        |mut cx: Cx<'_>,
         request: u32,
         has_options: u32,
         options: u32,
         ret: u32| {
            let (connect_timeout, first_byte_timeout, between_bytes_timeout) =
                if has_options != 0 {
                    match cx.data_mut().table.remove(options) {
                        Some(Resource::RequestOptions {
                            connect_timeout,
                            first_byte_timeout,
                            between_bytes_timeout,
                        }) => (
                            connect_timeout,
                            first_byte_timeout,
                            between_bytes_timeout,
                        ),
                        _ => (None, None, None),
                    }
                } else {
                    (None, None, None)
                };
            let spec = match cx.data_mut().table.remove(request) {
                Some(Resource::OutgoingRequest {
                    method,
                    scheme,
                    authority: Some(authority),
                    path,
                    headers,
                    body,
                    body_taken,
                }) => {
                    if !body_taken {
                        body.finish();
                    }
                    Some(OutboundSpec {
                        method,
                        url: format!(
                            "{}://{authority}{}",
                            scheme.as_deref().unwrap_or("https"),
                            path.as_deref().unwrap_or("/")
                        ),
                        headers,
                        body,
                        connect_timeout,
                        first_byte_timeout,
                        between_bytes_timeout,
                    })
                }
                _ => None,
            };
            let Some(spec) = spec else {
                w8(&mut cx, ret, 1)?;
                return error_at(&mut cx, ret + 8, ERROR_URI_INVALID);
            };
            let pending = spawn_request(&mut cx, spec);
            let handle = cx.data_mut().table.push(Resource::Future {
                pending,
                taken: false,
            });
            w8(&mut cx, ret, 0)?;
            w32(&mut cx, ret + 8, handle)
        },
    )?;
    linker.func_wrap(
        HTTP,
        "[method]future-incoming-response.subscribe",
        |mut cx: Cx<'_>, this: u32| -> u32 {
            let table = &mut cx.data_mut().table;
            match table.get_mut(this) {
                Some(Resource::Future { pending, .. }) => {
                    let pending = Arc::clone(pending);
                    table.push(Resource::FutureReady(pending))
                }
                _ => table.push(Resource::AlwaysReady),
            }
        },
    )?;
    linker.func_wrap(
        HTTP,
        "[method]future-incoming-response.get",
        |mut cx: Cx<'_>, this: u32, ret: u32| {
            let outcome = match cx.data_mut().table.get_mut(this) {
                Some(Resource::Future { pending, taken }) => {
                    if *taken {
                        Some(None)
                    } else {
                        let outcome = pending
                            .outcome
                            .lock()
                            .ok()
                            .and_then(|mut slot| slot.take());
                        *taken = outcome.is_some();
                        outcome.map(Some)
                    }
                }
                _ => Some(None),
            };
            match outcome {
                None => w8(&mut cx, ret, 0),
                Some(None) => {
                    w8(&mut cx, ret, 1)?;
                    w8(&mut cx, ret + 8, 1)
                }
                Some(Some(result)) => {
                    w8(&mut cx, ret, 1)?;
                    w8(&mut cx, ret + 8, 0)?;
                    match result {
                        Ok((status, headers, body)) => {
                            let handle = cx.data_mut().table.push(
                                Resource::IncomingResponse {
                                    status,
                                    headers,
                                    body: Some(body),
                                },
                            );
                            w8(&mut cx, ret + 16, 0)?;
                            w32(&mut cx, ret + 24, handle)
                        }
                        Err(code) => {
                            w8(&mut cx, ret + 16, 1)?;
                            error_at(&mut cx, ret + 24, code)
                        }
                    }
                }
            }
        },
    )?;
    linker.func_wrap(
        HTTP,
        "[method]incoming-response.status",
        |mut cx: Cx<'_>, this: u32| -> u32 {
            match cx.data_mut().table.get_mut(this) {
                Some(Resource::IncomingResponse { status, .. }) => {
                    u32::from(*status)
                }
                _ => 0,
            }
        },
    )?;
    linker.func_wrap(
        HTTP,
        "[method]incoming-response.headers",
        |mut cx: Cx<'_>, this: u32| -> Result<u32> {
            let pairs = match cx.data_mut().table.get_mut(this) {
                Some(Resource::IncomingResponse { headers, .. }) => {
                    headers.clone()
                }
                _ => Vec::new(),
            };
            cx.data_mut().table.push_fields(pairs)
        },
    )?;
    linker.func_wrap(
        HTTP,
        "[method]incoming-response.consume",
        |mut cx: Cx<'_>, this: u32, ret: u32| {
            let table = &mut cx.data_mut().table;
            let body = match table.get_mut(this) {
                Some(Resource::IncomingResponse { body, .. }) => body.take(),
                _ => None,
            };
            match body {
                Some(body) => {
                    let handle = table.push(Resource::IncomingBody(Some(body)));
                    ok_handle(&mut cx, ret, handle)
                }
                None => w8(&mut cx, ret, 1),
            }
        },
    )?;

    // Resource drops. Fixed per-request handles are not in the table, so
    // dropping them is a no-op.
    for (module, name) in [
        (HTTP, "[resource-drop]fields"),
        (HTTP, "[resource-drop]incoming-body"),
        (HTTP, "[resource-drop]incoming-request"),
        (HTTP, "[resource-drop]incoming-response"),
        (HTTP, "[resource-drop]future-incoming-response"),
        (HTTP, "[resource-drop]outgoing-body"),
        (HTTP, "[resource-drop]outgoing-request"),
        (HTTP, "[resource-drop]outgoing-response"),
        (HTTP, "[resource-drop]request-options"),
        (HTTP, "[resource-drop]response-outparam"),
        (STREAMS, "[resource-drop]input-stream"),
        (STREAMS, "[resource-drop]output-stream"),
        (STREAMS_0, "[resource-drop]output-stream"),
        (POLL, "[resource-drop]pollable"),
        ("wasi:io/error@0.2.12", "[resource-drop]error"),
    ] {
        linker.func_wrap(module, name, |mut cx: Cx<'_>, handle: u32| {
            if let Some(Resource::OutgoingBody(state)) =
                cx.data_mut().table.remove(handle)
            {
                state.abort_if_unfinished();
            }
        })?;
    }

    // Runtime support used by the Rust standard library.
    linker.func_wrap(
        "wasi:random/insecure-seed@0.2.12",
        "insecure-seed",
        |mut cx: Cx<'_>, ret: u32| {
            let (lo, hi) = cx.data_mut().rng_mut()?.next_u128_pair()?;
            w64(&mut cx, ret, lo)?;
            w64(&mut cx, ret + 8, hi)
        },
    )?;
    for module in ["wasi:cli/environment@0.2.0", "wasi:cli/environment@0.2.12"]
    {
        linker.func_wrap_async(
            module,
            "get-environment",
            |mut cx: Cx<'_>, (ret,): (u32,)| {
                Box::new(async move { write_environment(&mut cx, ret).await })
            },
        )?;
    }
    // Backed by a lazily OS-seeded per-instance ChaCha20 CSPRNG so guests
    // generating session IDs, CSRF tokens, nonces, or IVs pay zero per-call
    // `getrandom(2)` syscalls and fill directly into cached Wasm memory.
    linker.func_wrap(
        "wasi:random/random@0.2.12",
        "get-random-u64",
        |mut cx: Cx<'_>| -> Result<u64> { cx.data_mut().rng_mut()?.next_u64() },
    )?;
    linker.func_wrap_async(
        "wasi:random/random@0.2.12",
        "get-random-bytes",
        |mut cx: Cx<'_>, (len, ret): (u64, u32)| {
            Box::new(async move { fill_random_bytes(&mut cx, len, ret).await })
        },
    )?;
    linker.func_wrap(
        "wasi:random/insecure@0.2.12",
        "get-insecure-random-u64",
        |mut cx: Cx<'_>| -> Result<u64> { cx.data_mut().rng_mut()?.next_u64() },
    )?;
    linker.func_wrap_async(
        "wasi:random/insecure@0.2.12",
        "get-insecure-random-bytes",
        |mut cx: Cx<'_>, (len, ret): (u64, u32)| {
            Box::new(async move { fill_random_bytes(&mut cx, len, ret).await })
        },
    )?;
    // No preopened directories: a guest `std::fs` call (such as Leptos'
    // `HydrationScripts` looking for a split manifest) fails with ENOENT
    // instead of trapping.
    linker.func_wrap(
        "wasi:filesystem/preopens@0.2.0",
        "get-directories",
        |mut cx: Cx<'_>, ret: u32| {
            w32(&mut cx, ret, 4)?;
            w32(&mut cx, ret + 4, 0)
        },
    )?;
    let started = std::time::Instant::now();
    linker.func_wrap(
        "wasi:clocks/monotonic-clock@0.2.0",
        "now",
        move |_: Cx<'_>| -> u64 {
            u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX)
        },
    )?;
    linker.func_wrap(
        "wasi:clocks/wall-clock@0.2.0",
        "now",
        |mut cx: Cx<'_>, ret: u32| {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default();
            w64(&mut cx, ret, now.as_secs())?;
            w32(&mut cx, ret + 8, now.subsec_nanos())
        },
    )?;
    linker.func_wrap(
        "wasi:cli/stderr@0.2.0",
        "get-stderr",
        |_: Cx<'_>| -> u32 { STDERR },
    )?;
    linker.func_wrap(
        STREAMS_0,
        "[method]output-stream.check-write",
        |mut cx: Cx<'_>, _this: u32, ret: u32| {
            w8(&mut cx, ret, 0)?;
            w64(&mut cx, ret + 8, 65536)
        },
    )?;
    linker.func_wrap(
        STREAMS_0,
        "[method]output-stream.write",
        |mut cx: Cx<'_>,
         _this: u32,
         ptr: u32,
         len: u32,
         ret: u32|
         -> Result<()> {
            let _ = std::io::stderr().write_all(slice(&mut cx, ptr, len)?);
            w8(&mut cx, ret, 0)
        },
    )?;
    linker.func_wrap(
        STREAMS_0,
        "[method]output-stream.blocking-flush",
        |mut cx: Cx<'_>, _this: u32, ret: u32| w8(&mut cx, ret, 0),
    )?;
    crate::crypto::add_to_linker(linker)?;
    Ok(())
}

async fn write_environment(cx: &mut Cx<'_>, ret: u32) -> Result<()> {
    let env = Arc::clone(&cx.data().env);
    if env.is_empty() {
        w32(cx, ret, 4)?;
        return w32(cx, ret + 4, 0);
    }
    let count = guest_len(env.len())?;
    let list_bytes = count
        .checked_mul(16)
        .ok_or_else(|| wasmtime::format_err!("environment list too large"))?;
    let list = alloc(cx, 4, list_bytes).await?;
    for (index, (key, value)) in env.iter().enumerate() {
        let key_at = put(cx, key.as_bytes()).await?;
        let val_at = put(cx, value.as_bytes()).await?;
        let entry = list + guest_len(index)? * 16;
        w32(cx, entry, key_at)?;
        w32(cx, entry + 4, guest_len(key.len())?)?;
        w32(cx, entry + 8, val_at)?;
        w32(cx, entry + 12, guest_len(value.len())?)?;
    }
    w32(cx, ret, list)?;
    w32(cx, ret + 4, count)
}

async fn fill_random_bytes(cx: &mut Cx<'_>, len: u64, ret: u32) -> Result<()> {
    if len > MAX_RANDOM_BYTES {
        wasmtime::bail!(
            "get-random-bytes length {len} exceeds maximum {MAX_RANDOM_BYTES}"
        );
    }
    let byte_len = u32::try_from(len).map_err(|_| {
        wasmtime::format_err!("get-random-bytes length {len} exceeds u32")
    })?;
    let at = alloc(cx, 1, byte_len).await?;
    if byte_len > 0 {
        let memory = cx
            .data()
            .memory
            .ok_or_else(|| wasmtime::format_err!("memory export"))?;
        let start = addr(at);
        let end = start
            .checked_add(addr(byte_len))
            .ok_or_else(|| wasmtime::format_err!("guest pointer overflow"))?;
        let (mem, host) = memory.data_and_store_mut(&mut *cx);
        let dest = mem.get_mut(start..end).ok_or_else(|| {
            wasmtime::format_err!("guest pointer out of bounds")
        })?;
        host.rng_mut()?.fill_bytes(dest)?;
    }
    w32(cx, ret, at)?;
    w32(cx, ret + 4, byte_len)
}

fn set_part(
    cx: &mut Cx<'_>,
    this: u32,
    change: impl FnOnce(
        &mut Option<String>,
        &mut Option<String>,
        &mut Option<String>,
    ),
) -> u32 {
    match cx.data_mut().table.get_mut(this) {
        Some(Resource::OutgoingRequest {
            scheme,
            authority,
            path,
            ..
        }) => {
            change(scheme, authority, path);
            0
        }
        _ => 1,
    }
}

fn set_request_timeout(
    cx: &mut Cx<'_>,
    this: u32,
    field: u8,
    duration: Option<Duration>,
) -> u32 {
    match cx.data_mut().table.get_mut(this) {
        Some(Resource::RequestOptions {
            connect_timeout,
            first_byte_timeout,
            between_bytes_timeout,
        }) => {
            match field {
                0 => *connect_timeout = duration,
                1 => *first_byte_timeout = duration,
                _ => *between_bytes_timeout = duration,
            }
            0
        }
        _ => 1,
    }
}

fn write_output_stream(
    cx: &mut Cx<'_>,
    this: u32,
    ptr: u32,
    len: u32,
    ret: u32,
) -> Result<()> {
    if this == RESPONSE_BODY_STREAM {
        let memory = cx.data().memory.expect("memory export");
        let (mem, host) = memory.data_and_store_mut(&mut *cx);
        let bytes =
            mem.get(addr(ptr)..addr(ptr) + addr(len)).ok_or_else(|| {
                wasmtime::format_err!("guest pointer out of bounds")
            })?;
        host.response_body.extend_from_slice(bytes);
        return w8(cx, ret, 0);
    }
    let bytes = slice(cx, ptr, len)?.to_vec();
    let ok = match cx.data_mut().table.get_mut(this) {
        Some(Resource::OutputStream(state)) => {
            state.inner.lock().is_ok_and(|mut b| {
                if b.finished
                    || b.buf.len().saturating_add(bytes.len())
                        > MAX_OUTBOUND_BODY
                {
                    false
                } else {
                    b.buf.extend_from_slice(&bytes);
                    true
                }
            })
        }
        _ => false,
    };
    if ok {
        w8(cx, ret, 0)
    } else {
        w8(cx, ret, 1)?;
        w8(cx, ret + 4, 1) // closed / stream-error
    }
}

fn is_valid_header_name(name: &str) -> bool {
    !name.is_empty()
        && reqwest::header::HeaderName::from_bytes(name.as_bytes()).is_ok()
}

fn parse_raw_headers(raw: &[u8]) -> HeaderPairs {
    raw.split(|byte| *byte == b'\n')
        .filter_map(|line| {
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            let colon = line.iter().position(|byte| *byte == b':')?;
            let name = String::from_utf8_lossy(&line[..colon]).into_owned();
            let value = &line[colon + 1..];
            let start = value
                .iter()
                .position(|byte| *byte != b' ')
                .unwrap_or(value.len());
            Some((name, value[start..].to_vec()))
        })
        .collect()
}

fn collect_header_values(raw: &[u8], target_name: &[u8]) -> Vec<Vec<u8>> {
    raw.split(|byte| *byte == b'\n')
        .filter_map(|line| {
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            let colon = line.iter().position(|byte| *byte == b':')?;
            if !line[..colon].eq_ignore_ascii_case(target_name) {
                return None;
            }
            let value = &line[colon + 1..];
            let start = value
                .iter()
                .position(|byte| *byte != b' ')
                .unwrap_or(value.len());
            Some(value[start..].to_vec())
        })
        .collect()
}

async fn entries_from_pairs(
    cx: &mut Cx<'_>,
    pairs: &[(String, Vec<u8>)],
    ret: u32,
) -> Result<()> {
    let count = guest_len(pairs.len())?;
    let list = alloc(cx, 4, count * 16).await?;
    for (index, (name, value)) in pairs.iter().enumerate() {
        let lower = name.to_ascii_lowercase();
        let name_at = put(cx, lower.as_bytes()).await?;
        let value_at = put(cx, value).await?;
        let entry = list + guest_len(index)? * 16;
        w32(cx, entry, name_at)?;
        w32(cx, entry + 4, guest_len(lower.len())?)?;
        w32(cx, entry + 8, value_at)?;
        w32(cx, entry + 12, guest_len(value.len())?)?;
    }
    w32(cx, ret, list)?;
    w32(cx, ret + 4, count)
}

async fn write_byte_list(
    cx: &mut Cx<'_>,
    values: &[Vec<u8>],
    ret: u32,
) -> Result<()> {
    let count = guest_len(values.len())?;
    let list = alloc(cx, 4, count * 8).await?;
    for (index, value) in values.iter().enumerate() {
        let value_at = put(cx, value).await?;
        let entry = list + guest_len(index)? * 8;
        w32(cx, entry, value_at)?;
        w32(cx, entry + 4, guest_len(value.len())?)?;
    }
    w32(cx, ret, list)?;
    w32(cx, ret + 4, count)
}

fn has_header(headers: &[u8], name: &[u8]) -> bool {
    headers.split(|byte| *byte == b'\n').any(|line| {
        line.iter()
            .position(|byte| *byte == b':')
            .is_some_and(|colon| line[..colon].eq_ignore_ascii_case(name))
    })
}

async fn entries(cx: &mut Cx<'_>, headers: &[u8], ret: u32) -> Result<()> {
    let lines: Vec<(&[u8], &[u8])> = headers
        .split(|byte| *byte == b'\n')
        .filter_map(|line| {
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            let colon = line.iter().position(|byte| *byte == b':')?;
            let value = &line[colon + 1..];
            let start = value
                .iter()
                .position(|byte| *byte != b' ')
                .unwrap_or(value.len());
            Some((&line[..colon], &value[start..]))
        })
        .collect();
    let list = alloc(cx, 4, guest_len(lines.len())? * 16).await?;
    for (index, (name, value)) in lines.iter().enumerate() {
        let name_at = put(cx, &name.to_ascii_lowercase()).await?;
        let value_at = put(cx, value).await?;
        let entry = list + guest_len(index)? * 16;
        w32(cx, entry, name_at)?;
        w32(cx, entry + 4, guest_len(name.len())?)?;
        w32(cx, entry + 8, value_at)?;
        w32(cx, entry + 12, guest_len(value.len())?)?;
    }
    w32(cx, ret, list)?;
    w32(cx, ret + 4, guest_len(lines.len())?)?;
    Ok(())
}

async fn poll(cx: &mut Cx<'_>, list: u32, len: u32, ret: u32) -> Result<()> {
    let handles: Vec<u32> = (0..len)
        .map(|index| r32(cx, list + index * 4))
        .collect::<Result<_>>()?;
    flush_streamed(cx).await?;
    let notify = Arc::clone(&cx.data().notify);
    loop {
        let notified = notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let now = Instant::now();
        let mut deadline: Option<Instant> = None;
        let mut waiting_on_body = false;
        let mut ready = Vec::new();
        for (index, handle) in (0u32..).zip(&handles) {
            let is_ready = match cx.data_mut().table.get_mut(*handle) {
                Some(Resource::Timer(at)) => {
                    let at = *at;
                    deadline =
                        Some(deadline.map_or(at, |current| current.min(at)));
                    at <= now
                }
                Some(Resource::FutureReady(pending)) => pending.is_done(),
                Some(Resource::RequestBodyReady) => {
                    let ready_now = cx
                        .data_mut()
                        .body_stream
                        .as_mut()
                        .is_none_or(RequestBodyStream::is_ready);
                    if !ready_now {
                        waiting_on_body = true;
                    }
                    ready_now
                }
                _ => true,
            };
            if is_ready {
                ready.push(index);
            }
        }
        if !ready.is_empty() {
            let count = guest_len(ready.len())?;
            let at = alloc(cx, 4, count * 4).await?;
            for (offset, index) in (0u32..).zip(&ready) {
                w32(cx, at + offset * 4, *index)?;
            }
            w32(cx, ret, at)?;
            w32(cx, ret + 4, count)?;
            return Ok(());
        }
        let tracker = waiting_on_body
            .then(|| cx.data().body_wait.clone())
            .flatten();
        {
            let _guard = tracker.as_deref().map(BodyWaitTracker::enter);
            match deadline {
                Some(deadline) => {
                    tokio::select! {
                        () = tokio::time::sleep_until(deadline) => {}
                        () = notified => {}
                    }
                }
                None => notified.await,
            }
        }
        if let Some(ticks) = tracker
            .as_deref()
            .and_then(BodyWaitTracker::remaining_epoch_ticks)
        {
            cx.as_context_mut().set_epoch_deadline(ticks);
        }
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    #[tokio::test]
    async fn outbound_http_sends_post_headers_body_and_preserves_response_headers()
     {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut req_buf = vec![0_u8; 4096];
            let n = socket.read(&mut req_buf).await.expect("read req");
            let req = String::from_utf8_lossy(&req_buf[..n]).into_owned();
            assert!(
                req.starts_with("POST /v1/query HTTP/1.1\r\n"),
                "req: {req}"
            );
            assert!(
                req.to_ascii_lowercase().contains("x-api-token: tok-99\r\n"),
                "missing custom header: {req}"
            );
            assert!(req.ends_with("{\"sql\":\"SELECT 1\"}"), "req: {req}");
            let reply = concat!(
                "HTTP/1.1 201 Created\r\n",
                "content-type: application/json\r\n",
                "x-upstream-id: srv-7\r\n",
                "content-length: 13\r\n",
                "\r\n",
                "{\"rows\":[1]}"
            );
            // Length of `{"rows":[1]}` is 12; match exact content-length.
            let reply =
                reply.replace("content-length: 13", "content-length: 12");
            socket.write_all(reply.as_bytes()).await.expect("write");
        });

        let client = reqwest::Client::new();
        let spec = OutboundSpec {
            method: "POST".to_owned(),
            url: format!("http://{addr}/v1/query"),
            headers: vec![
                ("x-api-token".to_owned(), b"tok-99".to_vec()),
                ("content-type".to_owned(), b"application/json".to_vec()),
            ],
            body: OutboundBodyState::from_bytes(
                br#"{"sql":"SELECT 1"}"#.to_vec(),
            ),
            connect_timeout: None,
            first_byte_timeout: Some(Duration::from_secs(5)),
            between_bytes_timeout: Some(Duration::from_secs(5)),
        };
        let (status, headers, body) = execute_outbound(&client, spec)
            .await
            .expect("outbound POST should succeed");
        server.await.expect("server join");
        assert_eq!(status, 201);
        assert_eq!(body.as_ref(), br#"{"rows":[1]}"#);
        assert!(
            headers
                .iter()
                .any(|(k, v)| k.eq_ignore_ascii_case("x-upstream-id")
                    && v == b"srv-7"),
            "missing response header: {headers:?}"
        );
    }

    #[tokio::test]
    async fn outbound_http_enforces_request_timeout() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let _server = tokio::spawn(async move {
            if let Ok((_socket, _)) = listener.accept().await {
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        });

        let client = reqwest::Client::new();
        let spec = OutboundSpec {
            method: "GET".to_owned(),
            url: format!("http://{addr}/slow"),
            headers: Vec::new(),
            body: OutboundBodyState::from_bytes(Vec::new()),
            connect_timeout: None,
            first_byte_timeout: Some(Duration::from_millis(80)),
            between_bytes_timeout: None,
        };
        let err = execute_outbound(&client, spec)
            .await
            .expect_err("slow upstream must time out");
        assert_eq!(err, ERROR_CONNECTION_TIMEOUT);
    }

    #[tokio::test]
    async fn outbound_http_waits_for_body_finish_and_honors_between_bytes_timeout()
     {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut req_buf = vec![0_u8; 4096];
            let n = socket.read(&mut req_buf).await.expect("read req");
            let req = String::from_utf8_lossy(&req_buf[..n]).into_owned();
            assert!(req.ends_with("late-payload"), "req: {req}");
            // Send headers immediately, then two chunks 80ms apart (> first_byte_timeout=120ms total).
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n5\r\nhello\r\n",
                )
                .await
                .expect("head");
            tokio::time::sleep(Duration::from_millis(80)).await;
            socket.write_all(b"6\r\n world\r\n").await.expect("chunk2");
            tokio::time::sleep(Duration::from_millis(80)).await;
            socket.write_all(b"0\r\n\r\n").await.expect("end");
        });

        let body_state = Arc::new(OutboundBodyState::default());
        let writer_state = Arc::clone(&body_state);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            if let Ok(mut inner) = writer_state.inner.lock() {
                inner.buf.extend_from_slice(b"late-payload");
            }
            writer_state.finish();
        });

        let client = reqwest::Client::new();
        let spec = OutboundSpec {
            method: "POST".to_owned(),
            url: format!("http://{addr}/stream"),
            headers: Vec::new(),
            body: body_state,
            connect_timeout: None,
            first_byte_timeout: Some(Duration::from_millis(120)),
            between_bytes_timeout: Some(Duration::from_millis(300)),
        };
        let (status, _, body) = execute_outbound(&client, spec).await.expect(
            "timely chunked stream must succeed past first_byte_timeout",
        );
        server.await.expect("server join");
        assert_eq!(status, 200);
        assert_eq!(body.as_ref(), b"hello world");
    }

    #[tokio::test]
    async fn outbound_http_applies_first_byte_timeout_through_first_chunk() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let _server = tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut req_buf = vec![0_u8; 1024];
                let _ = socket.read(&mut req_buf).await;
                // Send headers immediately, then stall > first_byte_timeout before first body byte.
                let _ = socket
                    .write_all(
                        b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n",
                    )
                    .await;
                tokio::time::sleep(Duration::from_millis(400)).await;
                let _ = socket.write_all(b"2\r\nok\r\n0\r\n\r\n").await;
            }
        });

        let client = reqwest::Client::new();
        let spec = OutboundSpec {
            method: "GET".to_owned(),
            url: format!("http://{addr}/slow-first-byte"),
            headers: Vec::new(),
            body: OutboundBodyState::from_bytes(Vec::new()),
            connect_timeout: None,
            first_byte_timeout: Some(Duration::from_millis(80)),
            between_bytes_timeout: Some(Duration::from_secs(5)),
        };
        let err = execute_outbound(&client, spec)
            .await
            .expect_err("slow first body chunk must hit first_byte_timeout");
        assert_eq!(err, ERROR_CONNECTION_TIMEOUT);
    }

    #[test]
    fn table_enforces_aggregate_fields_heap_limit() {
        let mut table = Table::default();
        let big_pair = vec![("x-pad".to_owned(), vec![b'a'; 60 * 1024])];
        let mut handles = Vec::new();
        for _ in 0..4 {
            handles.push(
                table
                    .push_fields(big_pair.clone())
                    .expect("within 256 KiB cap"),
            );
        }
        assert!(
            table.push_fields(big_pair.clone()).is_err(),
            "5th 60 KiB clone must exceed 256 KiB instance limit"
        );
        // Dropping one frees capacity.
        let _ = table.remove(handles.pop().expect("handle"));
        assert!(table.push_fields(big_pair).is_ok());
    }
}
