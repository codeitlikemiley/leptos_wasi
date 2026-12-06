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
    request::{LazyWorkerHeaders, Refused, WorkerRequestHeaders},
};
use axum::body::Body as AxumBody;
use bytes::Bytes;
use futures::{Stream, StreamExt};
use http::{
    HeaderMap, HeaderName, HeaderValue, Method, Request, StatusCode, header,
};
use http_body_util::BodyExt as _;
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
    sync::{Arc, Condvar, Mutex},
    task::{Context, Poll},
    thread,
    time::Duration,
};

const DEFAULT_ADDR: &str = "0.0.0.0:8080";
const DEFAULT_MAX_CONNECTIONS: usize = 256;
const DEFAULT_MAX_HEADER_BYTES: usize = 32 * 1024;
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
}

struct PoolState {
    queue: VecDeque<TcpStream>,
    idle: usize,
    total: usize,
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
        while state.idle == 0 && state.total >= self.max_workers {
            state = self
                .has_slot
                .wait(state)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    /// Enqueues `stream` and returns `true` if a new worker thread should be
    /// spawned to service it.
    fn submit(&self, stream: TcpStream) -> bool {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.queue.push_back(stream);
        if state.idle > 0 {
            self.has_work.notify_one();
            false
        } else if state.total < self.max_workers {
            state.total += 1;
            true
        } else {
            self.has_work.notify_one();
            false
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
                if pool.submit(stream) {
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
                            loop {
                                let conn = pool_ref.next_stream();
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
        let conn_mode = if parsed.keep_alive {
            ConnMode::KeepAlive
        } else {
            ConnMode::Close
        };
        let reply = app.handle_http(
            parsed.method,
            &parsed.target,
            parsed.headers,
            parsed.body,
        );
        if write_reply(&mut stream, reply, body_mode, conn_mode, out).is_err() {
            return;
        }
        if matches!(conn_mode, ConnMode::Close) {
            return;
        }
    }
}

struct ParsedRequest {
    method: Method,
    target: String,
    headers: HeaderMap,
    body: Bytes,
    keep_alive: bool,
}

enum ParseError {
    BadRequest(&'static str),
    HeadersTooLarge,
    NotImplemented(&'static str),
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
            Self::NotImplemented(msg) => (StatusCode::NOT_IMPLEMENTED, msg),
            Self::Refused(refused) => (
                refused.status(),
                match refused {
                    Refused::BadLength => "Invalid Content-Length",
                    Refused::TooLarge => "Request body too large",
                    Refused::TimedOut => "Request body timed out",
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
    conn_close: bool,
    conn_keep_alive: bool,
}

fn parse_headers<'a>(
    lines: impl Iterator<Item = &'a str>,
) -> Result<ParsedHeaders, ParseError> {
    let mut headers = HeaderMap::new();
    let mut has_chunked = false;
    let mut conn_close = false;
    let mut conn_keep_alive = false;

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
        } else if name == header::CONNECTION {
            for token in trimmed.split(',') {
                let token = token.trim();
                if token.eq_ignore_ascii_case("close") {
                    conn_close = true;
                } else if token.eq_ignore_ascii_case("keep-alive") {
                    conn_keep_alive = true;
                }
            }
        }
        headers.append(name, value);
    }

    Ok(ParsedHeaders {
        headers,
        has_chunked,
        conn_close,
        conn_keep_alive,
    })
}

fn read_request(
    stream: &mut TcpStream,
    buf: &mut Vec<u8>,
    tmp: &mut [u8],
    config: &WasixConfig,
    app: &App,
) -> Result<Option<ParsedRequest>, ParseError> {
    let header_end = loop {
        if let Some(pos) = find_header_end(buf) {
            break pos;
        }
        if buf.len() > config.max_header_bytes {
            return Err(ParseError::HeadersTooLarge);
        }
        match stream.read(tmp) {
            Ok(0) => {
                if buf.is_empty() {
                    return Ok(None);
                }
                return Err(ParseError::BadRequest("Incomplete HTTP request"));
            }
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return Ok(None),
        }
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

    let is_http_1_1 = match version_str {
        "HTTP/1.1" => true,
        "HTTP/1.0" => false,
        _ => return Err(ParseError::BadRequest("Unsupported HTTP version")),
    };
    let method = Method::from_bytes(method_str.as_bytes())
        .map_err(|_| ParseError::BadRequest("Invalid HTTP method"))?;
    let target = target_str.to_owned();

    let parsed_headers = parse_headers(lines)?;
    if parsed_headers.has_chunked {
        return Err(ParseError::NotImplemented(
            "Chunked request bodies are not supported",
        ));
    }

    let declared = crate::request::content_length(&parsed_headers.headers)
        .map_err(ParseError::Refused)?;
    let body_len = match declared {
        Some(len) => usize::try_from(len)
            .map_err(|_| ParseError::Refused(Refused::TooLarge))?,
        None => 0,
    };
    if body_len > app.body.max_bytes {
        return Err(ParseError::Refused(Refused::TooLarge));
    }

    let body_start = header_end + 4;
    let body = read_exact_body(stream, buf, tmp, body_start, body_len)?;

    let keep_alive = if parsed_headers.conn_close {
        false
    } else if is_http_1_1 {
        true
    } else {
        parsed_headers.conn_keep_alive
    };

    Ok(Some(ParsedRequest {
        method,
        target,
        headers: parsed_headers.headers,
        body,
        keep_alive,
    }))
}

fn read_exact_body(
    stream: &mut TcpStream,
    buf: &mut Vec<u8>,
    tmp: &mut [u8],
    body_start: usize,
    body_len: usize,
) -> Result<Bytes, ParseError> {
    let total_needed = body_start
        .checked_add(body_len)
        .ok_or(ParseError::Refused(Refused::TooLarge))?;
    while buf.len() < total_needed {
        match stream.read(tmp) {
            Ok(0) => return Err(ParseError::Refused(Refused::Failed)),
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) =>
            {
                return Err(ParseError::Refused(Refused::TimedOut));
            }
            Err(_) => return Err(ParseError::Refused(Refused::Failed)),
        }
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
    body_mode: BodyMode,
    conn_mode: ConnMode,
    out: &mut Vec<u8>,
) -> io::Result<()> {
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
            if !has_length {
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
            stream.write_all(out)
        }
        Body::Stream(mut body_stream) => {
            let collected = block_on_local(async {
                let mut chunks = Vec::new();
                while let Some(chunk) = body_stream.next().await {
                    if !chunk.is_empty() {
                        chunks.extend_from_slice(&chunk);
                    }
                }
                Bytes::from(chunks)
            });
            write_reply(
                stream,
                Reply {
                    status: reply.status,
                    headers: reply.headers,
                    body: Body::Full(collected),
                },
                body_mode,
                conn_mode,
                out,
            )
        }
    }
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
        ensure_spawner();
        let lookup = if method == Method::HEAD {
            Method::GET
        } else {
            method
        };
        let path = split_path(target);

        if let Some(&handler) = self.server_fns.get(&(path, lookup.clone())) {
            if body.len() > self.body.max_bytes {
                return refusal(Refused::TooLarge);
            }
            return block_on_local(self.run_wasix_server_fn(
                handler,
                lookup,
                target,
                path,
                headers,
                body,
                provide_ctx,
            ));
        }

        if lookup == Method::GET {
            if let Some(reply) = self.handle_wasix_static_get(path, target) {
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
        body: Bytes,
        provide_ctx: impl FnOnce(),
    ) -> Reply {
        let load_headers = lookup != Method::GET
            || self.headers == crate::RequestHeaders::Always
            || self.parts;
        let shared_headers = Arc::new(LazyWorkerHeaders::eager(headers));
        let mut req = Request::new(AxumBody::from(body));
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

        let collected = OwnerFuture::new(&scope.owner, resp_body.collect())
            .await
            .map_or_else(|_| Bytes::new(), http_body_util::Collected::to_bytes);
        reply.body = Body::Full(collected);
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
        let collected = match body {
            Body::Full(bytes) => bytes,
            Body::Stream(mut stream) => {
                let mut buf = Vec::with_capacity(4096);
                while let Some(chunk) =
                    OwnerFuture::new(&scope.owner, stream.next()).await
                {
                    buf.extend_from_slice(&chunk);
                }
                Bytes::from(buf)
            }
        };

        if let Some(idx) = slot {
            self.cached.borrow_mut()[idx].1 = Some(collected.clone());
        }

        let mut reply = Reply::new(status, HTML, collected);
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
}
