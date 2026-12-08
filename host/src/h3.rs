//! HTTP/3 over QUIC connection driver (`quinn` + `h3` + `h3-quinn`, RFC 9114).
//!
//! Only used when TLS and `--http3` (`LEAN_HOST_HTTP3=true`) are configured.
//! Cleartext HTTP/1.1, TLS HTTP/1.1, and HTTP/2 connections never enter this
//! module.

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use bytes::{Buf, Bytes};
use h3::error::Code;
use h3::server::{RequestResolver, RequestStream};
use http::{Response, StatusCode};
use tokio::sync::{Notify, mpsc};

use crate::h2::{
    BodyMode, ConnTracker, StreamEnd, build_response, convert_request,
    parse_http1_response,
};
use crate::imports::{self, RequestBodyStream, StreamBodyError};
use crate::stream_body::STREAM_CHANNEL_CAPACITY;
use crate::tls::ConnWriter;
use crate::{MAX_HEAD, Pool, Request, StreamContext};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const GRACEFUL_CLOSE_CAP: Duration = Duration::from_secs(5);

type H3SendStream = RequestStream<h3_quinn::SendStream<Bytes>, Bytes>;
type H3RecvStream = RequestStream<h3_quinn::RecvStream, Bytes>;

enum H3State {
    Pending(H3SendStream),
    Streaming(H3SendStream),
    Done,
}

/// Per-stream HTTP/3 response sink lent into `wasmtime::Store<Host>` via
/// [`ConnWriter::H3`].
pub(crate) struct H3Responder {
    state: H3State,
    write_timeout: Duration,
    body_mode: BodyMode,
}

impl H3Responder {
    pub(crate) fn new(
        stream: H3SendStream,
        write_timeout: Duration,
        body_mode: BodyMode,
    ) -> Self {
        Self {
            state: H3State::Pending(stream),
            write_timeout,
            body_mode,
        }
    }

    /// Sends a buffered guest response directly over HTTP/3 without formatting
    /// or re-parsing an HTTP/1.1 wire buffer.
    pub(crate) async fn send_buffered(
        &mut self,
        status: u16,
        headers_raw: &[u8],
        declared_length: Option<u64>,
        body: Bytes,
    ) -> std::io::Result<()> {
        let H3State::Pending(mut stream) =
            std::mem::replace(&mut self.state, H3State::Done)
        else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "h3 response already sent",
            ));
        };
        let extra_len = if self.body_mode == BodyMode::HeadOnly {
            declared_length
        } else {
            u64::try_from(body.len()).ok()
        }
        .filter(|_| status != 204 && status != 304);
        let response = build_response(status, headers_raw, extra_len)?;
        send_response_timed(&mut stream, response, self.write_timeout).await?;
        let send_body = self.body_mode == BodyMode::WithBody
            && status != 204
            && status != 304
            && !body.is_empty();
        if send_body {
            send_data_timed(&mut stream, body, self.write_timeout).await?;
        }
        finish_stream_timed(&mut stream, self.write_timeout).await
    }

    /// Sends HTTP/3 streaming response headers without HTTP/1.1 chunked
    /// framing.
    pub(crate) async fn send_head(
        &mut self,
        status: u16,
        headers_raw: &[u8],
        declared_length: Option<u64>,
    ) -> std::io::Result<()> {
        let H3State::Pending(mut stream) =
            std::mem::replace(&mut self.state, H3State::Done)
        else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "h3 response head already sent",
            ));
        };
        let response = build_response(status, headers_raw, declared_length)?;
        send_response_timed(&mut stream, response, self.write_timeout).await?;
        if self.body_mode == BodyMode::HeadOnly
            || status == 204
            || status == 304
        {
            finish_stream_timed(&mut stream, self.write_timeout).await?;
        } else {
            self.state = H3State::Streaming(stream);
        }
        Ok(())
    }

    /// Sends one HTTP/3 streaming body chunk (or finishes the stream).
    pub(crate) async fn send_chunk(
        &mut self,
        data: &[u8],
        end: StreamEnd,
    ) -> std::io::Result<()> {
        let H3State::Streaming(mut stream) =
            std::mem::replace(&mut self.state, H3State::Done)
        else {
            return Ok(());
        };
        if self.body_mode == BodyMode::WithBody && !data.is_empty() {
            let chunk = Bytes::copy_from_slice(data);
            send_data_timed(&mut stream, chunk, self.write_timeout).await?;
        }
        if end == StreamEnd::Final {
            finish_stream_timed(&mut stream, self.write_timeout).await?;
        } else {
            self.state = H3State::Streaming(stream);
        }
        Ok(())
    }

    /// Parses an already-formatted HTTP/1.1 response (direct mailbox reply or
    /// host-generated error) and sends it over HTTP/3.
    pub(crate) async fn send_http1(
        &mut self,
        buf: &[u8],
    ) -> std::io::Result<()> {
        let (status, headers_raw, body) = parse_http1_response(buf)?;
        self.send_buffered(
            status,
            headers_raw,
            None,
            Bytes::copy_from_slice(body),
        )
        .await
    }

    /// Resets an open HTTP/3 stream after a mid-stream error.
    pub(crate) fn reset(&mut self) {
        match std::mem::replace(&mut self.state, H3State::Done) {
            H3State::Pending(mut stream) | H3State::Streaming(mut stream) => {
                stream.stop_stream(Code::H3_INTERNAL_ERROR);
            }
            H3State::Done => {}
        }
    }
}

fn h3_to_io(error: &h3::error::StreamError) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::BrokenPipe, error.to_string())
}

async fn send_response_timed(
    stream: &mut H3SendStream,
    response: Response<()>,
    timeout: Duration,
) -> std::io::Result<()> {
    tokio::time::timeout(timeout, stream.send_response(response))
        .await
        .map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "h3 send_response timed out",
            )
        })?
        .map_err(|error| h3_to_io(&error))
}

async fn send_data_timed(
    stream: &mut H3SendStream,
    data: Bytes,
    timeout: Duration,
) -> std::io::Result<()> {
    tokio::time::timeout(timeout, stream.send_data(data))
        .await
        .map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "h3 send_data timed out",
            )
        })?
        .map_err(|error| h3_to_io(&error))
}

async fn finish_stream_timed(
    stream: &mut H3SendStream,
    timeout: Duration,
) -> std::io::Result<()> {
    tokio::time::timeout(timeout, stream.finish())
        .await
        .map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "h3 finish timed out",
            )
        })?
        .map_err(|error| h3_to_io(&error))
}

/// Accepts incoming QUIC connections on one worker's UDP endpoint until
/// graceful shutdown begins.
pub(crate) async fn accept_loop(
    endpoint: quinn::Endpoint,
    pool: Rc<Pool>,
    conns: Rc<ConnTracker>,
) {
    loop {
        tokio::select! {
            biased;
            incoming = endpoint.accept() => {
                let Some(incoming) = incoming else {
                    break;
                };
                let conn_guard = conns.track();
                tokio::task::spawn_local(serve_quic_connection(
                    incoming,
                    Rc::clone(&pool),
                    conn_guard,
                ));
            }
            () = pool.state.notified_shutdown() => {
                endpoint.set_server_config(None);
                break;
            }
        }
    }
}

struct StreamCountGuard {
    active: Rc<Cell<usize>>,
    idle_notify: Rc<Notify>,
}

impl Drop for StreamCountGuard {
    fn drop(&mut self) {
        let remaining = self.active.get().saturating_sub(1);
        self.active.set(remaining);
        if remaining == 0 {
            self.idle_notify.notify_waiters();
        }
    }
}

async fn serve_quic_connection(
    incoming: quinn::Incoming,
    pool: Rc<Pool>,
    _conn_guard: crate::h2::ConnGuard,
) {
    let Ok(connecting) = incoming.accept() else {
        return;
    };
    let Ok(Ok(conn)) =
        tokio::time::timeout(HANDSHAKE_TIMEOUT, connecting).await
    else {
        return;
    };
    let quic_conn = conn.clone();
    let max_field_section = u64::try_from(MAX_HEAD).unwrap_or(u64::MAX);
    let Ok(mut h3_conn) = h3::server::builder()
        .max_field_section_size(max_field_section)
        .build::<_, Bytes>(h3_quinn::Connection::new(conn))
        .await
    else {
        return;
    };

    let active_streams = Rc::new(Cell::new(0usize));
    let idle_notify = Rc::new(Notify::new());
    let mut graceful = false;
    let mut had_streams = false;

    loop {
        let next = if active_streams.get() == 0 {
            let idle = tokio::time::sleep(pool.options.read_timeout);
            tokio::pin!(idle);
            tokio::select! {
                biased;
                accepted = h3_conn.accept() => accepted,
                () = pool.state.notified_shutdown() => {
                    graceful = true;
                    break;
                }
                () = &mut idle => {
                    graceful = true;
                    break;
                }
            }
        } else {
            tokio::select! {
                biased;
                accepted = h3_conn.accept() => accepted,
                () = pool.state.notified_shutdown() => {
                    graceful = true;
                    break;
                }
            }
        };

        let Ok(Some(resolver)) = next else {
            break;
        };

        had_streams = true;
        active_streams.set(active_streams.get().saturating_add(1));
        let stream_guard = StreamCountGuard {
            active: Rc::clone(&active_streams),
            idle_notify: Rc::clone(&idle_notify),
        };
        let active_guard = pool.state.track_in_flight();
        tokio::task::spawn_local(serve_stream(
            Rc::clone(&pool),
            resolver,
            active_guard,
            stream_guard,
        ));
    }

    let close_bound = if pool.state.is_draining() {
        pool.options.shutdown_timeout
    } else {
        pool.options.shutdown_timeout.min(GRACEFUL_CLOSE_CAP)
    };
    let mode = match (graceful, had_streams) {
        (false, _) => DrainMode::Abrupt,
        (true, false) => DrainMode::GracefulIdle,
        (true, true) => DrainMode::GracefulActive,
    };
    drain_quic_connection(
        h3_conn,
        &quic_conn,
        &active_streams,
        &idle_notify,
        mode,
        tokio::time::Instant::now() + close_bound,
    )
    .await;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DrainMode {
    Abrupt,
    GracefulIdle,
    GracefulActive,
}

async fn drain_quic_connection(
    mut h3_conn: h3::server::Connection<h3_quinn::Connection, Bytes>,
    quic_conn: &quinn::Connection,
    active_streams: &Cell<usize>,
    idle_notify: &Notify,
    mode: DrainMode,
    drain_deadline: tokio::time::Instant,
) {
    if mode != DrainMode::Abrupt {
        // In `h3 0.0.8`, `shutdown(n)` emits GOAWAY with
        // `last_accepted_stream_id + 4 * n`. Pass `1` when at least one stream
        // was accepted so the RFC 9114 §5.2 inclusive cutoff is strictly above
        // every already-dispatched request (preventing clients from retrying an
        // in-flight write). Any post-GOAWAY stream accepted during drain is
        // rejected with `H3_REQUEST_REJECTED` without executing guest code.
        let allowance = usize::from(mode == DrainMode::GracefulActive);
        let _ = tokio::time::timeout_at(
            drain_deadline,
            h3_conn.shutdown(allowance),
        )
        .await;
    }
    let _ = tokio::time::timeout_at(drain_deadline, async {
        loop {
            let notified = idle_notify.notified();
            if active_streams.get() == 0 {
                return;
            }
            notified.await;
        }
    })
    .await;
    // Keep `h3_conn` alive after request tasks finish so Quinn can flush any
    // queued response frames before the QUIC connection is closed.
    if mode == DrainMode::GracefulActive {
        let _ = tokio::time::timeout_at(drain_deadline, async {
            tokio::select! {
                _ = quic_conn.closed() => {}
                () = async {
                    while let Ok(Some(resolver)) = h3_conn.accept().await {
                        if let Ok((_, stream)) = resolver.resolve_request().await
                        {
                            let (mut send, mut recv) = stream.split();
                            recv.stop_sending(Code::H3_REQUEST_REJECTED);
                            send.stop_stream(Code::H3_REQUEST_REJECTED);
                        }
                    }
                } => {}
            }
        })
        .await;
    }
}

async fn send_continue_h3(
    stream: &mut H3SendStream,
    write_timeout: Duration,
) -> bool {
    let Ok(response) =
        Response::builder().status(StatusCode::CONTINUE).body(())
    else {
        return false;
    };
    send_response_timed(stream, response, write_timeout)
        .await
        .is_ok()
}

async fn send_simple_h3(
    stream: &mut H3SendStream,
    status: u16,
    message: &str,
    write_timeout: Duration,
) {
    let Ok(code) = StatusCode::from_u16(status) else {
        stream.stop_stream(Code::H3_INTERNAL_ERROR);
        return;
    };
    let body = Bytes::copy_from_slice(message.as_bytes());
    let Ok(response) = Response::builder()
        .status(code)
        .header(http::header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .header(http::header::CONTENT_LENGTH, body.len().to_string())
        .body(())
    else {
        stream.stop_stream(Code::H3_INTERNAL_ERROR);
        return;
    };
    if send_response_timed(stream, response, write_timeout)
        .await
        .is_err()
    {
        return;
    }
    if !body.is_empty()
        && send_data_timed(stream, body, write_timeout).await.is_err()
    {
        return;
    }
    let _ = finish_stream_timed(stream, write_timeout).await;
}

fn should_stream_body(
    content_length: Option<usize>,
    method: &[u8],
    max_body: usize,
) -> bool {
    if method == b"GET" || method == b"HEAD" || method == b"OPTIONS" {
        return false;
    }
    match content_length {
        Some(len) => len > max_body,
        None => true,
    }
}

struct NotifyOnDrop(std::sync::Arc<Notify>);

impl Drop for NotifyOnDrop {
    fn drop(&mut self) {
        self.0.notify_waiters();
    }
}

async fn pump_h3_body(
    mut recv: H3RecvStream,
    tx: mpsc::Sender<Result<Vec<u8>, StreamBodyError>>,
    notify: std::sync::Arc<Notify>,
    read_deadline: tokio::time::Instant,
    max_stream_body: usize,
    declared_length: Option<usize>,
) {
    let _wake_on_exit = NotifyOnDrop(std::sync::Arc::clone(&notify));
    let mut total = 0usize;
    loop {
        let next =
            tokio::time::timeout_at(read_deadline, recv.recv_data()).await;
        match next {
            Ok(Ok(Some(mut chunk))) => {
                let len = chunk.remaining();
                if len == 0 {
                    continue;
                }
                total = total.saturating_add(len);
                if total > max_stream_body {
                    recv.stop_sending(Code::H3_MESSAGE_ERROR);
                    let _ = tx.send(Err(StreamBodyError::TooLarge)).await;
                    notify.notify_waiters();
                    return;
                }
                if let Some(expected) = declared_length
                    && total > expected
                {
                    recv.stop_sending(Code::H3_MESSAGE_ERROR);
                    let _ = tx.send(Err(StreamBodyError::BadFraming)).await;
                    notify.notify_waiters();
                    return;
                }
                let bytes = chunk.copy_to_bytes(len);
                match tokio::time::timeout_at(
                    read_deadline,
                    tx.send(Ok(bytes.to_vec())),
                )
                .await
                {
                    Ok(Ok(())) => notify.notify_waiters(),
                    Ok(Err(_)) => {
                        recv.stop_sending(Code::H3_REQUEST_CANCELLED);
                        return;
                    }
                    Err(_) => {
                        recv.stop_sending(Code::H3_REQUEST_CANCELLED);
                        let _ = tx.send(Err(StreamBodyError::TimedOut)).await;
                        notify.notify_waiters();
                        return;
                    }
                }
            }
            Ok(Ok(None)) => {
                if let Some(expected) = declared_length
                    && total < expected
                {
                    let _ = tx.send(Err(StreamBodyError::Disconnected)).await;
                    notify.notify_waiters();
                }
                return;
            }
            Ok(Err(_)) => {
                let _ = tx.send(Err(StreamBodyError::Disconnected)).await;
                notify.notify_waiters();
                return;
            }
            Err(_) => {
                let _ = tx.send(Err(StreamBodyError::TimedOut)).await;
                notify.notify_waiters();
                return;
            }
        }
    }
}

async fn read_buffered_h3_body(
    recv: &mut H3RecvStream,
    read_deadline: tokio::time::Instant,
    max_body: usize,
    declared_length: Option<usize>,
) -> std::result::Result<Vec<u8>, u16> {
    if declared_length == Some(0) {
        return Ok(Vec::new());
    }
    let mut body = Vec::with_capacity(declared_length.unwrap_or(0).min(65536));
    loop {
        let next =
            tokio::time::timeout_at(read_deadline, recv.recv_data()).await;
        match next {
            Ok(Ok(Some(mut chunk))) => {
                let len = chunk.remaining();
                if len == 0 {
                    continue;
                }
                if body.len().saturating_add(len) > max_body {
                    recv.stop_sending(Code::H3_MESSAGE_ERROR);
                    return Err(413);
                }
                if let Some(expected) = declared_length
                    && body.len().saturating_add(len) > expected
                {
                    recv.stop_sending(Code::H3_MESSAGE_ERROR);
                    return Err(400);
                }
                let bytes = chunk.copy_to_bytes(len);
                body.extend_from_slice(&bytes);
            }
            Ok(Ok(None)) => {
                if let Some(expected) = declared_length
                    && body.len() < expected
                {
                    return Err(400);
                }
                return Ok(body);
            }
            Ok(Err(_)) => return Err(400),
            Err(_) => {
                return Err(408);
            }
        }
    }
}

async fn serve_streamed_h3(
    pool: &Pool,
    converted: &crate::h2::ConvertedRequest<'_>,
    mut send_stream: H3SendStream,
    recv_stream: H3RecvStream,
    body_mode: BodyMode,
    read_deadline: tokio::time::Instant,
    out: &mut Vec<u8>,
) {
    let tenant = match pool.resolve_tenant(&converted.headers) {
        Ok(tenant) => tenant,
        Err((status, msg)) => {
            pool.state
                .record_request_protocol(crate::k8s::RequestProtocol::H3);
            pool.state.record_status(status);
            let writer = ConnWriter::H3(Box::new(H3Responder::new(
                send_stream,
                pool.options.read_timeout,
                body_mode,
            )));
            let _ = crate::simple(writer, out, status, msg).await;
            return;
        }
    };
    let Ok(_stream_slot) = tenant.stream_slots.try_acquire() else {
        pool.state.record_5xx();
        let writer = ConnWriter::H3(Box::new(H3Responder::new(
            send_stream,
            pool.options.read_timeout,
            body_mode,
        )));
        let _ =
            crate::simple(writer, out, 503, "streaming capacity reached").await;
        return;
    };
    if converted.expect_continue
        && !send_continue_h3(&mut send_stream, pool.options.read_timeout).await
    {
        return;
    }
    let _upload_guard = pool.state.track_streaming_upload();
    let (tx, rx) = mpsc::channel(STREAM_CHANNEL_CAPACITY);
    let notify = std::sync::Arc::new(Notify::new());
    let max_body = pool.options.max_body;
    let declared_length = converted.content_length;
    tokio::task::spawn_local(pump_h3_body(
        recv_stream,
        tx,
        std::sync::Arc::clone(&notify),
        read_deadline,
        max_body,
        declared_length,
    ));
    let writer = ConnWriter::H3(Box::new(H3Responder::new(
        send_stream,
        pool.options.read_timeout,
        body_mode,
    )));
    let req = Request {
        method: converted.method,
        target: converted.target,
        headers: &converted.headers,
        body: &[],
    };
    let stream_ctx = StreamContext {
        body: RequestBodyStream::new(rx),
        notify,
    };
    let _ = pool
        .serve_with_body(&req, Some(stream_ctx), writer, out)
        .await;
}

async fn approve_buffered_continue_h3(
    pool: &Pool,
    headers: &[u8],
    send_stream: &mut H3SendStream,
    recv_stream: &mut H3RecvStream,
) -> bool {
    if let Err((status, msg)) = pool.resolve_tenant(headers) {
        pool.state
            .record_request_protocol(crate::k8s::RequestProtocol::H3);
        pool.state.record_status(status);
        recv_stream.stop_sending(Code::H3_MESSAGE_ERROR);
        send_simple_h3(send_stream, status, msg, pool.options.read_timeout)
            .await;
        return false;
    }
    send_continue_h3(send_stream, pool.options.read_timeout).await
}

async fn serve_stream(
    pool: Rc<Pool>,
    resolver: RequestResolver<h3_quinn::Connection, Bytes>,
    _active_guard: crate::k8s::InFlightGuard,
    _stream_guard: StreamCountGuard,
) {
    let read_deadline = tokio::time::Instant::now() + pool.options.read_timeout;
    let Ok(Ok((request, stream))) =
        tokio::time::timeout_at(read_deadline, resolver.resolve_request())
            .await
    else {
        return;
    };
    let (mut send_stream, mut recv_stream) = stream.split();
    let (parts, ()) = request.into_parts();
    let converted = match convert_request(&parts, pool.options.max_body) {
        Ok(converted) => converted,
        Err(status) => {
            pool.state
                .record_request_protocol(crate::k8s::RequestProtocol::H3);
            pool.state.record_status(status);
            recv_stream.stop_sending(Code::H3_MESSAGE_ERROR);
            send_simple_h3(
                &mut send_stream,
                status,
                imports::reason(status),
                pool.options.read_timeout,
            )
            .await;
            return;
        }
    };

    let body_mode = if converted.method == b"HEAD" {
        BodyMode::HeadOnly
    } else {
        BodyMode::WithBody
    };

    let mut out = Vec::with_capacity(4096);
    if should_stream_body(
        converted.content_length,
        converted.method,
        crate::STREAM_BODY_THRESHOLD,
    ) {
        serve_streamed_h3(
            &pool,
            &converted,
            send_stream,
            recv_stream,
            body_mode,
            read_deadline,
            &mut out,
        )
        .await;
        return;
    }

    if converted.expect_continue
        && !approve_buffered_continue_h3(
            &pool,
            &converted.headers,
            &mut send_stream,
            &mut recv_stream,
        )
        .await
    {
        return;
    }

    let body = match read_buffered_h3_body(
        &mut recv_stream,
        read_deadline,
        pool.options.max_body,
        converted.content_length,
    )
    .await
    {
        Ok(body) => body,
        Err(status) => {
            pool.state
                .record_request_protocol(crate::k8s::RequestProtocol::H3);
            pool.state.record_status(status);
            send_simple_h3(
                &mut send_stream,
                status,
                imports::reason(status),
                pool.options.read_timeout,
            )
            .await;
            return;
        }
    };

    let writer = ConnWriter::H3(Box::new(H3Responder::new(
        send_stream,
        pool.options.read_timeout,
        body_mode,
    )));
    let req = Request {
        method: converted.method,
        target: converted.target,
        headers: &converted.headers,
        body: &body,
    };
    let _ = pool.serve(&req, writer, &mut out).await;
}
