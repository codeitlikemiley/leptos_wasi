//! WASIX / Wasmer Edge HTTP/1.1 adapter for [`App`].
//!
//! Unlike `wasi:http` (Spin / Wasmtime) or Cloudflare Workers, WASIX exposes
//! POSIX TCP sockets (`std::net::TcpListener`) and threads directly inside the
//! guest. Wasmer Edge runs the compiled `wasm32-wasmer-wasi` binary with a
//! `PORT` environment variable and routes HTTP traffic straight to its socket.
//!
//! Enable the `wasix` Cargo feature (typically with `--no-default-features`)
//! and call [`serve`] (or [`App::handle_http`] directly in tests):
//!
//! ```rust,ignore
//! use leptos_wasi_lean::wasix::{WasixConfig, serve};
//!
//! fn main() -> std::io::Result<()> {
//!     serve(build_app, &WasixConfig::from_env())
//! }
//! ```

use crate::{
    App, Body, HTML, Mode, Reply, Rewrite, Scope, WorkerOverrides, forms,
    internal_error, page_body, refusal,
    request::{
        LazyWorkerHeaders, LimitedBodyStream, Refused, RefusedLatch,
        STREAM_BODY_THRESHOLD, WorkerRequestHeaders,
    },
};
use axum::body::Body as AxumBody;
use bytes::Bytes;
use futures::{Stream, StreamExt};
use http::{
    HeaderMap, HeaderName, HeaderValue, Method, Request, StatusCode, header,
};
use hydration_context::SsrSharedContext;
use leptos::prelude::*;
use leptos_router::location::RequestUrl;
use std::{
    cell::Cell,
    collections::VecDeque,
    fmt::Write as _,
    future::Future,
    io::{self, Read as _, Write as _},
    net::{TcpListener, TcpStream},
    pin::Pin,
    sync::{Arc, Condvar, Mutex, atomic::Ordering},
    task::{Context, Poll},
    thread,
    time::{Duration, Instant},
};

const DEFAULT_ADDR: &str = "0.0.0.0:8080";
const DEFAULT_MAX_CONNECTIONS: usize = 256;
const DEFAULT_MAX_HEADER_BYTES: usize = 32 * 1024;
const DEFAULT_HEADER_TIMEOUT: Duration = Duration::from_secs(10);
const READ_CHUNK_SIZE: usize = 8 * 1024;

// `wasm32-wasmer-wasi` sets `target_os = "wasi"` with `target_env = ""`, so
// `getrandom` 0.3/0.4 require `RUSTFLAGS='--cfg getrandom_backend="custom"'`.
// Provide `__getrandom_v03_custom` backed by WASI's `random_get` import so
// WASIX apps (and `nonce` / `HashMap`) work out of the box.
#[cfg(all(
    target_arch = "wasm32",
    target_vendor = "wasmer",
    getrandom_backend = "custom"
))]
mod wasix_random {
    use core::num::NonZeroI32;

    #[link(wasm_import_module = "wasi_snapshot_preview1")]
    unsafe extern "C" {
        fn random_get(buf: *mut u8, len: usize) -> i32;
    }

    #[unsafe(no_mangle)]
    unsafe extern "Rust" fn __getrandom_v03_custom(
        dest: *mut u8,
        len: usize,
    ) -> Result<(), NonZeroI32> {
        // SAFETY: `getrandom` passes a valid writable buffer `(dest, len)`
        // for the duration of the call, and `wasi_snapshot_preview1::random_get`
        // writes up to `len` random bytes into `dest`.
        let code = unsafe { random_get(dest, len) };
        match code {
            0 => Ok(()),
            c => Err(NonZeroI32::new(-c).unwrap_or(NonZeroI32::MIN)),
        }
    }
}

thread_local! {
    static SPAWNER_INIT: Cell<bool> = const { Cell::new(false) };
}

fn ensure_spawner() {
    SPAWNER_INIT.with(|init| {
        if !init.get() {
            let _ = any_spawner::Executor::init_futures_executor();
            init.set(true);
        }
    });
}

fn block_on_local<F: Future>(future: F) -> F::Output {
    struct ThreadWaker(thread::Thread);
    impl futures::task::ArcWake for ThreadWaker {
        fn wake_by_ref(arc_self: &Arc<Self>) {
            arc_self.0.unpark();
        }
    }

    ensure_spawner();
    let waker = futures::task::waker(Arc::new(ThreadWaker(thread::current())));
    let mut cx = Context::from_waker(&waker);
    let mut future = Box::pin(future);
    loop {
        if let Poll::Ready(out) = future.as_mut().poll(&mut cx) {
            return out;
        }
        any_spawner::Executor::poll_local();
        if let Poll::Ready(out) = future.as_mut().poll(&mut cx) {
            return out;
        }
        thread::park_timeout(Duration::from_millis(1));
    }
}

/// Configuration for the WASIX / Wasmer Edge HTTP/1.1 server.
#[derive(Clone, Debug)]
pub struct WasixConfig {
    /// Socket address to bind (default: `0.0.0.0:${PORT:-8080}`).
    pub addr: String,
    /// Maximum concurrent keep-alive connections (default: `256`).
    pub max_connections: usize,
    /// Maximum HTTP request header block size in bytes (default: 32 KiB).
    pub max_header_bytes: usize,
    /// Overall deadline to receive a complete HTTP header block once the first
    /// byte arrives (default: 10s). Prevents slow-header attacks.
    pub header_timeout: Option<Duration>,
    /// Per-read socket timeout (default: 30s).
    pub read_timeout: Option<Duration>,
    /// Per-write socket timeout (default: 30s).
    pub write_timeout: Option<Duration>,
}

impl Default for WasixConfig {
    fn default() -> Self {
        Self {
            addr: String::from(DEFAULT_ADDR),
            max_connections: DEFAULT_MAX_CONNECTIONS,
            max_header_bytes: DEFAULT_MAX_HEADER_BYTES,
            header_timeout: Some(DEFAULT_HEADER_TIMEOUT),
            read_timeout: Some(Duration::from_secs(30)),
            write_timeout: Some(Duration::from_secs(30)),
        }
    }
}

impl WasixConfig {
    /// Builds configuration from Wasmer Edge / standard environment variables:
    ///
    /// - `ADDR`: full bind address (e.g. `0.0.0.0:8080`), takes precedence over `PORT`.
    /// - `PORT`: port to bind on `0.0.0.0:<PORT>` (set automatically by Wasmer Edge).
    /// - `WASIX_MAX_CONNECTIONS`: maximum concurrent connections (minimum `1`, default `256`).
    pub fn from_env() -> Self {
        let mut config = Self::default();
        if let Ok(addr) = std::env::var("ADDR")
            && !addr.is_empty()
        {
            config.addr = addr;
        } else if let Ok(port) = std::env::var("PORT")
            && !port.is_empty()
        {
            config.addr = format!("0.0.0.0:{port}");
        }
        if let Ok(raw) = std::env::var("WASIX_MAX_CONNECTIONS")
            && let Ok(parsed) = raw.parse::<usize>()
        {
            config.max_connections = parsed.max(1);
        }
        config
    }

    /// Overrides the bind address.
    #[must_use]
    pub fn with_addr(mut self, addr: impl Into<String>) -> Self {
        self.addr = addr.into();
        self
    }

    /// Overrides the maximum concurrent connection limit (clamped to at least `1`).
    #[must_use]
    pub fn with_max_connections(mut self, max_connections: usize) -> Self {
        self.max_connections = max_connections.max(1);
        self
    }

    /// Overrides the maximum allowed request header size in bytes.
    #[must_use]
    pub fn with_max_header_bytes(mut self, max_header_bytes: usize) -> Self {
        self.max_header_bytes = max_header_bytes.max(1024);
        self
    }

    /// Overrides the overall deadline for receiving a complete request header
    /// block once bytes start arriving.
    #[must_use]
    pub fn with_header_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.header_timeout = timeout;
        self
    }
}

struct PoolState {
    queue: VecDeque<TcpStream>,
    idle: usize,
    total: usize,
}

enum Dispatch {
    /// Delivered to an already-running idle worker via the queue.
    Queued,
    /// Caller must spawn a new worker and pass `stream` directly to it (never
    /// queued, so a spawn failure closes the socket instead of stranding it).
    Spawn(TcpStream),
}

struct WorkerPool {
    state: Mutex<PoolState>,
    has_work: Condvar,
    has_slot: Condvar,
    max_workers: usize,
}

impl WorkerPool {
    fn new(max_workers: usize) -> Self {
        Self {
            state: Mutex::new(PoolState {
                queue: VecDeque::new(),
                idle: 0,
                total: 0,
            }),
            has_work: Condvar::new(),
            has_slot: Condvar::new(),
            max_workers: max_workers.max(1),
        }
    }

    fn wait_for_capacity(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while state.idle <= state.queue.len()
            && (state.total >= self.max_workers
                || state.queue.len() >= self.max_workers)
        {
            state = self
                .has_slot
                .wait(state)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    /// Assigns `stream` to an existing idle worker (via the queue) or reserves
    /// a new worker slot and returns `Dispatch::Spawn(stream)`.
    fn dispatch(&self, stream: TcpStream) -> Dispatch {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.idle > state.queue.len() {
            state.queue.push_back(stream);
            self.has_work.notify_one();
            Dispatch::Queued
        } else if state.total < self.max_workers {
            state.total += 1;
            Dispatch::Spawn(stream)
        } else {
            state.queue.push_back(stream);
            self.has_work.notify_one();
            Dispatch::Queued
        }
    }

    fn next_stream(&self) -> TcpStream {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            if let Some(stream) = state.queue.pop_front() {
                return stream;
            }
            state.idle += 1;
            self.has_slot.notify_one();
            state = self
                .has_work
                .wait(state)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.idle -= 1;
        }
    }

    fn release_worker(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.total = state.total.saturating_sub(1);
        self.has_slot.notify_one();
    }
}

struct WorkerGuard(Arc<WorkerPool>);

impl Drop for WorkerGuard {
    fn drop(&mut self) {
        self.0.release_worker();
    }
}

/// Runs a lean HTTP/1.1 keep-alive server for `app_factory` on `config.addr`.
///
/// Each accepted connection runs in its own bounded worker thread with a
/// dedicated [`App`] instance, avoiding cross-thread locks on the request hot
/// path while supporting concurrent keep-alive clients.
///
/// # Errors
///
/// Returns an [`io::Error`] if binding the [`TcpListener`] fails.
pub fn serve<F>(app_factory: F, config: &WasixConfig) -> io::Result<()>
where
    F: Fn() -> App + Send + Sync + 'static,
{
    let listener = TcpListener::bind(&config.addr)?;
    serve_listener(&listener, app_factory, config)
}

/// Serves an already-bound [`TcpListener`] using `app_factory` and `config`.
///
/// # Errors
///
/// Returns an [`io::Error`] only if initial setup fails; per-connection accept
/// and thread-spawn errors are handled by retrying after a short backoff.
pub fn serve_listener<F>(
    listener: &TcpListener,
    app_factory: F,
    config: &WasixConfig,
) -> io::Result<()>
where
    F: Fn() -> App + Send + Sync + 'static,
{
    let pool = Arc::new(WorkerPool::new(config.max_connections));
    let factory = Arc::new(app_factory);
    loop {
        pool.wait_for_capacity();
        match listener.accept() {
            Ok((stream, _peer)) => {
                let _ = stream.set_nodelay(true);
                let _ = stream.set_read_timeout(config.read_timeout);
                let _ = stream.set_write_timeout(config.write_timeout);
                if let Dispatch::Spawn(initial_stream) = pool.dispatch(stream) {
                    let pool_ref = Arc::clone(&pool);
                    let factory = Arc::clone(&factory);
                    let worker_cfg = config.clone();
                    if thread::Builder::new()
                        .spawn(move || {
                            let _guard = WorkerGuard(Arc::clone(&pool_ref));
                            ensure_spawner();
                            let app = factory();
                            let mut read_buf =
                                Vec::with_capacity(READ_CHUNK_SIZE);
                            let mut write_buf =
                                Vec::with_capacity(READ_CHUNK_SIZE);
                            let mut first = Some(initial_stream);
                            loop {
                                let conn = first
                                    .take()
                                    .unwrap_or_else(|| pool_ref.next_stream());
                                handle_connection(
                                    conn,
                                    &app,
                                    &worker_cfg,
                                    &mut read_buf,
                                    &mut write_buf,
                                );
                            }
                        })
                        .is_err()
                    {
                        pool.release_worker();
                        thread::sleep(Duration::from_millis(5));
                    }
                }
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => {
                thread::sleep(Duration::from_millis(5));
            }
        }
    }
}

/// Handles one HTTP/1.1 connection until EOF, error, or `Connection: close`.
pub(crate) fn handle_connection(
    mut stream: TcpStream,
    app: &App,
    config: &WasixConfig,
    buf: &mut Vec<u8>,
    out: &mut Vec<u8>,
) {
    buf.clear();
    let mut tmp = [0u8; READ_CHUNK_SIZE];
    loop {
        let parsed = match read_request(&mut stream, buf, &mut tmp, config, app)
        {
            Ok(Some(req)) => req,
            Ok(None) => return,
            Err(err) => {
                let (status, msg) = err.to_status_message();
                let reply = Reply::text(msg).with_status(status);
                let _ = write_reply(
                    &mut stream,
                    reply,
                    HttpVersion::Http11,
                    BodyMode::Send,
                    ConnMode::Close,
                    out,
                );
                return;
            }
        };

        let body_mode = if parsed.method == Method::HEAD {
            BodyMode::HeadOnly
        } else {
            BodyMode::Send
        };
        let mut conn_mode = if parsed.keep_alive {
            ConnMode::KeepAlive
        } else {
            ConnMode::Close
        };
        let stream_state = match &parsed.body {
            ParsedBody::Buffered(_) => None,
            ParsedBody::Stream { eof, leftover, .. } => {
                Some((Arc::clone(eof), Arc::clone(leftover)))
            }
        };
        let reply = app.handle_http_body(
            parsed.method,
            &parsed.target,
            parsed.headers,
            parsed.body,
            || {},
        );
        if let Some((eof, leftover)) = stream_state {
            if eof.load(Ordering::Acquire) {
                let mut rest = leftover
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if !rest.is_empty() {
                    buf.extend_from_slice(&rest);
                    rest.clear();
                }
            } else {
                // Handler returned without draining the streaming body: close
                // the socket so unread body bytes can never be parsed as the
                // next keep-alive request.
                conn_mode = ConnMode::Close;
            }
        }
        let written = write_reply(
            &mut stream,
            reply,
            parsed.version,
            body_mode,
            conn_mode,
            out,
        );
        let Ok(final_conn) = written else {
            return;
        };
        if matches!(final_conn, ConnMode::Close) {
            return;
        }
    }
}

enum ParsedBody {
    Buffered(Bytes),
    Stream {
        body: AxumBody,
        latch: RefusedLatch,
        eof: Arc<std::sync::atomic::AtomicBool>,
        leftover: Arc<Mutex<Vec<u8>>>,
    },
}

struct ParsedRequest {
    method: Method,
    target: String,
    version: HttpVersion,
    headers: HeaderMap,
    body: ParsedBody,
    keep_alive: bool,
}

#[derive(Clone, Copy)]
enum HttpVersion {
    Http10,
    Http11,
}

enum ParseError {
    BadRequest(&'static str),
    HeadersTooLarge,
    ExpectationFailed,
    Refused(Refused),
}

impl ParseError {
    fn to_status_message(&self) -> (StatusCode, &'static str) {
        match self {
            Self::BadRequest(msg) => (StatusCode::BAD_REQUEST, msg),
            Self::HeadersTooLarge => (
                StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE,
                "Request headers too large",
            ),
            Self::ExpectationFailed => {
                (StatusCode::EXPECTATION_FAILED, "Expectation failed")
            }
            Self::Refused(refused) => (
                refused.status(),
                match refused {
                    Refused::BadLength => "Invalid Content-Length",
                    Refused::TooLarge => "Request body too large",
                    Refused::TimedOut => "Request timed out",
                    Refused::Failed => "Request body could not be read",
                },
            ),
        }
    }
}

#[derive(Clone, Copy)]
enum BodyMode {
    Send,
    HeadOnly,
}

#[derive(Clone, Copy)]
enum ConnMode {
    KeepAlive,
    Close,
}

struct ParsedHeaders {
    headers: HeaderMap,
    has_chunked: bool,
    expect_continue: bool,
    conn_hint: Option<ConnMode>,
}

fn parse_headers<'a>(
    lines: impl Iterator<Item = &'a str>,
) -> Result<ParsedHeaders, ParseError> {
    let mut headers = HeaderMap::new();
    let mut has_chunked = false;
    let mut expect_continue = false;
    let mut conn_hint = None;

    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Some((name_raw, value_raw)) = line.split_once(':') else {
            return Err(ParseError::BadRequest("Malformed header line"));
        };
        let name = HeaderName::from_bytes(name_raw.trim().as_bytes())
            .map_err(|_| ParseError::BadRequest("Invalid header name"))?;
        let trimmed = value_raw.trim();
        let value = HeaderValue::from_str(trimmed)
            .map_err(|_| ParseError::BadRequest("Invalid header value"))?;

        if name == header::TRANSFER_ENCODING {
            if trimmed
                .split(',')
                .any(|tok| tok.trim().eq_ignore_ascii_case("chunked"))
            {
                has_chunked = true;
            }
        } else if name == header::EXPECT {
            if trimmed.eq_ignore_ascii_case("100-continue") {
                expect_continue = true;
            } else {
                return Err(ParseError::ExpectationFailed);
            }
        } else if name == header::CONNECTION {
            for token in trimmed.split(',') {
                let token = token.trim();
                if token.eq_ignore_ascii_case("close") {
                    conn_hint = Some(ConnMode::Close);
                } else if token.eq_ignore_ascii_case("keep-alive")
                    && !matches!(conn_hint, Some(ConnMode::Close))
                {
                    conn_hint = Some(ConnMode::KeepAlive);
                }
            }
        }
        headers.append(name, value);
    }

    Ok(ParsedHeaders {
        headers,
        has_chunked,
        expect_continue,
        conn_hint,
    })
}

fn apply_deadline_timeout(
    stream: &TcpStream,
    deadline: Instant,
    base_timeout: Option<Duration>,
    timeout_overridden: &mut bool,
) -> Result<(), ParseError> {
    let Some(remaining) = deadline.checked_duration_since(Instant::now())
    else {
        return Err(ParseError::Refused(Refused::TimedOut));
    };
    if remaining.is_zero() {
        return Err(ParseError::Refused(Refused::TimedOut));
    }
    let effective = match base_timeout {
        Some(base) => remaining.min(base),
        None => remaining,
    };
    let _ = stream.set_read_timeout(Some(effective));
    *timeout_overridden = true;
    Ok(())
}

fn read_header_block(
    stream: &mut TcpStream,
    buf: &mut Vec<u8>,
    tmp: &mut [u8],
    config: &WasixConfig,
) -> Result<Option<usize>, ParseError> {
    let header_budget = config.header_timeout.or(config.read_timeout);
    let mut deadline =
        (!buf.is_empty()).then(|| header_budget.map(|d| Instant::now() + d));
    let mut timeout_overridden = false;

    let res = loop {
        if let Some(pos) = find_header_end(buf) {
            break Ok(Some(pos));
        }
        if buf.len() > config.max_header_bytes {
            break Err(ParseError::HeadersTooLarge);
        }
        if let Some(Some(dl)) = deadline
            && let Err(err) = apply_deadline_timeout(
                stream,
                dl,
                config.read_timeout,
                &mut timeout_overridden,
            )
        {
            break Err(err);
        }
        match stream.read(tmp) {
            Ok(0) => {
                if buf.is_empty() {
                    break Ok(None);
                }
                break Err(ParseError::BadRequest("Incomplete HTTP request"));
            }
            Ok(n) => {
                buf.extend_from_slice(&tmp[..n]);
                if let Some(pos) = find_header_end(buf) {
                    break Ok(Some(pos));
                }
                if buf.len() > config.max_header_bytes {
                    break Err(ParseError::HeadersTooLarge);
                }
                if deadline.is_none() {
                    deadline = Some(header_budget.map(|d| Instant::now() + d));
                }
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) =>
            {
                if buf.is_empty() {
                    break Ok(None);
                }
                break Err(ParseError::Refused(Refused::TimedOut));
            }
            Err(_) => break Ok(None),
        }
    };

    if timeout_overridden {
        let _ = stream.set_read_timeout(config.read_timeout);
    }
    res
}

fn normalize_target(raw: &str) -> Result<String, ParseError> {
    if raw.starts_with('/') || raw == "*" {
        return Ok(raw.to_owned());
    }
    let uri: http::Uri = raw
        .parse()
        .map_err(|_| ParseError::BadRequest("Invalid request target"))?;
    if uri.scheme().is_some() {
        let pq = uri
            .path_and_query()
            .map_or("/", http::uri::PathAndQuery::as_str);
        return Ok(pq.to_owned());
    }
    Err(ParseError::BadRequest("Invalid request target"))
}

fn read_request(
    stream: &mut TcpStream,
    buf: &mut Vec<u8>,
    tmp: &mut [u8],
    config: &WasixConfig,
    app: &App,
) -> Result<Option<ParsedRequest>, ParseError> {
    let Some(header_end) = read_header_block(stream, buf, tmp, config)? else {
        return Ok(None);
    };

    if header_end > config.max_header_bytes {
        return Err(ParseError::HeadersTooLarge);
    }

    let head = std::str::from_utf8(&buf[..header_end])
        .map_err(|_| ParseError::BadRequest("Invalid UTF-8 in headers"))?;
    let mut lines = head.split("\r\n");
    let request_line = lines
        .next()
        .ok_or(ParseError::BadRequest("Missing request line"))?;
    let mut parts = request_line.split(' ');
    let method_str = parts
        .next()
        .ok_or(ParseError::BadRequest("Missing HTTP method"))?;
    let target_str = parts
        .next()
        .ok_or(ParseError::BadRequest("Missing request target"))?;
    let version_str = parts
        .next()
        .ok_or(ParseError::BadRequest("Missing HTTP version"))?;
    if parts.next().is_some() {
        return Err(ParseError::BadRequest("Malformed request line"));
    }

    let version = match version_str {
        "HTTP/1.1" => HttpVersion::Http11,
        "HTTP/1.0" => HttpVersion::Http10,
        _ => return Err(ParseError::BadRequest("Unsupported HTTP version")),
    };
    let method = Method::from_bytes(method_str.as_bytes())
        .map_err(|_| ParseError::BadRequest("Invalid HTTP method"))?;
    let target = normalize_target(target_str)?;

    let parsed_headers = parse_headers(lines)?;
    let declared = crate::request::content_length(&parsed_headers.headers)
        .map_err(ParseError::Refused)?;
    if parsed_headers.has_chunked && declared.is_some() {
        return Err(ParseError::BadRequest(
            "Conflicting Content-Length and Transfer-Encoding",
        ));
    }

    let body_len = match declared {
        Some(len) => usize::try_from(len)
            .map_err(|_| ParseError::Refused(Refused::TooLarge))?,
        None => 0,
    };
    if body_len > app.body.max_bytes {
        return Err(ParseError::Refused(Refused::TooLarge));
    }

    let body_start = header_end + 4;
    let should_stream =
        parsed_headers.has_chunked || body_len > STREAM_BODY_THRESHOLD;

    if parsed_headers.expect_continue
        && matches!(version, HttpVersion::Http11)
        && (parsed_headers.has_chunked
            || (body_len > 0
                && buf.len() < body_start.saturating_add(body_len)))
    {
        stream
            .write_all(b"HTTP/1.1 100 Continue\r\n\r\n")
            .and_then(|()| stream.flush())
            .map_err(|_| ParseError::Refused(Refused::Failed))?;
    }

    let body = if should_stream {
        let initial = buf[body_start..].to_vec();
        buf.clear();
        let mode = if parsed_headers.has_chunked {
            TcpBodyMode::Chunked(ChunkedState::SizeLine)
        } else {
            TcpBodyMode::Fixed {
                remaining: body_len,
            }
        };
        build_streaming_body(stream, initial, mode, config, app)?
    } else {
        let bytes = read_exact_body(
            stream,
            buf,
            tmp,
            body_start,
            body_len,
            app.body.timeout,
            config.read_timeout,
        )?;
        ParsedBody::Buffered(bytes)
    };

    let keep_alive = match parsed_headers.conn_hint {
        Some(ConnMode::Close) => false,
        Some(ConnMode::KeepAlive) => true,
        None => matches!(version, HttpVersion::Http11),
    };

    Ok(Some(ParsedRequest {
        method,
        target,
        version,
        headers: parsed_headers.headers,
        body,
        keep_alive,
    }))
}

fn build_streaming_body(
    stream: &TcpStream,
    initial: Vec<u8>,
    mode: TcpBodyMode,
    config: &WasixConfig,
    app: &App,
) -> Result<ParsedBody, ParseError> {
    let cloned = stream
        .try_clone()
        .map_err(|_| ParseError::Refused(Refused::Failed))?;
    let latch = RefusedLatch::new();
    let eof = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let leftover = Arc::new(Mutex::new(Vec::new()));
    let tcp_stream = TcpBodyStream {
        stream: cloned,
        buf: initial,
        mode,
        deadline: app.body.timeout.map(|d| Instant::now() + d),
        base_read_timeout: config.read_timeout,
        timeout_overridden: false,
        max_trailer_bytes: config.max_header_bytes,
        leftover: Arc::clone(&leftover),
        done: false,
    };
    let limited = LimitedBodyStream::new(
        tcp_stream,
        app.body.max_bytes,
        latch.clone(),
        Arc::clone(&eof),
    );
    Ok(ParsedBody::Stream {
        body: AxumBody::from_stream(limited),
        latch,
        eof,
        leftover,
    })
}

const MAX_CHUNK_LINE_BYTES: usize = 1024;
const STREAM_CHUNK_BYTES: usize = 64 * 1024;

enum ChunkedState {
    SizeLine,
    Data { remaining: usize },
    DataCrlf,
    Trailers { seen_bytes: usize },
}

enum TcpBodyMode {
    Fixed { remaining: usize },
    Chunked(ChunkedState),
}

struct TcpBodyStream {
    stream: TcpStream,
    buf: Vec<u8>,
    mode: TcpBodyMode,
    deadline: Option<Instant>,
    base_read_timeout: Option<Duration>,
    timeout_overridden: bool,
    max_trailer_bytes: usize,
    leftover: Arc<Mutex<Vec<u8>>>,
    done: bool,
}

impl Drop for TcpBodyStream {
    fn drop(&mut self) {
        if self.timeout_overridden {
            let _ = self.stream.set_read_timeout(self.base_read_timeout);
        }
    }
}

fn read_more_into(
    stream: &mut TcpStream,
    buf: &mut Vec<u8>,
    deadline: Option<Instant>,
    base_read_timeout: Option<Duration>,
    timeout_overridden: &mut bool,
) -> Result<(), Refused> {
    if let Some(dl) = deadline
        && let Err(err) = apply_deadline_timeout(
            stream,
            dl,
            base_read_timeout,
            timeout_overridden,
        )
    {
        return Err(match err {
            ParseError::Refused(r) => r,
            _ => Refused::TimedOut,
        });
    }
    let mut tmp = [0u8; 16 * 1024];
    loop {
        match stream.read(&mut tmp) {
            Ok(0) => return Err(Refused::Failed),
            Ok(n) => {
                buf.extend_from_slice(&tmp[..n]);
                return Ok(());
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) =>
            {
                return Err(Refused::TimedOut);
            }
            Err(_) => return Err(Refused::Failed),
        }
    }
}

impl TcpBodyStream {
    fn finish_eof(&mut self) {
        self.done = true;
        if !self.buf.is_empty() {
            let mut slot = self
                .leftover
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            slot.extend_from_slice(&self.buf);
            self.buf.clear();
        }
    }

    fn fill(&mut self) -> Result<(), Refused> {
        read_more_into(
            &mut self.stream,
            &mut self.buf,
            self.deadline,
            self.base_read_timeout,
            &mut self.timeout_overridden,
        )
    }

    fn take_data(&mut self, remaining: usize) -> Result<Bytes, Refused> {
        if self.buf.is_empty() {
            self.fill()?;
        }
        let take = self.buf.len().min(remaining).min(STREAM_CHUNK_BYTES);
        let chunk = Bytes::copy_from_slice(&self.buf[..take]);
        self.buf.drain(..take);
        Ok(chunk)
    }

    fn next_chunk(&mut self) -> Option<Result<Bytes, Refused>> {
        if self.done {
            return None;
        }
        loop {
            let step = match self.mode {
                TcpBodyMode::Fixed { remaining } => {
                    if remaining == 0 {
                        self.finish_eof();
                        return None;
                    }
                    let chunk = match self.take_data(remaining) {
                        Ok(chunk) => chunk,
                        Err(err) => {
                            self.done = true;
                            return Some(Err(err));
                        }
                    };
                    let left = remaining - chunk.len();
                    self.mode = TcpBodyMode::Fixed { remaining: left };
                    if left == 0 {
                        self.finish_eof();
                    }
                    return Some(Ok(chunk));
                }
                TcpBodyMode::Chunked(ChunkedState::SizeLine) => {
                    self.chunk_size_step()
                }
                TcpBodyMode::Chunked(ChunkedState::Data { remaining }) => {
                    let chunk = match self.take_data(remaining) {
                        Ok(chunk) => chunk,
                        Err(err) => {
                            self.done = true;
                            return Some(Err(err));
                        }
                    };
                    let left = remaining - chunk.len();
                    self.mode = TcpBodyMode::Chunked(if left == 0 {
                        ChunkedState::DataCrlf
                    } else {
                        ChunkedState::Data { remaining: left }
                    });
                    return Some(Ok(chunk));
                }
                TcpBodyMode::Chunked(ChunkedState::DataCrlf) => {
                    self.data_crlf_step()
                }
                TcpBodyMode::Chunked(ChunkedState::Trailers { seen_bytes }) => {
                    self.trailer_step(seen_bytes)
                }
            };
            match step {
                Ok(true) => {}
                Ok(false) => {
                    self.finish_eof();
                    return None;
                }
                Err(err) => {
                    self.done = true;
                    return Some(Err(err));
                }
            }
        }
    }

    fn chunk_size_step(&mut self) -> Result<bool, Refused> {
        let Some(crlf) = memchr::memmem::find(&self.buf, b"\r\n") else {
            if self.buf.len() > MAX_CHUNK_LINE_BYTES {
                return Err(Refused::BadLength);
            }
            self.fill()?;
            return Ok(true);
        };
        let size = parse_chunk_size_line(&self.buf, crlf)?;
        self.buf.drain(..crlf + 2);
        self.mode = TcpBodyMode::Chunked(if size == 0 {
            ChunkedState::Trailers { seen_bytes: 0 }
        } else {
            ChunkedState::Data { remaining: size }
        });
        Ok(true)
    }

    fn data_crlf_step(&mut self) -> Result<bool, Refused> {
        while self.buf.len() < 2 {
            self.fill()?;
        }
        if &self.buf[..2] != b"\r\n" {
            return Err(Refused::BadLength);
        }
        self.buf.drain(..2);
        self.mode = TcpBodyMode::Chunked(ChunkedState::SizeLine);
        Ok(true)
    }

    /// Returns `Ok(false)` once the final empty trailer line is consumed.
    fn trailer_step(&mut self, seen_bytes: usize) -> Result<bool, Refused> {
        let Some(crlf) = memchr::memmem::find(&self.buf, b"\r\n") else {
            if seen_bytes.saturating_add(self.buf.len())
                > self.max_trailer_bytes
            {
                return Err(Refused::BadLength);
            }
            self.fill()?;
            return Ok(true);
        };
        let seen = seen_bytes.saturating_add(crlf + 2);
        if seen > self.max_trailer_bytes {
            return Err(Refused::BadLength);
        }
        self.buf.drain(..crlf + 2);
        if crlf == 0 {
            return Ok(false);
        }
        self.mode =
            TcpBodyMode::Chunked(ChunkedState::Trailers { seen_bytes: seen });
        Ok(true)
    }
}

fn parse_chunk_size_line(buf: &[u8], crlf: usize) -> Result<usize, Refused> {
    if crlf > MAX_CHUNK_LINE_BYTES {
        return Err(Refused::BadLength);
    }
    let line = &buf[..crlf];
    let size_part = line
        .split(|b| *b == b';')
        .next()
        .unwrap_or(line)
        .trim_ascii();
    let size_str =
        std::str::from_utf8(size_part).map_err(|_| Refused::BadLength)?;
    if size_str.is_empty() || !size_str.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Refused::BadLength);
    }
    usize::from_str_radix(size_str, 16).map_err(|_| Refused::TooLarge)
}

impl Stream for TcpBodyStream {
    type Item = Result<Bytes, Refused>;

    fn poll_next(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
    ) -> Poll<Option<Self::Item>> {
        Poll::Ready(self.as_mut().get_mut().next_chunk())
    }
}

fn read_exact_body(
    stream: &mut TcpStream,
    buf: &mut Vec<u8>,
    tmp: &mut [u8],
    body_start: usize,
    body_len: usize,
    body_timeout: Option<Duration>,
    base_read_timeout: Option<Duration>,
) -> Result<Bytes, ParseError> {
    let total_needed = body_start
        .checked_add(body_len)
        .ok_or(ParseError::Refused(Refused::TooLarge))?;
    if buf.len() < total_needed {
        let deadline = body_timeout.map(|d| Instant::now() + d);
        let mut timeout_overridden = false;
        let res = loop {
            if buf.len() >= total_needed {
                break Ok(());
            }
            if let Some(dl) = deadline
                && let Err(err) = apply_deadline_timeout(
                    stream,
                    dl,
                    base_read_timeout,
                    &mut timeout_overridden,
                )
            {
                break Err(err);
            }
            match stream.read(tmp) {
                Ok(0) => break Err(ParseError::Refused(Refused::Failed)),
                Ok(n) => buf.extend_from_slice(&tmp[..n]),
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                    ) =>
                {
                    break Err(ParseError::Refused(Refused::TimedOut));
                }
                Err(_) => break Err(ParseError::Refused(Refused::Failed)),
            }
        };
        if timeout_overridden {
            let _ = stream.set_read_timeout(base_read_timeout);
        }
        res?;
    }
    let body = if body_len == 0 {
        Bytes::new()
    } else {
        Bytes::copy_from_slice(&buf[body_start..total_needed])
    };
    buf.drain(..total_needed);
    Ok(body)
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    memchr::memmem::find(buf, b"\r\n\r\n")
}

fn write_reply(
    stream: &mut TcpStream,
    reply: Reply,
    version: HttpVersion,
    body_mode: BodyMode,
    conn_mode: ConnMode,
    out: &mut Vec<u8>,
) -> io::Result<ConnMode> {
    let reason = reply.status.canonical_reason().unwrap_or("");
    let conn_header = match conn_mode {
        ConnMode::Close => "close",
        ConnMode::KeepAlive => "keep-alive",
    };

    match reply.body {
        Body::Full(body) => {
            out.clear();
            let _ = write!(
                header_writer(out),
                "HTTP/1.1 {} {}\r\n",
                reply.status.as_u16(),
                reason
            );
            let mut has_length = false;
            let mut has_conn = false;
            for (name, value) in &reply.headers {
                if name == header::CONTENT_LENGTH {
                    has_length = true;
                } else if name == header::CONNECTION {
                    has_conn = true;
                }
                out.extend_from_slice(name.as_str().as_bytes());
                out.extend_from_slice(b": ");
                out.extend_from_slice(value.as_bytes());
                out.extend_from_slice(b"\r\n");
            }
            let omit_length = reply.status == StatusCode::NOT_MODIFIED
                || reply.status == StatusCode::NO_CONTENT
                || reply.status.is_informational();
            if !has_length && !omit_length {
                let _ = write!(
                    header_writer(out),
                    "content-length: {}\r\n",
                    body.len()
                );
            }
            if !has_conn {
                out.extend_from_slice(b"connection: ");
                out.extend_from_slice(conn_header.as_bytes());
                out.extend_from_slice(b"\r\n");
            }
            out.extend_from_slice(b"\r\n");
            if matches!(body_mode, BodyMode::Send) && !body.is_empty() {
                out.extend_from_slice(&body);
            }
            stream.write_all(out)?;
            Ok(conn_mode)
        }
        Body::Stream(body_stream) => write_stream_reply(
            stream,
            reply.status,
            &reply.headers,
            body_stream,
            version,
            body_mode,
            conn_mode,
            out,
        ),
    }
}

#[expect(clippy::too_many_arguments, reason = "internal streaming HTTP writer")]
fn write_stream_reply(
    stream: &mut TcpStream,
    status: StatusCode,
    headers: &HeaderMap,
    mut body_stream: Pin<Box<dyn Stream<Item = Bytes> + 'static>>,
    version: HttpVersion,
    body_mode: BodyMode,
    conn_mode: ConnMode,
    out: &mut Vec<u8>,
) -> io::Result<ConnMode> {
    let reason = status.canonical_reason().unwrap_or("");
    let chunked = matches!(version, HttpVersion::Http11);
    let effective_conn = if chunked { conn_mode } else { ConnMode::Close };
    let effective_conn_hdr = match effective_conn {
        ConnMode::Close => "close",
        ConnMode::KeepAlive => "keep-alive",
    };
    out.clear();
    let _ = write!(
        header_writer(out),
        "HTTP/1.1 {} {}\r\n",
        status.as_u16(),
        reason
    );
    let mut has_conn = false;
    for (name, value) in headers {
        if name == header::CONTENT_LENGTH || name == header::TRANSFER_ENCODING {
            continue;
        }
        if name == header::CONNECTION {
            has_conn = true;
        }
        out.extend_from_slice(name.as_str().as_bytes());
        out.extend_from_slice(b": ");
        out.extend_from_slice(value.as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    if chunked {
        out.extend_from_slice(b"transfer-encoding: chunked\r\n");
    }
    if !has_conn {
        out.extend_from_slice(b"connection: ");
        out.extend_from_slice(effective_conn_hdr.as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"\r\n");
    stream.write_all(out)?;
    stream.flush()?;

    if matches!(body_mode, BodyMode::HeadOnly) {
        return Ok(effective_conn);
    }

    while let Some(chunk) = block_on_local(body_stream.next()) {
        if chunk.is_empty() {
            continue;
        }
        if chunked {
            out.clear();
            let _ = write!(header_writer(out), "{:x}\r\n", chunk.len());
            out.extend_from_slice(&chunk);
            out.extend_from_slice(b"\r\n");
            stream.write_all(out)?;
        } else {
            stream.write_all(&chunk)?;
        }
        stream.flush()?;
    }
    if chunked {
        stream.write_all(b"0\r\n\r\n")?;
        stream.flush()?;
    }
    Ok(effective_conn)
}

struct VecFmt<'a>(&'a mut Vec<u8>);

fn header_writer(buf: &mut Vec<u8>) -> VecFmt<'_> {
    VecFmt(buf)
}

impl std::fmt::Write for VecFmt<'_> {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        self.0.extend_from_slice(s.as_bytes());
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum PageNav {
    Full,
    #[cfg(feature = "islands-router")]
    IslandsRouter,
}

struct OwnerFuture<F> {
    owner: Owner,
    future: Pin<Box<F>>,
}

impl<F: Future> OwnerFuture<F> {
    fn new(owner: &Owner, future: F) -> Self {
        Self {
            owner: owner.clone(),
            future: Box::pin(future),
        }
    }
}

impl<F: Future> Future for OwnerFuture<F> {
    type Output = F::Output;

    fn poll(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Self::Output> {
        let owner = self.owner.clone();
        owner.with(|| self.future.as_mut().poll(cx))
    }
}

fn new_ssr_scope() -> Scope {
    Scope {
        owner: Owner::new_root(Some(Arc::new(SsrSharedContext::new()))),
    }
}

#[cfg(feature = "nonce")]
fn provide_page_nonce(
    nonces: Option<crate::Nonces>,
    slot: Option<usize>,
) -> (Option<HeaderValue>, Option<String>) {
    let (Some(nonces), None) = (nonces, slot) else {
        return (None, None);
    };
    let nonce = leptos::nonce::Nonce::new();
    let policy = if let crate::Nonces::Csp(template) = nonces {
        HeaderValue::from_str(&template.replace("{nonce}", &nonce)).ok()
    } else {
        None
    };
    let page_nonce = Some(nonce.to_string());
    provide_context(nonce);
    (policy, page_nonce)
}

fn build_rewrite(
    split: Option<&crate::Split>,
    prefetch: Option<leptos::PrefetchLazyFn>,
    page_nonce: Option<String>,
) -> Option<Rewrite> {
    let split = split.cloned().zip(prefetch);
    if split.is_none() && page_nonce.is_none() {
        return None;
    }
    let crossorigin = page_nonce.as_ref().map(|nonce| {
        (
            format!("crossorigin nonce=\"{nonce}\""),
            format!("nonce=\"{nonce}\" crossorigin"),
        )
    });
    Some(Rewrite {
        split,
        crossorigin,
        nonce: page_nonce,
    })
}

fn build_request_parts(
    method: &Method,
    target: &str,
    headers: &HeaderMap,
) -> Option<http::request::Parts> {
    let uri: http::Uri = target.parse().ok()?;
    let mut builder = Request::builder().method(method.clone()).uri(uri);
    if let Some(map) = builder.headers_mut() {
        *map = headers.clone();
    }
    builder.body(()).ok().map(|req| req.into_parts().0)
}

fn split_path(target: &str) -> &str {
    target.split('?').next().unwrap_or(target)
}

struct OwnerStream<S: ?Sized> {
    scope: Scope,
    prefix: Option<Bytes>,
    stream: Pin<Box<S>>,
}

impl<S: Stream<Item = Bytes> + ?Sized> Stream for OwnerStream<S> {
    type Item = Bytes;

    fn poll_next(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Self::Item>> {
        let this = self.as_mut().get_mut();
        if let Some(chunk) = this.prefix.take() {
            return Poll::Ready(Some(chunk));
        }
        this.scope.owner.with(|| this.stream.as_mut().poll_next(cx))
    }
}

struct AxumBodyStream {
    scope: Scope,
    first: Option<Bytes>,
    stream: Pin<Box<http_body_util::BodyStream<AxumBody>>>,
}

async fn axum_body_to_reply_body(scope: Scope, resp_body: AxumBody) -> Body {
    let mut body_stream = Box::pin(http_body_util::BodyStream::new(resp_body));
    let first_frame = OwnerFuture::new(&scope.owner, body_stream.next()).await;
    match first_frame {
        None | Some(Err(_)) => Body::Full(Bytes::new()),
        Some(Ok(frame)) => {
            let first = frame.into_data().unwrap_or_default();
            let next_poll = scope.owner.with(|| {
                let mut cx =
                    Context::from_waker(futures::task::noop_waker_ref());
                body_stream.as_mut().poll_next(&mut cx)
            });
            match next_poll {
                Poll::Ready(None | Some(Err(_))) => Body::Full(first),
                Poll::Ready(Some(Ok(second_frame))) => {
                    let mut combined = first.to_vec();
                    if let Ok(second) = second_frame.into_data() {
                        combined.extend_from_slice(&second);
                    }
                    let first_opt =
                        (!combined.is_empty()).then(|| Bytes::from(combined));
                    Body::Stream(Box::pin(AxumBodyStream {
                        scope,
                        first: first_opt,
                        stream: body_stream,
                    }))
                }
                Poll::Pending => {
                    let first_opt = (!first.is_empty()).then_some(first);
                    Body::Stream(Box::pin(AxumBodyStream {
                        scope,
                        first: first_opt,
                        stream: body_stream,
                    }))
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
enum PageBuffering {
    BufferFull,
    StreamEarly,
}

async fn finalize_wasix_page_body(
    scope: Scope,
    body: Body,
    buffering: PageBuffering,
) -> Body {
    match body {
        Body::Full(bytes) => Body::Full(bytes),
        Body::Stream(mut stream)
            if matches!(buffering, PageBuffering::BufferFull) =>
        {
            let mut buf = Vec::with_capacity(4096);
            while let Some(chunk) =
                OwnerFuture::new(&scope.owner, stream.next()).await
            {
                buf.extend_from_slice(&chunk);
            }
            Body::Full(Bytes::from(buf))
        }
        Body::Stream(mut stream) => {
            let mut ready = Vec::with_capacity(4096);
            let mut cx = Context::from_waker(futures::task::noop_waker_ref());
            let finished = loop {
                match scope.owner.with(|| stream.as_mut().poll_next(&mut cx)) {
                    Poll::Ready(Some(chunk)) => {
                        if !chunk.is_empty() {
                            ready.extend_from_slice(&chunk);
                        }
                    }
                    Poll::Ready(None) => break true,
                    Poll::Pending => break false,
                }
            };
            if finished {
                Body::Full(Bytes::from(ready))
            } else {
                if ready.is_empty() {
                    while let Some(chunk) =
                        OwnerFuture::new(&scope.owner, stream.next()).await
                    {
                        if !chunk.is_empty() {
                            ready.extend_from_slice(&chunk);
                            break;
                        }
                    }
                    if ready.is_empty() {
                        return Body::Full(Bytes::new());
                    }
                    // Drain any chunks that became synchronously ready once the
                    // first chunk resolved (e.g. `leptos_meta` head injection)
                    // so non-suspended pages still use single-write `Content-Length`.
                    let done_now = loop {
                        match scope
                            .owner
                            .with(|| stream.as_mut().poll_next(&mut cx))
                        {
                            Poll::Ready(Some(chunk)) => {
                                if !chunk.is_empty() {
                                    ready.extend_from_slice(&chunk);
                                }
                            }
                            Poll::Ready(None) => break true,
                            Poll::Pending => break false,
                        }
                    };
                    if done_now {
                        return Body::Full(Bytes::from(ready));
                    }
                }
                let prefix = (!ready.is_empty()).then(|| Bytes::from(ready));
                Body::Stream(Box::pin(OwnerStream {
                    scope,
                    prefix,
                    stream,
                }))
            }
        }
    }
}

impl Stream for AxumBodyStream {
    type Item = Bytes;

    fn poll_next(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Self::Item>> {
        let this = self.as_mut().get_mut();
        if let Some(chunk) = this.first.take() {
            return Poll::Ready(Some(chunk));
        }
        loop {
            match this.scope.owner.with(|| this.stream.as_mut().poll_next(cx)) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(None | Some(Err(_))) => return Poll::Ready(None),
                Poll::Ready(Some(Ok(frame))) => {
                    if let Ok(data) = frame.into_data()
                        && !data.is_empty()
                    {
                        return Poll::Ready(Some(data));
                    }
                }
            }
        }
    }
}

impl App {
    /// Handles an HTTP request synchronously on WASIX (or any native/std host)
    /// and returns a [`Reply`].
    pub fn handle_http(
        &self,
        method: Method,
        target: &str,
        headers: HeaderMap,
        body: Bytes,
    ) -> Reply {
        self.handle_http_with_context(method, target, headers, body, || {})
    }

    /// Like [`App::handle_http`], running `provide_ctx` inside the request's
    /// reactive [`Owner`] so server functions and components can read
    /// request-scoped bindings.
    pub fn handle_http_with_context(
        &self,
        method: Method,
        target: &str,
        headers: HeaderMap,
        body: Bytes,
        provide_ctx: impl FnOnce(),
    ) -> Reply {
        self.handle_http_body(
            method,
            target,
            headers,
            ParsedBody::Buffered(body),
            provide_ctx,
        )
    }

    fn handle_http_body(
        &self,
        method: Method,
        target: &str,
        headers: HeaderMap,
        body: ParsedBody,
        provide_ctx: impl FnOnce(),
    ) -> Reply {
        ensure_spawner();
        let lookup = if method == Method::HEAD {
            Method::GET
        } else {
            method
        };
        let normalized_owned = if target.starts_with('/') || target == "*" {
            None
        } else {
            normalize_target(target).ok()
        };
        let target = normalized_owned.as_deref().unwrap_or(target);
        let path = split_path(target);

        if let Some(&handler) = self.server_fns.get(&(path, lookup.clone())) {
            let (axum_body, latch) = match body {
                ParsedBody::Buffered(bytes) => {
                    if bytes.len() > self.body.max_bytes {
                        return refusal(Refused::TooLarge);
                    }
                    (AxumBody::from(bytes), None)
                }
                ParsedBody::Stream { body, latch, .. } => (body, Some(latch)),
            };
            return block_on_local(self.run_wasix_server_fn(
                handler,
                lookup,
                target,
                path,
                headers,
                axum_body,
                latch,
                provide_ctx,
            ));
        }

        if lookup == Method::GET {
            if let Some(reply) =
                self.handle_wasix_static_get(path, target, &headers)
            {
                return reply;
            }
            let nav = self.wasix_page_nav(&headers);
            let shared_headers = Arc::new(LazyWorkerHeaders::eager(headers));
            return block_on_local(self.handle_wasix_page(
                lookup,
                target,
                path,
                shared_headers,
                nav,
                provide_ctx,
            ));
        }

        Reply::text("Method not allowed")
            .with_status(StatusCode::METHOD_NOT_ALLOWED)
    }

    fn handle_wasix_static_get(
        &self,
        path: &str,
        target: &str,
        headers: &HeaderMap,
    ) -> Option<Reply> {
        #[cfg(feature = "external-hydration")]
        if let Some(body) = leptos::hydration::external_hydration_script(path) {
            let mut reply = Reply::new(
                StatusCode::OK,
                "text/javascript; charset=utf-8",
                Bytes::from_static(body.as_bytes()),
            );
            reply.headers.insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=31536000, immutable"),
            );
            return Some(reply);
        }

        for (prefix, assets) in &self.assets {
            if let Some(rest) = path.strip_prefix(prefix)
                && let Some(rest) = rest.strip_prefix('/')
            {
                if headers.contains_key(header::IF_NONE_MATCH) {
                    let scope = Scope::new();
                    let shared =
                        Arc::new(LazyWorkerHeaders::eager(headers.clone()));
                    return Some(scope.owner.with(|| {
                        provide_context(WorkerRequestHeaders(shared));
                        assets.serve(rest)
                    }));
                }
                return Some(assets.serve(rest));
            }
        }

        for (prefix, handler) in &self.prefixes {
            if let Some(rest) = path.strip_prefix(prefix) {
                let rest = rest.strip_prefix('/').unwrap_or(rest);
                if let Some(reply) = handler(rest) {
                    return Some(reply);
                }
            }
        }

        let cached = self.cached.borrow();
        let slot = cached.iter().position(|(t, _)| *t == target)?;
        let html = cached[slot].1.as_ref()?;
        Some(Reply::new(StatusCode::OK, HTML, html.clone()))
    }

    #[cfg(feature = "islands-router")]
    #[expect(clippy::unused_self, reason = "matches non-islands signature")]
    fn wasix_page_nav(&self, headers: &HeaderMap) -> PageNav {
        if headers.contains_key("islands-router") {
            PageNav::IslandsRouter
        } else {
            PageNav::Full
        }
    }

    #[cfg(not(feature = "islands-router"))]
    #[expect(clippy::unused_self, reason = "matches islands-router signature")]
    fn wasix_page_nav(&self, _headers: &HeaderMap) -> PageNav {
        PageNav::Full
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal server-function execution helper"
    )]
    async fn run_wasix_server_fn(
        &self,
        handler: crate::ServerFnHandler,
        lookup: Method,
        target: &str,
        path: &str,
        headers: HeaderMap,
        body: AxumBody,
        latch: Option<RefusedLatch>,
        provide_ctx: impl FnOnce(),
    ) -> Reply {
        let load_headers = lookup != Method::GET
            || self.headers == crate::RequestHeaders::Always
            || self.parts;
        let shared_headers = Arc::new(LazyWorkerHeaders::eager(headers));
        let mut req = Request::new(body);
        if axum::body::HttpBody::size_hint(req.body())
            .exact()
            .is_none()
        {
            axum::extract::DefaultBodyLimit::disable().apply(&mut req);
        }
        if load_headers {
            *req.headers_mut() = shared_headers.get().clone();
        }
        let Ok(uri) = target.parse() else {
            return internal_error();
        };
        *req.uri_mut() = uri;
        *req.method_mut() = lookup.clone();

        let scope = Scope::new();
        let overrides = WorkerOverrides::default();
        let parts = self
            .parts
            .then(|| build_request_parts(&lookup, target, shared_headers.get()))
            .flatten();
        scope.owner.with(|| {
            provide_context(WorkerRequestHeaders(Arc::clone(&shared_headers)));
            provide_context(overrides.clone());
            if let Some(parts) = parts {
                provide_context(parts);
            }
            provide_ctx();
        });

        #[cfg(feature = "tracing")]
        let _sf_span = tracing::info_span!("server_fn", path).entered();
        #[cfg(not(feature = "tracing"))]
        let _ = path;

        let response = OwnerFuture::new(&scope.owner, handler(req)).await;
        let (resp_parts, resp_body) = response.into_parts();
        if let Some(refused) = latch.as_ref().and_then(RefusedLatch::get)
            && !resp_parts.status.is_success()
        {
            return refusal(refused);
        }
        let mut reply = Reply {
            status: resp_parts.status,
            headers: resp_parts.headers,
            body: Body::Full(Bytes::new()),
        };

        let redirect = reply.status.is_redirection().then(|| {
            (reply.status, reply.headers.get(header::LOCATION).cloned())
        });
        overrides.apply(&mut reply);
        if let Some((status, location)) = redirect {
            if reply.status.is_success() {
                reply.status = status;
            } else if !reply.status.is_redirection()
                && reply.headers.get(header::LOCATION) == location.as_ref()
            {
                reply.headers.remove(header::LOCATION);
            }
        }
        if load_headers {
            forms::apply(
                &mut reply.status,
                &mut reply.headers,
                shared_headers.get(),
            );
        }

        reply.body = axum_body_to_reply_body(scope, resp_body).await;
        reply
    }

    fn render_wasix_stream(
        &self,
        page: &dyn Fn(Mode) -> leptos::tachys::ssr::StreamBuilder,
        mode: Mode,
        nonce: Option<&str>,
    ) -> impl Stream<Item = String> + 'static {
        #[cfg(feature = "meta")]
        if self.meta {
            let (meta, output) = leptos_meta::ServerMetaContext::new();
            provide_context(meta);
            let html = with_pending_data(page(mode), nonce);
            return futures::future::Either::Right(
                futures::stream::once(output.inject_meta_context(html))
                    .flatten(),
            );
        }
        #[cfg(feature = "meta")]
        return futures::future::Either::Left(with_pending_data(
            page(mode),
            nonce,
        ));
        #[cfg(not(feature = "meta"))]
        {
            let _ = self;
            with_pending_data(page(mode), nonce)
        }
    }

    async fn handle_wasix_page(
        &self,
        lookup: Method,
        target: &str,
        path: &str,
        shared_headers: Arc<LazyWorkerHeaders>,
        nav: PageNav,
        provide_ctx: impl FnOnce(),
    ) -> Reply {
        let Some(page) = self.page.as_ref() else {
            return Reply::text("Not found").with_status(StatusCode::NOT_FOUND);
        };

        let (slot, mode, status) = self.resolve_wasix_page_route(path, target);
        let parts = self
            .parts
            .then(|| build_request_parts(&lookup, target, shared_headers.get()))
            .flatten();
        let scope = new_ssr_scope();
        let overrides = WorkerOverrides::default();
        #[cfg(feature = "nonce")]
        let (mut policy, mut page_nonce) = (None, None);
        let mut prefetch = None;

        #[cfg(feature = "islands-router")]
        let navigation =
            slot.is_none() && matches!(nav, PageNav::IslandsRouter);
        #[cfg(not(feature = "islands-router"))]
        let _ = nav;
        #[cfg(feature = "islands-router")]
        let mode = if navigation && mode == Mode::OutOfOrder {
            Mode::InOrder
        } else {
            mode
        };

        let html = scope.owner.with(|| {
            provide_context(RequestUrl::new(target));
            provide_context(WorkerRequestHeaders(Arc::clone(&shared_headers)));
            provide_context(overrides.clone());
            if let Some(parts) = parts {
                provide_context(parts);
            }
            provide_ctx();
            #[cfg(feature = "islands-router")]
            if navigation {
                provide_context(leptos::hydration::IslandsRouterNavigation);
            }
            if let Some(split) = &self.split {
                prefetch = Some(split.provide());
            }
            #[cfg(feature = "nonce")]
            {
                (policy, page_nonce) = provide_page_nonce(self.nonce, slot);
            }
            #[cfg(feature = "nonce")]
            let nonce_ref = page_nonce.as_deref();
            #[cfg(not(feature = "nonce"))]
            let nonce_ref: Option<&str> = None;
            #[cfg(feature = "tracing")]
            let _render_span = tracing::info_span!("render", path).entered();
            #[cfg(not(feature = "tracing"))]
            let _ = path;
            self.render_wasix_stream(page.as_ref(), mode, nonce_ref)
        });

        #[cfg(not(feature = "nonce"))]
        let page_nonce: Option<String> = None;
        let rewrite = build_rewrite(self.split.as_ref(), prefetch, page_nonce);

        let body = page_body(html, rewrite);
        let buffering = if slot.is_some() || mode == Mode::Async {
            PageBuffering::BufferFull
        } else {
            PageBuffering::StreamEarly
        };
        let final_body = finalize_wasix_page_body(scope, body, buffering).await;
        if let (Some(idx), Body::Full(bytes)) = (slot, &final_body) {
            self.cached.borrow_mut()[idx].1 = Some(bytes.clone());
        }

        let mut reply = Reply {
            status,
            headers: HeaderMap::new(),
            body: final_body,
        };
        reply
            .headers
            .insert(header::CONTENT_TYPE, HeaderValue::from_static(HTML));
        #[cfg(feature = "nonce")]
        if let Some(csp) = policy {
            reply.headers.insert(header::CONTENT_SECURITY_POLICY, csp);
        }
        overrides.apply(&mut reply);
        reply
    }

    fn resolve_wasix_page_route(
        &self,
        path: &str,
        target: &str,
    ) -> (Option<usize>, Mode, StatusCode) {
        let slot = self.cached.borrow().iter().position(|(t, _)| *t == target);
        let found = slot
            .is_none()
            .then(|| self.route_table().map(|table| table.find(path)))
            .flatten();
        let mode = match (slot, found) {
            (Some(_), _) => Mode::InOrder,
            (None, Some(Some(mode))) => mode,
            (None, _) => self.mode,
        };
        let status = if matches!(found, Some(None)) {
            StatusCode::NOT_FOUND
        } else {
            StatusCode::OK
        };
        (slot, mode, status)
    }
}

fn with_pending_data(
    html: impl Stream<Item = String> + Send + Unpin + 'static,
    nonce: Option<&str>,
) -> impl Stream<Item = String> + Send + Unpin + 'static {
    let pending = Owner::current_shared_context()
        .filter(|sc| sc.get_is_hydrating())
        .and_then(|sc| sc.pending_data());
    match pending {
        Some(data) => {
            let attr =
                nonce.map(|n| format!(" nonce=\"{n}\"")).unwrap_or_default();
            futures::future::Either::Right(html.chain(
                data.map(move |chunk| {
                    format!("<script{attr}>{chunk}</script>")
                }),
            ))
        }
        None => futures::future::Either::Left(html),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    fn test_app() -> App {
        App::new()
            .ssr(|| view! { <main>"hello wasix"</main> })
            .get("/health", |rest| rest.is_empty().then(|| Reply::text("ok")))
    }

    #[test]
    fn handle_http_renders_page_head_prefix_and_405() {
        let app = test_app();

        let get =
            app.handle_http(Method::GET, "/", HeaderMap::new(), Bytes::new());
        assert_eq!(get.status, StatusCode::OK);
        let Body::Full(body) = get.body else {
            panic!("expected full body");
        };
        let html = std::str::from_utf8(&body).expect("utf-8 html");
        assert!(html.contains("hello wasix"), "got: {html}");

        let health = app.handle_http(
            Method::GET,
            "/health",
            HeaderMap::new(),
            Bytes::new(),
        );
        assert_eq!(health.status, StatusCode::OK);
        let Body::Full(hbody) = health.body else {
            panic!("expected full body");
        };
        assert_eq!(&hbody[..], b"ok");

        let bad_method = app.handle_http(
            Method::DELETE,
            "/",
            HeaderMap::new(),
            Bytes::new(),
        );
        assert_eq!(bad_method.status, StatusCode::METHOD_NOT_ALLOWED);
    }

    #[test]
    fn tcp_server_supports_keep_alive_head_and_431() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let config = WasixConfig::default().with_max_header_bytes(1024);

        let handle = thread::spawn(move || {
            let app = test_app();
            let mut rbuf = Vec::new();
            let mut wbuf = Vec::new();
            for _ in 0..2 {
                let (stream, _) = listener.accept().expect("accept");
                handle_connection(stream, &app, &config, &mut rbuf, &mut wbuf);
            }
        });

        // Connection 1: two requests over HTTP/1.1 keep-alive (GET + HEAD with close)
        let mut client = TcpStream::connect(addr).expect("connect 1");
        client
            .write_all(
                b"GET /health HTTP/1.1\r\nHost: localhost\r\n\r\n\
                  HEAD /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
            )
            .expect("write 1");
        let mut resp = String::new();
        client.read_to_string(&mut resp).expect("read 1");
        assert!(resp.contains("HTTP/1.1 200 OK"), "resp: {resp}");
        assert!(resp.contains("content-length: 2"), "resp: {resp}");
        assert!(resp.contains("\r\n\r\nokHTTP/1.1 200 OK"), "resp: {resp}");
        assert!(resp.ends_with("\r\n\r\n"), "HEAD must omit body: {resp}");

        // Connection 2: oversized header -> 431
        let mut client2 = TcpStream::connect(addr).expect("connect 2");
        let big = format!(
            "GET / HTTP/1.1\r\nHost: localhost\r\nX-Big: {}\r\n\r\n",
            "a".repeat(2048)
        );
        client2.write_all(big.as_bytes()).expect("write 2");
        let mut resp2 = String::new();
        client2.read_to_string(&mut resp2).expect("read 2");
        assert!(
            resp2.starts_with("HTTP/1.1 431 "),
            "expected 431, got: {resp2}"
        );

        handle.join().expect("server thread");
    }

    #[test]
    fn slow_incomplete_headers_return_408() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let config = WasixConfig::default()
            .with_header_timeout(Some(Duration::from_millis(120)));

        let handle = thread::spawn(move || {
            let app = test_app();
            let mut rbuf = Vec::new();
            let mut wbuf = Vec::new();
            let (stream, _) = listener.accept().expect("accept");
            let _ = stream.set_read_timeout(config.read_timeout);
            handle_connection(stream, &app, &config, &mut rbuf, &mut wbuf);
        });

        let mut client = TcpStream::connect(addr).expect("connect");
        client
            .write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\n")
            .expect("write partial");
        thread::sleep(Duration::from_millis(60));
        let _ = client.write_all(b"X-Slow: 1\r\n");
        let mut resp = String::new();
        client.read_to_string(&mut resp).expect("read");
        assert!(
            resp.starts_with("HTTP/1.1 408 "),
            "expected 408, got: {resp}"
        );
        handle.join().expect("server");
    }

    #[test]
    fn body_timeout_enforces_whole_body_deadline() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let config = WasixConfig::default();

        let handle = thread::spawn(move || {
            let app = test_app().body_timeout(Duration::from_millis(150));
            let mut rbuf = Vec::new();
            let mut wbuf = Vec::new();
            let (stream, _) = listener.accept().expect("accept");
            let _ = stream.set_read_timeout(config.read_timeout);
            handle_connection(stream, &app, &config, &mut rbuf, &mut wbuf);
        });

        let mut client = TcpStream::connect(addr).expect("connect");
        client
            .write_all(
                b"POST /health HTTP/1.1\r\nHost: localhost\r\nContent-Length: 10\r\n\r\nab",
            )
            .expect("write head");
        thread::sleep(Duration::from_millis(80));
        let _ = client.write_all(b"cd");
        thread::sleep(Duration::from_millis(120));
        let mut resp = String::new();
        client.read_to_string(&mut resp).expect("read");
        assert!(
            resp.starts_with("HTTP/1.1 408 "),
            "expected 408, got: {resp}"
        );
        handle.join().expect("server");
    }

    #[test]
    fn expect_100_continue_and_417() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let config = WasixConfig::default();

        let handle = thread::spawn(move || {
            let app = test_app();
            let mut rbuf = Vec::new();
            let mut wbuf = Vec::new();
            for _ in 0..2 {
                let (stream, _) = listener.accept().expect("accept");
                handle_connection(stream, &app, &config, &mut rbuf, &mut wbuf);
            }
        });

        // 1) Valid Expect: 100-continue — wait for interim 100 before sending body
        let mut client = TcpStream::connect(addr).expect("connect 1");
        client
            .write_all(
                b"POST /health HTTP/1.1\r\nHost: localhost\r\nExpect: 100-continue\r\nContent-Length: 5\r\nConnection: close\r\n\r\n",
            )
            .expect("write headers");
        let mut interim = [0u8; 25];
        client.read_exact(&mut interim).expect("read 100-continue");
        assert_eq!(&interim, b"HTTP/1.1 100 Continue\r\n\r\n");
        client.write_all(b"hello").expect("write body");
        let mut final_resp = String::new();
        client.read_to_string(&mut final_resp).expect("read final");
        assert!(
            final_resp.starts_with("HTTP/1.1 405 "),
            "expected 405 after 100-continue, got: {final_resp}"
        );

        // 2) Unsupported Expect value -> 417 Expectation Failed
        let mut client2 = TcpStream::connect(addr).expect("connect 2");
        client2
            .write_all(
                b"POST /health HTTP/1.1\r\nHost: localhost\r\nExpect: unknown-ext\r\nContent-Length: 0\r\n\r\n",
            )
            .expect("write 417");
        let mut resp2 = String::new();
        client2.read_to_string(&mut resp2).expect("read 417");
        assert!(
            resp2.starts_with("HTTP/1.1 417 "),
            "expected 417, got: {resp2}"
        );
        handle.join().expect("server");
    }

    #[test]
    fn asset_revalidation_returns_304_and_absolute_urls_match() {
        static FILES: &[(&str, &[u8])] = &[("app.js", b"console.log(1);")];
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let config = WasixConfig::default();

        let handle = thread::spawn(move || {
            let app = test_app()
                .assets("/pkg", crate::Assets::embedded(FILES).revalidate());
            let mut rbuf = Vec::new();
            let mut wbuf = Vec::new();
            let (stream, _) = listener.accept().expect("accept");
            handle_connection(stream, &app, &config, &mut rbuf, &mut wbuf);
        });

        let mut client = TcpStream::connect(addr).expect("connect");
        // Absolute-form URL for asset + capture ETag
        client
            .write_all(
                b"GET http://example.test/pkg/app.js?v=1 HTTP/1.1\r\nHost: example.test\r\n\r\n",
            )
            .expect("write 1");
        let mut buf = [0u8; 1024];
        let n = client.read(&mut buf).expect("read 1");
        let first = std::str::from_utf8(&buf[..n]).expect("utf8");
        assert!(first.starts_with("HTTP/1.1 200 OK"), "first: {first}");
        assert!(first.contains("console.log(1);"), "first: {first}");
        let etag = first
            .lines()
            .find_map(|l| l.strip_prefix("etag: "))
            .expect("etag header")
            .trim()
            .to_owned();

        // Conditional request with matching ETag -> bodyless 304
        let req2 = format!(
            "GET http://example.test/pkg/app.js HTTP/1.1\r\nHost: example.test\r\nIf-None-Match: {etag}\r\nConnection: close\r\n\r\n"
        );
        client.write_all(req2.as_bytes()).expect("write 2");
        let mut second = String::new();
        client.read_to_string(&mut second).expect("read 2");
        assert!(
            second.starts_with("HTTP/1.1 304 "),
            "expected 304, got: {second}"
        );
        assert!(
            !second.to_ascii_lowercase().contains("content-length:"),
            "304 must omit synthesized content-length: {second}"
        );
        assert!(
            second.ends_with("\r\n\r\n"),
            "304 must be bodyless: {second}"
        );
        handle.join().expect("server");
    }

    #[test]
    fn streaming_reply_flushes_early_chunks_over_tcp() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let gate_srv = Arc::clone(&gate);

        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut req_buf = [0u8; 256];
            let _ = stream.read(&mut req_buf);
            let s = futures::stream::unfold(0u8, move |step| {
                let gate = Arc::clone(&gate_srv);
                async move {
                    match step {
                        0 => Some((Bytes::from_static(b"<nav>hi</nav>"), 1)),
                        1 => {
                            let (lock, cvar) = &*gate;
                            let mut ready = lock.lock().unwrap();
                            while !*ready {
                                ready = cvar.wait(ready).unwrap();
                            }
                            Some((Bytes::from_static(b"<main>done</main>"), 2))
                        }
                        _ => None,
                    }
                }
            });
            let reply = Reply {
                status: StatusCode::OK,
                headers: HeaderMap::new(),
                body: Body::Stream(Box::pin(s)),
            };
            let mut out = Vec::new();
            write_reply(
                &mut stream,
                reply,
                HttpVersion::Http11,
                BodyMode::Send,
                ConnMode::Close,
                &mut out,
            )
            .expect("write stream");
        });

        let mut client = TcpStream::connect(addr).expect("connect");
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("timeout");
        client
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .expect("write");

        // First chunk must arrive BEFORE we release the gate!
        let mut early = Vec::new();
        let mut tmp = [0u8; 256];
        while !String::from_utf8_lossy(&early).contains("<nav>hi</nav>") {
            let n = client.read(&mut tmp).expect("read early chunk");
            assert!(n > 0, "unexpected EOF before early chunk");
            early.extend_from_slice(&tmp[..n]);
        }
        let early_str = String::from_utf8_lossy(&early);
        assert!(
            early_str.contains("transfer-encoding: chunked"),
            "early: {early_str}"
        );
        assert!(
            !early_str.contains("<main>done</main>"),
            "late chunk arrived early"
        );

        // Release the second chunk and verify completion
        let (lock, cvar) = &*gate;
        *lock.lock().unwrap() = true;
        cvar.notify_all();
        let mut rest = String::new();
        client.read_to_string(&mut rest).expect("read rest");
        assert!(rest.contains("<main>done</main>"), "rest: {rest}");
        assert!(rest.ends_with("0\r\n\r\n"), "chunked terminator: {rest}");
        handle.join().expect("server");
    }

    #[test]
    fn worker_pool_spawn_failure_does_not_strand_connections() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let pool = WorkerPool::new(1);

        // Simulate consecutive spawn failures: sockets are returned in
        // Dispatch::Spawn (never queued) and closed on drop.
        for _ in 0..3 {
            pool.wait_for_capacity();
            let _c = TcpStream::connect(addr).expect("connect");
            let (srv, _) = listener.accept().expect("accept");
            match pool.dispatch(srv) {
                Dispatch::Spawn(stream) => {
                    drop(stream);
                    pool.release_worker();
                }
                Dispatch::Queued => panic!("expected Dispatch::Spawn"),
            }
            let state = pool.state.lock().unwrap();
            assert!(state.queue.is_empty(), "socket must not be stranded");
            assert_eq!(state.total, 0);
        }
    }

    #[test]
    fn delayed_first_chunk_preserves_redirect_and_status() {
        struct YieldOnce(bool);
        impl Future for YieldOnce {
            type Output = ();
            fn poll(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
            ) -> Poll<()> {
                if self.0 {
                    Poll::Ready(())
                } else {
                    self.0 = true;
                    cx.waker().wake_by_ref();
                    Poll::Pending
                }
            }
        }

        let scope = new_ssr_scope();
        let overrides = WorkerOverrides::default();
        scope.owner.with(|| provide_context(overrides.clone()));

        let s = futures::stream::unfold(0u8, move |step| async move {
            match step {
                0 => {
                    YieldOnce(false).await;
                    crate::use_response().redirect("/login");
                    Some((Bytes::from_static(b"<p>chunk1</p>"), 1))
                }
                1 => {
                    YieldOnce(false).await;
                    Some((Bytes::from_static(b"<p>chunk2</p>"), 2))
                }
                _ => None,
            }
        });

        let body = block_on_local(finalize_wasix_page_body(
            scope,
            Body::Stream(Box::pin(s)),
            PageBuffering::StreamEarly,
        ));

        // Overrides set while preparing chunk 1 must be visible BEFORE streaming continues.
        let mut reply = Reply::text("");
        overrides.apply(&mut reply);
        assert_eq!(reply.status, StatusCode::FOUND);
        assert_eq!(
            reply
                .headers
                .get(header::LOCATION)
                .and_then(|v| v.to_str().ok()),
            Some("/login")
        );

        let Body::Stream(mut stream) = body else {
            panic!("expected Body::Stream after first chunk");
        };
        let mut chunks = Vec::new();
        while let Some(c) = block_on_local(stream.next()) {
            chunks.push(c);
        }
        assert_eq!(
            chunks,
            vec![
                Bytes::from_static(b"<p>chunk1</p>"),
                Bytes::from_static(b"<p>chunk2</p>"),
            ]
        );
    }

    fn echo_stream_handler(
        req: Request<AxumBody>,
    ) -> Pin<Box<dyn Future<Output = http::Response<AxumBody>> + Send + 'static>>
    {
        use http_body_util::BodyExt;
        Box::pin(async move {
            match req.into_body().collect().await {
                Ok(c) => http::Response::builder()
                    .status(StatusCode::OK)
                    .body(AxumBody::from(c.to_bytes()))
                    .unwrap(),
                Err(_) => http::Response::builder()
                    .status(StatusCode::INTERNAL_SERVER_ERROR)
                    .body(AxumBody::from("err"))
                    .unwrap(),
            }
        })
    }

    fn ignore_stream_handler(
        _req: Request<AxumBody>,
    ) -> Pin<Box<dyn Future<Output = http::Response<AxumBody>> + Send + 'static>>
    {
        Box::pin(async move {
            http::Response::builder()
                .status(StatusCode::OK)
                .body(AxumBody::from("ignored"))
                .unwrap()
        })
    }

    #[test]
    fn chunked_and_large_streaming_uploads() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let config = WasixConfig {
            read_timeout: Some(Duration::from_secs(2)),
            ..WasixConfig::default()
        };

        let server = thread::spawn(move || {
            let mut app = App::new()
                .max_body(256 * 1024)
                .body_timeout(Duration::from_millis(250));
            app.server_fns
                .insert(("/upload", Method::POST), echo_stream_handler);
            let mut buf = Vec::with_capacity(8192);
            let mut out = Vec::with_capacity(8192);
            for _ in 0..2 {
                let (stream, _) = listener.accept().expect("accept");
                handle_connection(stream, &app, &config, &mut buf, &mut out);
            }
        });

        // 1) Multi-chunk upload with chunk extension + trailer + keep-alive reuse
        {
            let mut c = TcpStream::connect(addr).expect("connect 1");
            c.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            c.write_all(
                b"POST /upload HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n5;ext=1\r\nhello\r\n6\r\n world\r\n0\r\nX-Trailer: ok\r\n\r\n",
            )
            .unwrap();
            let mut resp = [0u8; 1024];
            let n = c.read(&mut resp).unwrap();
            let text = std::str::from_utf8(&resp[..n]).unwrap();
            assert!(text.starts_with("HTTP/1.1 200 OK\r\n"), "resp: {text}");
            assert!(text.contains("hello world"), "resp: {text}");
            assert!(text.contains("connection: keep-alive"), "resp: {text}");
        }

        // 2) Large Content-Length > 64 KiB (96 KiB) streams cleanly
        {
            let payload = vec![b'x'; 96 * 1024];
            let mut c = TcpStream::connect(addr).expect("connect 2");
            c.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            write!(
                c,
                "POST /upload HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                payload.len()
            )
            .unwrap();
            c.write_all(&payload).unwrap();
            let mut resp = Vec::new();
            c.read_to_end(&mut resp).unwrap();
            assert!(resp.starts_with(b"HTTP/1.1 200 OK\r\n"));
            let sep = memchr::memmem::find(&resp, b"\r\n\r\n").unwrap();
            assert_eq!(resp.len() - (sep + 4), 96 * 1024);
        }

        server.join().expect("server join");
    }

    #[test]
    fn streaming_upload_rejects_conflicts_early_return_and_timeout() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let config = WasixConfig {
            read_timeout: Some(Duration::from_secs(2)),
            ..WasixConfig::default()
        };

        let server = thread::spawn(move || {
            let mut app = App::new()
                .max_body(256 * 1024)
                .body_timeout(Duration::from_millis(250));
            app.server_fns
                .insert(("/upload", Method::POST), echo_stream_handler);
            app.server_fns
                .insert(("/early", Method::POST), ignore_stream_handler);
            let mut buf = Vec::with_capacity(8192);
            let mut out = Vec::with_capacity(8192);
            for _ in 0..3 {
                let (stream, _) = listener.accept().expect("accept");
                handle_connection(stream, &app, &config, &mut buf, &mut out);
            }
        });

        // 1) Conflicting Content-Length + Transfer-Encoding: chunked -> 400
        {
            let mut c = TcpStream::connect(addr).expect("connect 1");
            c.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            c.write_all(
                b"POST /upload HTTP/1.1\r\nHost: localhost\r\nContent-Length: 5\r\nTransfer-Encoding: chunked\r\n\r\n",
            )
            .unwrap();
            let mut resp = Vec::new();
            c.read_to_end(&mut resp).unwrap();
            let text = String::from_utf8_lossy(&resp);
            assert!(
                text.starts_with("HTTP/1.1 400 Bad Request\r\n"),
                "resp: {text}"
            );
        }

        // 2) Early return without draining streaming body forces Connection: close
        {
            let mut c = TcpStream::connect(addr).expect("connect 2");
            c.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            c.write_all(
                b"POST /early HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n",
            )
            .unwrap();
            let mut resp = Vec::new();
            c.read_to_end(&mut resp).unwrap();
            let text = String::from_utf8_lossy(&resp);
            assert!(text.starts_with("HTTP/1.1 200 OK\r\n"), "resp: {text}");
            assert!(text.contains("connection: close"), "resp: {text}");
        }

        // 3) Stalled chunked upload exceeds body_timeout -> 408 Request Timeout
        {
            let mut c = TcpStream::connect(addr).expect("connect 3");
            c.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            c.write_all(
                b"POST /upload HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n",
            )
            .unwrap();
            let mut resp = Vec::new();
            c.read_to_end(&mut resp).unwrap();
            let text = String::from_utf8_lossy(&resp);
            assert!(
                text.starts_with("HTTP/1.1 408 Request Timeout\r\n"),
                "resp: {text}"
            );
        }

        server.join().expect("server join");
    }
}
