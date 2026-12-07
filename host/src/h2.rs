//! HTTP/2 over TLS connection driver (`h2` crate, RFC 9113).
//!
//! Only used when TLS is configured AND the peer negotiates ALPN `h2`.
//! Cleartext HTTP/1.1 and TLS HTTP/1.1 connections never enter this module.

use std::cell::Cell;
use std::future::poll_fn;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use h2::server::{self, SendResponse};
use h2::{Reason, RecvStream, SendStream};
use http::header::{HeaderName, HeaderValue};
use http::{Response, StatusCode};
use tokio::net::TcpStream;
use tokio::sync::{Notify, mpsc};
use tokio_rustls::server::TlsStream;

use crate::imports::{self, RequestBodyStream, StreamBodyError};
use crate::stream_body::STREAM_CHANNEL_CAPACITY;
use crate::tls::ConnWriter;
use crate::{MAX_HEAD, Pool, Request, StreamContext};

const MAX_CONCURRENT_STREAMS: u32 = 128;
const INITIAL_STREAM_WINDOW: u32 = 1 << 20;
const INITIAL_CONNECTION_WINDOW: u32 = 2 << 20;
const MAX_SEND_BUFFER_SIZE: usize = 256 * 1024;
const GRACEFUL_CLOSE_CAP: Duration = Duration::from_secs(5);

enum H2State {
    Pending(SendResponse<Bytes>),
    Streaming(SendStream<Bytes>),
    Done,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum BodyMode {
    WithBody,
    HeadOnly,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum StreamEnd {
    More,
    Final,
}

/// Per-stream HTTP/2 response sink lent into `wasmtime::Store<Host>` via
/// [`ConnWriter::H2`].
pub(crate) struct H2Responder {
    state: H2State,
    write_timeout: Duration,
    body_mode: BodyMode,
}

impl H2Responder {
    pub(crate) fn new(
        respond: SendResponse<Bytes>,
        write_timeout: Duration,
        body_mode: BodyMode,
    ) -> Self {
        Self {
            state: H2State::Pending(respond),
            write_timeout,
            body_mode,
        }
    }

    /// Sends a buffered guest response directly as an HTTP/2 response without
    /// formatting or re-parsing an intermediate HTTP/1.1 message.
    pub(crate) async fn send_buffered(
        &mut self,
        status: u16,
        headers_raw: &[u8],
        declared_length: Option<u64>,
        body: Bytes,
    ) -> std::io::Result<()> {
        let H2State::Pending(mut respond) =
            std::mem::replace(&mut self.state, H2State::Done)
        else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "h2 response already sent",
            ));
        };
        let extra_len = if self.body_mode == BodyMode::HeadOnly {
            declared_length
        } else {
            u64::try_from(body.len()).ok()
        };
        let response = build_response(status, headers_raw, extra_len)?;
        let end_of_stream =
            self.body_mode == BodyMode::HeadOnly || body.is_empty();
        let mut stream = respond
            .send_response(response, end_of_stream)
            .map_err(h2_to_io)?;
        if !end_of_stream {
            send_bytes_with_backpressure(
                &mut stream,
                body,
                StreamEnd::Final,
                self.write_timeout,
            )
            .await?;
        }
        Ok(())
    }

    /// Parses a complete HTTP/1.1 message buffer (produced by static mode,
    /// static assets, `simple()`, or mailbox `direct_reply`) and sends it as
    /// an HTTP/2 response with flow-control backpressure.
    pub(crate) async fn send_http1(
        &mut self,
        raw: &[u8],
    ) -> std::io::Result<()> {
        let H2State::Pending(mut respond) =
            std::mem::replace(&mut self.state, H2State::Done)
        else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "h2 response already sent",
            ));
        };
        let (status, headers_raw, body) = parse_http1_response(raw)?;
        let response = build_response(status, headers_raw, None)?;
        let end_of_stream =
            self.body_mode == BodyMode::HeadOnly || body.is_empty();
        let mut stream = respond
            .send_response(response, end_of_stream)
            .map_err(h2_to_io)?;
        if !end_of_stream {
            send_bytes_with_backpressure(
                &mut stream,
                Bytes::copy_from_slice(body),
                StreamEnd::Final,
                self.write_timeout,
            )
            .await?;
        }
        Ok(())
    }

    /// Sends the HTTP/2 response headers for a streaming response (no
    /// `transfer-encoding: chunked`).
    pub(crate) fn send_head(
        &mut self,
        status: u16,
        headers_raw: &[u8],
        declared_length: Option<u64>,
    ) -> std::io::Result<()> {
        let H2State::Pending(mut respond) =
            std::mem::replace(&mut self.state, H2State::Done)
        else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "h2 head already sent",
            ));
        };
        let is_head = self.body_mode == BodyMode::HeadOnly;
        let content_length = is_head.then_some(declared_length).flatten();
        let response = build_response(status, headers_raw, content_length)?;
        let stream =
            respond.send_response(response, is_head).map_err(h2_to_io)?;
        if !is_head {
            self.state = H2State::Streaming(stream);
        }
        Ok(())
    }

    /// Sends one streaming data frame (or finishes the stream when `end` is
    /// [`StreamEnd::Final`]) with HTTP/2 flow-control backpressure.
    pub(crate) async fn send_chunk(
        &mut self,
        data: &[u8],
        end: StreamEnd,
    ) -> std::io::Result<()> {
        if self.body_mode == BodyMode::HeadOnly {
            self.state = H2State::Done;
            return Ok(());
        }
        let H2State::Streaming(ref mut stream) = self.state else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "h2 stream not open",
            ));
        };
        let result = send_bytes_with_backpressure(
            stream,
            Bytes::copy_from_slice(data),
            end,
            self.write_timeout,
        )
        .await;
        if end == StreamEnd::Final || result.is_err() {
            self.state = H2State::Done;
        }
        result
    }

    /// Resets the HTTP/2 stream (used when a streaming guest fails mid-body).
    pub(crate) fn reset(&mut self, reason: Reason) {
        match std::mem::replace(&mut self.state, H2State::Done) {
            H2State::Pending(mut respond) => respond.send_reset(reason),
            H2State::Streaming(mut stream) => stream.send_reset(reason),
            H2State::Done => {}
        }
    }
}

fn h2_to_io(error: h2::Error) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::BrokenPipe, error)
}

pub(crate) fn parse_http1_response(
    raw: &[u8],
) -> std::io::Result<(u16, &[u8], &[u8])> {
    let head_end =
        raw.windows(4)
            .position(|w| w == b"\r\n\r\n")
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "missing HTTP/1.1 header terminator",
                )
            })?;
    let head = &raw[..head_end];
    let body = &raw[head_end + 4..];
    let first_eol = head
        .windows(2)
        .position(|w| w == b"\r\n")
        .unwrap_or(head.len());
    let status_line = &head[..first_eol];
    let status = parse_status_code(status_line).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "invalid HTTP/1.1 status line",
        )
    })?;
    let headers_raw = if first_eol + 2 <= head.len() {
        &head[first_eol + 2..]
    } else {
        &[]
    };
    Ok((status, headers_raw, body))
}

pub(crate) fn parse_status_code(line: &[u8]) -> Option<u16> {
    let sp = line.iter().position(|b| *b == b' ')?;
    let rest = line.get(sp + 1..)?;
    if rest.len() < 3 {
        return None;
    }
    std::str::from_utf8(&rest[..3]).ok()?.parse().ok()
}

/// Returns true for HTTP/1.1 connection-specific headers that RFC 9113 §8.2.2
/// forbids in HTTP/2 responses.
fn is_h2_forbidden_response_header(name: &[u8], value: &[u8]) -> bool {
    name.eq_ignore_ascii_case(b"connection")
        || name.eq_ignore_ascii_case(b"keep-alive")
        || name.eq_ignore_ascii_case(b"proxy-connection")
        || name.eq_ignore_ascii_case(b"transfer-encoding")
        || name.eq_ignore_ascii_case(b"upgrade")
        || (name.eq_ignore_ascii_case(b"te")
            && !value.eq_ignore_ascii_case(b"trailers"))
}

pub(crate) fn build_response(
    status: u16,
    headers_raw: &[u8],
    extra_content_length: Option<u64>,
) -> std::io::Result<Response<()>> {
    let status_code = StatusCode::from_u16(status).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "invalid HTTP status code",
        )
    })?;
    let mut builder = Response::builder().status(status_code);
    if let Some(headers) = builder.headers_mut() {
        let mut has_content_length = false;
        for line in headers_raw.split(|b| *b == b'\n') {
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            if line.is_empty() {
                continue;
            }
            let Some(colon) = line.iter().position(|b| *b == b':') else {
                continue;
            };
            let name_bytes = trim_ascii_ows(&line[..colon]);
            let val_bytes = trim_ascii_ows(&line[colon + 1..]);
            if is_h2_forbidden_response_header(name_bytes, val_bytes) {
                continue;
            }
            if name_bytes.eq_ignore_ascii_case(b"content-length") {
                has_content_length = true;
            }
            let Ok(name) = HeaderName::from_bytes(name_bytes) else {
                continue;
            };
            let Ok(value) = HeaderValue::from_bytes(val_bytes) else {
                continue;
            };
            headers.append(name, value);
        }
        if !has_content_length
            && let Some(len) = extra_content_length
            && let Ok(value) = HeaderValue::from_str(&len.to_string())
        {
            headers.insert(http::header::CONTENT_LENGTH, value);
        }
    }
    builder.body(()).map_err(|error| {
        std::io::Error::new(std::io::ErrorKind::InvalidData, error)
    })
}

fn trim_ascii_ows(mut bytes: &[u8]) -> &[u8] {
    while let Some(&first) = bytes.first() {
        if first == b' ' || first == b'\t' {
            bytes = &bytes[1..];
        } else {
            break;
        }
    }
    while let Some(&last) = bytes.last() {
        if last == b' ' || last == b'\t' {
            bytes = &bytes[..bytes.len() - 1];
        } else {
            break;
        }
    }
    bytes
}

async fn send_bytes_with_backpressure(
    stream: &mut SendStream<Bytes>,
    mut remaining: Bytes,
    end: StreamEnd,
    timeout: Duration,
) -> std::io::Result<()> {
    let end_of_stream = end == StreamEnd::Final;
    if remaining.is_empty() {
        if end_of_stream {
            stream.send_data(Bytes::new(), true).map_err(h2_to_io)?;
        }
        return Ok(());
    }
    while !remaining.is_empty() {
        stream.reserve_capacity(remaining.len());
        let mut cap = stream.capacity();
        if cap == 0 {
            let waited = tokio::time::timeout(
                timeout,
                poll_fn(|cx| stream.poll_capacity(cx)),
            )
            .await
            .map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "h2 flow-control window timed out",
                )
            })?;
            let Some(waited) = waited else {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "h2 stream closed while waiting for capacity",
                ));
            };
            cap = waited.map_err(h2_to_io)?;
            if cap == 0 {
                continue;
            }
        }
        let chunk = remaining.split_to(cap.min(remaining.len()));
        let eos = end_of_stream && remaining.is_empty();
        stream.send_data(chunk, eos).map_err(h2_to_io)?;
    }
    Ok(())
}

/// Tracks active HTTP/2 connection drivers on a worker so graceful shutdown
/// waits for queued `DATA` and `GOAWAY` frames to flush before exiting the
/// `LocalSet`.
pub(crate) struct ConnTracker {
    active: Cell<usize>,
    notify: Notify,
}

impl ConnTracker {
    pub(crate) fn new() -> Self {
        Self {
            active: Cell::new(0),
            notify: Notify::new(),
        }
    }

    pub(crate) fn track(self: &Rc<Self>) -> ConnGuard {
        self.active.set(self.active.get().saturating_add(1));
        ConnGuard {
            tracker: Rc::clone(self),
        }
    }

    pub(crate) async fn wait_closed(&self, deadline: tokio::time::Instant) {
        loop {
            let notified = self.notify.notified();
            if self.active.get() == 0 {
                return;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return;
            }
        }
    }
}

pub(crate) struct ConnGuard {
    tracker: Rc<ConnTracker>,
}

impl Drop for ConnGuard {
    fn drop(&mut self) {
        let next = self.tracker.active.get().saturating_sub(1);
        self.tracker.active.set(next);
        if next == 0 {
            self.tracker.notify.notify_waiters();
        }
    }
}

struct StreamCountGuard {
    active: Rc<Cell<usize>>,
    idle_notify: Rc<Notify>,
}

impl Drop for StreamCountGuard {
    fn drop(&mut self) {
        let next = self.active.get().saturating_sub(1);
        self.active.set(next);
        if next == 0 {
            self.idle_notify.notify_one();
        }
    }
}

/// Runs a single HTTP/2 over TLS connection until client close, idle timeout,
/// or server drain, sending `GOAWAY` and driving `poll_closed` before exit.
pub(crate) async fn serve_connection(
    pool: Rc<Pool>,
    tls_stream: TlsStream<TcpStream>,
    tracker: Rc<ConnTracker>,
) {
    let _conn_guard = tracker.track();
    let max_header_list = u32::try_from(MAX_HEAD).unwrap_or(65_536);
    let mut builder = server::Builder::new();
    builder
        .max_concurrent_streams(MAX_CONCURRENT_STREAMS)
        .max_header_list_size(max_header_list)
        .initial_window_size(INITIAL_STREAM_WINDOW)
        .initial_connection_window_size(INITIAL_CONNECTION_WINDOW)
        .max_send_buffer_size(MAX_SEND_BUFFER_SIZE);

    let handshake = tokio::select! {
        biased;
        result = tokio::time::timeout(
            pool.options.read_timeout,
            builder.handshake(tls_stream),
        ) => result,
        () = pool.state.notified_shutdown() => return,
    };
    let Ok(Ok(mut h2_conn)) = handshake else {
        return;
    };

    let active_streams = Rc::new(Cell::new(0usize));
    let idle_notify = Rc::new(Notify::new());
    let idle_timeout = pool.options.idle_timeout;
    let mut drain_mode = DrainMode::PeerClosed;

    loop {
        let next = if active_streams.get() == 0 {
            if let Some(idle) = idle_timeout {
                let sleep = tokio::time::sleep(idle);
                tokio::pin!(sleep);
                tokio::select! {
                    biased;
                    item = h2_conn.accept() => item,
                    () = &mut sleep => {
                        drain_mode = DrainMode::Graceful;
                        break;
                    }
                    () = pool.state.notified_shutdown() => {
                        drain_mode = DrainMode::Graceful;
                        break;
                    }
                }
            } else {
                tokio::select! {
                    biased;
                    item = h2_conn.accept() => item,
                    () = pool.state.notified_shutdown() => {
                        drain_mode = DrainMode::Graceful;
                        break;
                    }
                }
            }
        } else {
            tokio::select! {
                biased;
                item = h2_conn.accept() => item,
                () = idle_notify.notified() => continue,
                () = pool.state.notified_shutdown() => {
                    drain_mode = DrainMode::Graceful;
                    break;
                }
            }
        };

        let Some(accepted) = next else {
            break;
        };
        let Ok((request, respond)) = accepted else {
            break;
        };

        active_streams.set(active_streams.get().saturating_add(1));
        let stream_guard = StreamCountGuard {
            active: Rc::clone(&active_streams),
            idle_notify: Rc::clone(&idle_notify),
        };
        let active_guard = pool.state.track_in_flight();
        tokio::task::spawn_local(serve_stream(
            Rc::clone(&pool),
            request,
            respond,
            active_guard,
            stream_guard,
        ));
    }

    drain_connection(h2_conn, drain_mode, &pool).await;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DrainMode {
    Graceful,
    PeerClosed,
}

async fn drain_connection(
    mut h2_conn: server::Connection<TlsStream<TcpStream>, Bytes>,
    drain_mode: DrainMode,
    pool: &Pool,
) {
    let close_bound = if pool.state.is_draining() {
        pool.options.shutdown_timeout
    } else {
        pool.options.shutdown_timeout.min(GRACEFUL_CLOSE_CAP)
    };
    let drain_deadline = tokio::time::Instant::now() + close_bound;
    if drain_mode == DrainMode::Graceful {
        h2_conn.graceful_shutdown();
        while let Ok(Some(accepted)) =
            tokio::time::timeout_at(drain_deadline, h2_conn.accept()).await
        {
            let Ok((_req, mut respond)) = accepted else {
                break;
            };
            respond.send_reset(Reason::REFUSED_STREAM);
        }
    }
    let _ = tokio::time::timeout_at(
        drain_deadline,
        poll_fn(|cx| h2_conn.poll_closed(cx)),
    )
    .await;
}

pub(crate) struct ConvertedRequest<'a> {
    pub(crate) method: &'a [u8],
    pub(crate) target: &'a [u8],
    pub(crate) headers: Vec<u8>,
    pub(crate) content_length: Option<usize>,
    pub(crate) expect_continue: bool,
}

pub(crate) fn convert_request(
    parts: &http::request::Parts,
    max_body: usize,
) -> std::result::Result<ConvertedRequest<'_>, u16> {
    let method = parts.method.as_str().as_bytes();
    let target = parts
        .uri
        .path_and_query()
        .map_or(b"/".as_slice(), |pq| pq.as_str().as_bytes());
    let authority = parts.uri.authority().map(http::uri::Authority::as_str);

    let mut headers = Vec::with_capacity(256);
    let mut seen_host: Option<&str> = None;
    let mut content_length: Option<usize> = None;
    let mut expect_continue = false;

    for (name, value) in &parts.headers {
        if name == http::header::COOKIE {
            continue;
        }
        let name_bytes = name.as_str().as_bytes();
        let val_bytes = value.as_bytes();
        if name == http::header::HOST {
            let host_str = value.to_str().map_err(|_| 400u16)?;
            if let Some(prev) = seen_host
                && !prev.eq_ignore_ascii_case(host_str)
            {
                return Err(400);
            }
            if let Some(auth) = authority
                && !auth.eq_ignore_ascii_case(host_str)
            {
                return Err(400);
            }
            seen_host = Some(host_str);
        } else if name == http::header::CONTENT_LENGTH {
            let cl_str = value.to_str().map_err(|_| 400u16)?;
            let parsed: usize = cl_str.trim().parse().map_err(|_| 400u16)?;
            if let Some(prev) = content_length
                && prev != parsed
            {
                return Err(400);
            }
            if parsed > max_body {
                return Err(413);
            }
            content_length = Some(parsed);
        } else if name == http::header::EXPECT
            && value
                .to_str()
                .is_ok_and(|v| v.trim().eq_ignore_ascii_case("100-continue"))
        {
            expect_continue = true;
        }
        headers.extend_from_slice(name_bytes);
        headers.extend_from_slice(b": ");
        headers.extend_from_slice(val_bytes);
        headers.extend_from_slice(b"\r\n");
        if headers.len() > MAX_HEAD {
            return Err(431);
        }
    }

    // RFC 9113 §8.2.3: rejoin split HTTP/2 Cookie fields with "; " before
    // exposing headers to the HTTP guest application.
    let mut cookies = parts.headers.get_all(http::header::COOKIE).iter();
    if let Some(first) = cookies.next() {
        headers.extend_from_slice(b"cookie: ");
        headers.extend_from_slice(first.as_bytes());
        if headers.len() > MAX_HEAD {
            return Err(431);
        }
        for next in cookies {
            headers.extend_from_slice(b"; ");
            headers.extend_from_slice(next.as_bytes());
            if headers.len() > MAX_HEAD {
                return Err(431);
            }
        }
        headers.extend_from_slice(b"\r\n");
        if headers.len() > MAX_HEAD {
            return Err(431);
        }
    }

    if seen_host.is_none()
        && let Some(auth) = authority
    {
        headers.extend_from_slice(b"host: ");
        headers.extend_from_slice(auth.as_bytes());
        headers.extend_from_slice(b"\r\n");
        if headers.len() > MAX_HEAD {
            return Err(431);
        }
    }

    Ok(ConvertedRequest {
        method,
        target,
        headers,
        content_length,
        expect_continue,
    })
}

async fn send_simple_h2(
    respond: SendResponse<Bytes>,
    status: u16,
    message: &str,
    write_timeout: Duration,
    body_mode: BodyMode,
) {
    use std::io::Write;
    let mut responder = H2Responder::new(respond, write_timeout, body_mode);
    let mut out = Vec::with_capacity(160);
    let _ = write!(
        out,
        "HTTP/1.1 {status} {}\r\ncontent-type: text/plain; charset=utf-8\r\ncontent-length: {}\r\n\r\n{message}",
        imports::reason(status),
        message.len()
    );
    let _ = responder.send_http1(&out).await;
}

async fn read_h2_body(
    mut recv: RecvStream,
    max_body: usize,
    declared_len: Option<usize>,
    deadline: tokio::time::Instant,
    tx: mpsc::Sender<std::result::Result<Vec<u8>, StreamBodyError>>,
    notify: Arc<Notify>,
) {
    let mut total = 0usize;
    loop {
        let next = tokio::time::timeout_at(deadline, recv.data()).await;
        let Ok(item) = next else {
            let _ = tx.send(Err(StreamBodyError::TimedOut)).await;
            notify.notify_one();
            return;
        };
        let Some(chunk) = item else {
            if let Some(expected) = declared_len
                && total != expected
            {
                let _ = tx.send(Err(StreamBodyError::BadFraming)).await;
                notify.notify_one();
            }
            notify.notify_one();
            return;
        };
        let Ok(bytes) = chunk else {
            let _ = tx.send(Err(StreamBodyError::Disconnected)).await;
            notify.notify_one();
            return;
        };
        let len = bytes.len();
        total = total.saturating_add(len);
        if total > max_body
            || declared_len.is_some_and(|expected| total > expected)
        {
            let _ = tx.send(Err(StreamBodyError::TooLarge)).await;
            notify.notify_one();
            return;
        }
        if len > 0 {
            let _ = recv.flow_control().release_capacity(len);
            if tx.send(Ok(bytes.to_vec())).await.is_err() {
                return;
            }
            notify.notify_one();
        }
    }
}

async fn collect_h2_body(
    mut recv: RecvStream,
    max_body: usize,
    declared_len: Option<usize>,
    deadline: tokio::time::Instant,
) -> std::result::Result<Vec<u8>, StreamBodyError> {
    let mut body = Vec::with_capacity(declared_len.unwrap_or(0).min(64 * 1024));
    loop {
        let Ok(item) = tokio::time::timeout_at(deadline, recv.data()).await
        else {
            return Err(StreamBodyError::TimedOut);
        };
        let Some(chunk) = item else {
            if let Some(expected) = declared_len
                && body.len() != expected
            {
                return Err(StreamBodyError::BadFraming);
            }
            return Ok(body);
        };
        let Ok(bytes) = chunk else {
            return Err(StreamBodyError::Disconnected);
        };
        let len = bytes.len();
        let next_total = body.len().saturating_add(len);
        if next_total > max_body
            || declared_len.is_some_and(|expected| next_total > expected)
        {
            return Err(StreamBodyError::TooLarge);
        }
        if len > 0 {
            body.extend_from_slice(&bytes);
            let _ = recv.flow_control().release_capacity(len);
        }
        if recv.is_end_stream() {
            if let Some(expected) = declared_len
                && body.len() != expected
            {
                return Err(StreamBodyError::BadFraming);
            }
            return Ok(body);
        }
    }
}

fn send_continue(respond: &mut SendResponse<Bytes>) {
    if let Ok(cont) = Response::builder().status(StatusCode::CONTINUE).body(())
    {
        let _ = respond.send_informational(cont);
    }
}

async fn serve_stream(
    pool: Rc<Pool>,
    request: http::Request<RecvStream>,
    respond: SendResponse<Bytes>,
    _active_guard: crate::k8s::InFlightGuard,
    _stream_guard: StreamCountGuard,
) {
    let (parts, recv) = request.into_parts();
    let body_mode = if parts.method == http::Method::HEAD {
        BodyMode::HeadOnly
    } else {
        BodyMode::WithBody
    };
    let write_timeout = pool.options.read_timeout;
    let converted = match convert_request(&parts, pool.options.max_body) {
        Ok(converted) => converted,
        Err(status) => {
            pool.state
                .record_request_protocol(crate::k8s::RequestProtocol::H2);
            pool.state.record_status(status);
            send_simple_h2(
                respond,
                status,
                imports::reason(status),
                write_timeout,
                body_mode,
            )
            .await;
            return;
        }
    };

    let mut out = Vec::new();

    if recv.is_end_stream() {
        let writer = ConnWriter::H2(Box::new(H2Responder::new(
            respond,
            write_timeout,
            body_mode,
        )));
        let view = Request {
            method: converted.method,
            target: converted.target,
            headers: &converted.headers,
            body: &[],
        };
        let _ = pool.serve(&view, writer, &mut out).await;
        return;
    }

    let tenant = match pool.resolve_tenant(&converted.headers) {
        Ok(tenant) => tenant,
        Err((status, msg)) => {
            pool.state
                .record_request_protocol(crate::k8s::RequestProtocol::H2);
            pool.state.record_status(status);
            let writer = ConnWriter::H2(Box::new(H2Responder::new(
                respond,
                write_timeout,
                body_mode,
            )));
            let _ = crate::simple(writer, &mut out, status, msg).await;
            return;
        }
    };

    let deadline = tokio::time::Instant::now() + pool.options.read_timeout;
    if converted
        .content_length
        .is_some_and(|len| len <= crate::STREAM_BODY_THRESHOLD)
    {
        serve_buffered_post(
            &pool, &converted, recv, respond, body_mode, deadline, &mut out,
        )
        .await;
        return;
    }

    let Ok(_stream_slot) = tenant.stream_slots.try_acquire() else {
        pool.state.record_5xx();
        let writer = ConnWriter::H2(Box::new(H2Responder::new(
            respond,
            write_timeout,
            body_mode,
        )));
        let _ =
            crate::simple(writer, &mut out, 503, "streaming capacity reached")
                .await;
        return;
    };
    serve_streamed_post(
        &pool, &converted, recv, respond, body_mode, deadline, &mut out,
    )
    .await;
}

async fn serve_streamed_post(
    pool: &Pool,
    converted: &ConvertedRequest<'_>,
    recv: RecvStream,
    mut respond: SendResponse<Bytes>,
    body_mode: BodyMode,
    deadline: tokio::time::Instant,
    out: &mut Vec<u8>,
) {
    if converted.expect_continue {
        send_continue(&mut respond);
    }
    let writer = ConnWriter::H2(Box::new(H2Responder::new(
        respond,
        pool.options.read_timeout,
        body_mode,
    )));
    let _upload_guard = pool.state.track_streaming_upload();
    let (tx, rx) = mpsc::channel(STREAM_CHANNEL_CAPACITY);
    let notify = Arc::new(Notify::new());
    let reader_task = tokio::task::spawn_local(read_h2_body(
        recv,
        pool.options.max_body,
        converted.content_length,
        deadline,
        tx,
        Arc::clone(&notify),
    ));
    let view = Request {
        method: converted.method,
        target: converted.target,
        headers: &converted.headers,
        body: &[],
    };

    let _ = pool
        .serve_with_body(
            &view,
            Some(StreamContext {
                body: RequestBodyStream::new(rx),
                notify,
            }),
            writer,
            out,
        )
        .await;
    reader_task.abort();
}

async fn serve_buffered_post(
    pool: &Pool,
    converted: &ConvertedRequest<'_>,
    recv: RecvStream,
    mut respond: SendResponse<Bytes>,
    body_mode: BodyMode,
    deadline: tokio::time::Instant,
    out: &mut Vec<u8>,
) {
    if converted.expect_continue {
        send_continue(&mut respond);
    }
    let writer = ConnWriter::H2(Box::new(H2Responder::new(
        respond,
        pool.options.read_timeout,
        body_mode,
    )));
    let body = match collect_h2_body(
        recv,
        pool.options.max_body,
        converted.content_length,
        deadline,
    )
    .await
    {
        Ok(body) => body,
        Err(StreamBodyError::TooLarge) => {
            pool.state
                .record_request_protocol(crate::k8s::RequestProtocol::H2);
            pool.state.record_status(413);
            let _ = crate::simple(writer, out, 413, "payload too large").await;
            return;
        }
        Err(StreamBodyError::TimedOut) => {
            pool.state
                .record_request_protocol(crate::k8s::RequestProtocol::H2);
            pool.state.record_status(408);
            let _ = crate::simple(writer, out, 408, "request timeout").await;
            return;
        }
        Err(StreamBodyError::BadFraming) => {
            pool.state
                .record_request_protocol(crate::k8s::RequestProtocol::H2);
            pool.state.record_status(400);
            let _ = crate::simple(writer, out, 400, "bad request").await;
            return;
        }
        Err(StreamBodyError::Disconnected) => return,
    };
    let view = Request {
        method: converted.method,
        target: converted.target,
        headers: &converted.headers,
        body: &body,
    };
    let _ = pool.serve(&view, writer, out).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn convert_request_combines_split_cookies_in_order() {
        let req = http::Request::builder()
            .method(http::Method::GET)
            .uri("https://example.test/dashboard")
            .header(http::header::COOKIE, "theme=dark")
            .header(http::header::ACCEPT, "text/html")
            .header(http::header::COOKIE, "session=abc")
            .header(http::header::COOKIE, "prefs=1")
            .body(())
            .expect("build request");

        let (parts, ()) = req.into_parts();
        let converted = convert_request(&parts, 1024).expect("convert request");
        let raw =
            std::str::from_utf8(&converted.headers).expect("utf8 headers");
        let cookie_lines: Vec<&str> = raw
            .split("\r\n")
            .filter(|line| line.starts_with("cookie:"))
            .collect();
        assert_eq!(
            cookie_lines,
            vec!["cookie: theme=dark; session=abc; prefs=1"]
        );
        assert!(raw.contains("accept: text/html\r\n"));
        assert!(raw.contains("host: example.test\r\n"));
    }

    #[test]
    fn convert_request_rejects_oversized_split_cookies() {
        let big = "a=1; ".repeat(MAX_HEAD / 4);
        let req = http::Request::builder()
            .method(http::Method::GET)
            .uri("https://example.test/")
            .header(http::header::COOKIE, big.as_str())
            .header(http::header::COOKIE, big.as_str())
            .body(())
            .expect("build oversized cookie request");

        let (parts, ()) = req.into_parts();
        assert_eq!(convert_request(&parts, 1024).err(), Some(431));
    }

    #[test]
    fn build_response_preserves_head_declared_length_and_omits_when_absent() {
        let with_len =
            build_response(200, b"content-type: text/html\r\n", Some(640))
                .expect("build response with declared length");
        assert_eq!(
            with_len
                .headers()
                .get(http::header::CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok()),
            Some("640")
        );

        let without_len =
            build_response(200, b"content-type: text/html\r\n", None)
                .expect("build response without declared length");
        assert!(
            without_len
                .headers()
                .get(http::header::CONTENT_LENGTH)
                .is_none()
        );
    }
}
