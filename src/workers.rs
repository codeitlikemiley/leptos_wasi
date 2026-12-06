//! Cloudflare Workers (`wasm32-unknown-unknown`) runtime integration.
//!
//! Unlike the WASI Preview 2 path (which handles one synchronous request per
//! guest invocation), Cloudflare Workers multiplexes concurrent `fetch()`
//! futures on one V8 isolate. Request headers and [`crate::ResponseOptions`]
//! are therefore stored on each request's reactive [`Owner`] rather than in
//! `thread_local!` slots, and every `.await` / stream poll restores that
//! [`Owner`] so interleaved requests never leak state into each other.

use crate::{
    App, Body, HTML, Mode, Reply, Rewrite, Scope, WorkerOverrides, forms,
    internal_error, page_body, refusal,
    request::{self, BodyPolicy, Refused, WorkerRequestHeaders},
};
use any_spawner::{CustomExecutor, Executor, ExecutorError};
use axum::body::Body as AxumBody;
use bytes::Bytes;
use futures::{FutureExt, Stream, StreamExt};
use http::{
    HeaderMap, HeaderValue, Method, Request, Response, StatusCode, header,
};
use http_body::{Body as HttpBody, Frame, SizeHint};
use leptos::prelude::*;
use leptos_router::location::RequestUrl;
use std::{
    convert::Infallible,
    future::{Future, ready},
    pin::Pin,
    sync::{Arc, OnceLock},
    task::{Context, Poll},
};

#[cfg(target_arch = "wasm32")]
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InitState {
    Installed,
    AlreadySet,
}

static SPAWNER_INIT: OnceLock<InitState> = OnceLock::new();

/// [`any_spawner::CustomExecutor`] backed by Cloudflare Workers' JavaScript
/// microtask queue (`worker::wasm_bindgen_futures::spawn_local`).
#[derive(Debug, Default)]
pub struct WorkersExecutor;

impl CustomExecutor for WorkersExecutor {
    fn spawn(&self, future: any_spawner::PinnedFuture<()>) {
        #[cfg(target_arch = "wasm32")]
        worker::wasm_bindgen_futures::spawn_local(future);
        #[cfg(not(target_arch = "wasm32"))]
        drop(future);
    }

    fn spawn_local(&self, future: any_spawner::PinnedLocalFuture<()>) {
        #[cfg(target_arch = "wasm32")]
        worker::wasm_bindgen_futures::spawn_local(future);
        #[cfg(not(target_arch = "wasm32"))]
        drop(future);
    }

    fn poll_local(&self) {
        // The JavaScript host drives the microtask queue.
    }
}

/// Installs [`WorkersExecutor`] as the global [`any_spawner::Executor`].
///
/// Safe to call on every Worker `fetch`: repeated calls after the first are a
/// cheap `OnceLock` read.
///
/// # Errors
///
/// Returns [`ExecutorError::AlreadySet`] if a different executor was already
/// installed before this function ran.
pub fn init_workers_spawner() -> Result<(), ExecutorError> {
    let state = *SPAWNER_INIT.get_or_init(|| {
        match Executor::init_custom_executor(WorkersExecutor) {
            Ok(()) => InitState::Installed,
            Err(ExecutorError::AlreadySet) => InitState::AlreadySet,
        }
    });
    match state {
        InitState::Installed => Ok(()),
        InitState::AlreadySet => Err(ExecutorError::AlreadySet),
    }
}

/// Response body returned to `worker`'s `http::Response<WorkerBody>` adapter.
///
/// Ready pages and server functions use [`WorkerBody::Full`], exposing an
/// exact [`SizeHint`] so `workerd` can send the body without creating a JS
/// `ReadableStream`. Streaming `<Suspense>` pages keep the request's reactive
/// [`Scope`] alive until the final chunk is polled.
pub struct WorkerBody(InnerBody);

enum InnerBody {
    Full(Option<Bytes>),
    Stream {
        stream: Pin<Box<dyn Stream<Item = Bytes>>>,
        scope: Option<Scope>,
    },
}

impl std::fmt::Debug for WorkerBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.0 {
            InnerBody::Full(bytes) => {
                f.debug_tuple("WorkerBody::Full").field(bytes).finish()
            }
            InnerBody::Stream { .. } => f.write_str("WorkerBody::Stream(..)"),
        }
    }
}

impl WorkerBody {
    /// An empty full body.
    #[must_use]
    pub fn empty() -> Self {
        Self(InnerBody::Full(None))
    }

    /// A complete in-memory body.
    #[must_use]
    pub fn full(bytes: Bytes) -> Self {
        if bytes.is_empty() {
            Self::empty()
        } else {
            Self(InnerBody::Full(Some(bytes)))
        }
    }
}

impl HttpBody for WorkerBody {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        // SAFETY: `WorkerBody` is `Unpin` because `InnerBody::Full` holds
        // `Option<Bytes>` and `InnerBody::Stream` holds `Pin<Box<_>>` + `Owner`.
        let inner = &mut self.get_mut().0;
        match inner {
            InnerBody::Full(bytes) => {
                Poll::Ready(bytes.take().map(|data| Ok(Frame::data(data))))
            }
            InnerBody::Stream { stream, scope } => {
                let poll = match scope.as_ref() {
                    Some(scope) => {
                        scope.owner.with(|| stream.as_mut().poll_next(cx))
                    }
                    None => stream.as_mut().poll_next(cx),
                };
                match poll {
                    Poll::Pending => Poll::Pending,
                    Poll::Ready(Some(chunk)) => {
                        Poll::Ready(Some(Ok(Frame::data(chunk))))
                    }
                    Poll::Ready(None) => {
                        *scope = None;
                        Poll::Ready(None)
                    }
                }
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        matches!(&self.0, InnerBody::Full(None))
    }

    fn size_hint(&self) -> SizeHint {
        match &self.0 {
            InnerBody::Full(Some(bytes)) => SizeHint::with_exact(
                u64::try_from(bytes.len()).unwrap_or(u64::MAX),
            ),
            InnerBody::Full(None) => SizeHint::with_exact(0),
            InnerBody::Stream { .. } => SizeHint::default(),
        }
    }
}

/// Polls `future` with `owner` active on every poll so concurrent interleaved
/// Worker requests keep their own reactive context across `.await` points.
struct OwnerFuture<'a, F> {
    owner: &'a Owner,
    future: Pin<Box<F>>,
}

impl<'a, F: Future> OwnerFuture<'a, F> {
    fn new(owner: &'a Owner, future: F) -> Self {
        Self {
            owner,
            future: Box::pin(future),
        }
    }
}

impl<F: Future> Future for OwnerFuture<'_, F> {
    type Output = F::Output;

    fn poll(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Self::Output> {
        self.owner.with(|| self.future.as_mut().poll(cx))
    }
}

#[cfg(target_arch = "wasm32")]
fn clamp_delay(timeout: Duration) -> Duration {
    // `worker::Delay` converts to JS `setTimeout` milliseconds (`i32`).
    const MAX_MS: u128 = i32::MAX as u128;
    let ms = timeout.as_millis().clamp(1, MAX_MS);
    let ms = u64::try_from(ms).unwrap_or(u64::from(u32::MAX));
    Duration::from_millis(ms)
}

async fn read_body_with_policy<B>(
    mut body: B,
    headers: &HeaderMap,
    policy: BodyPolicy,
) -> Result<Bytes, Refused>
where
    B: HttpBody<Data = Bytes> + Unpin,
{
    let declared = request::content_length(headers)?;
    let max_bytes_u64 = u64::try_from(policy.max_bytes).unwrap_or(u64::MAX);
    if let Some(len) = declared
        && len > max_bytes_u64
    {
        return Err(Refused::TooLarge);
    }

    let collect = async {
        let capacity = declared
            .and_then(|len| usize::try_from(len).ok())
            .map_or(0, |len| len.min(policy.max_bytes));
        let mut first: Option<Bytes> = None;
        let mut buf: Vec<u8> = Vec::new();
        let mut total: usize = 0;

        while let Some(frame) =
            std::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await
        {
            let frame = frame.map_err(|_| Refused::Failed)?;
            let Ok(data) = frame.into_data() else {
                continue;
            };
            if data.is_empty() {
                continue;
            }
            total = total
                .checked_add(data.len())
                .filter(|&len| len <= policy.max_bytes)
                .ok_or(Refused::TooLarge)?;
            if buf.is_empty() && first.is_none() {
                first = Some(data);
            } else {
                if buf.is_empty() {
                    buf.reserve(capacity.max(total));
                    if let Some(prev) = first.take() {
                        buf.extend_from_slice(&prev);
                    }
                }
                buf.extend_from_slice(&data);
            }
        }
        Ok(match first {
            Some(only) if buf.is_empty() => only,
            _ => Bytes::from(buf),
        })
    };

    #[cfg(target_arch = "wasm32")]
    if let Some(timeout) = policy.timeout {
        let mut collect = std::pin::pin!(collect);
        let mut delay =
            std::pin::pin!(worker::Delay::from(clamp_delay(timeout)));
        return match futures::future::select(collect.as_mut(), delay.as_mut())
            .await
        {
            futures::future::Either::Left((result, _)) => result,
            futures::future::Either::Right(((), _)) => Err(Refused::TimedOut),
        };
    }

    collect.await
}

#[derive(Clone, Copy)]
enum BodyMode {
    Send,
    HeadOnly,
}

fn reply_to_http(
    mut reply: Reply,
    body_mode: BodyMode,
    scope: Option<Scope>,
) -> Response<WorkerBody> {
    let body = std::mem::replace(&mut reply.body, Body::Full(Bytes::new()));
    let worker_body = match body_mode {
        BodyMode::HeadOnly => {
            if let Body::Full(ref bytes) = body {
                reply
                    .headers
                    .entry(header::CONTENT_LENGTH)
                    .or_insert_with(|| HeaderValue::from(bytes.len()));
            }
            WorkerBody::empty()
        }
        BodyMode::Send => match body {
            Body::Full(bytes) => {
                reply
                    .headers
                    .entry(header::CONTENT_LENGTH)
                    .or_insert_with(|| HeaderValue::from(bytes.len()));
                WorkerBody::full(bytes)
            }
            Body::Stream(stream) => {
                WorkerBody(InnerBody::Stream { stream, scope })
            }
        },
    };
    let mut response = Response::new(worker_body);
    *response.status_mut() = reply.status;
    *response.headers_mut() = reply.headers;
    response
}

fn build_request_parts(
    method: &Method,
    target: &str,
    headers: &HeaderMap,
) -> Option<http::request::Parts> {
    let mut parts = Request::builder()
        .method(method.clone())
        .uri(target)
        .body(())
        .ok()?
        .into_parts()
        .0;
    parts.headers = headers.clone();
    Some(parts)
}

fn drain_axum_body(body: AxumBody, scope: Scope) -> (Body, Option<Scope>) {
    let mut body = body;
    let mut first: Option<Bytes> = None;
    let mut ready_chunks: Vec<Bytes> = Vec::new();
    let ended = scope.owner.with(|| {
        let mut cx = Context::from_waker(std::task::Waker::noop());
        loop {
            match axum::body::HttpBody::poll_frame(Pin::new(&mut body), &mut cx)
            {
                Poll::Ready(Some(Ok(frame))) => {
                    if let Ok(data) = frame.into_data() {
                        if !ready_chunks.is_empty() {
                            ready_chunks.push(data);
                        } else if let Some(prev) = first.take() {
                            ready_chunks.push(prev);
                            ready_chunks.push(data);
                        } else {
                            first = Some(data);
                        }
                    }
                }
                Poll::Ready(Some(Err(_))) => {}
                Poll::Ready(None) => break true,
                Poll::Pending => break false,
            }
        }
    });
    if ended && ready_chunks.is_empty() {
        (Body::Full(first.unwrap_or_default()), None)
    } else {
        if let Some(prev) = first {
            ready_chunks.push(prev);
        }
        let rest = body
            .into_data_stream()
            .filter_map(|chunk| ready(chunk.ok()));
        (
            Body::Stream(Box::pin(
                futures::stream::iter(ready_chunks).chain(rest),
            )),
            Some(scope),
        )
    }
}

fn new_ssr_scope() -> Scope {
    Scope {
        owner: Owner::new_root(Some(Arc::new(
            hydration_context::SsrSharedContext::new(),
        ))),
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

fn with_pending_data(
    html: impl Stream<Item = String> + 'static,
    nonce: Option<&str>,
) -> impl Stream<Item = String> + 'static {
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

async fn collect_html(
    owner: &Owner,
    html: impl Stream<Item = String>,
    mut rewrite: Option<Rewrite>,
) -> Bytes {
    let collected = OwnerFuture::new(owner, async {
        let mut html = std::pin::pin!(html);
        let mut page = String::new();
        while let Some(chunk) = html.next().await {
            match &mut rewrite {
                Some(rewrite) => page.push_str(&rewrite.chunk(chunk)),
                None => page.push_str(&chunk),
            }
        }
        page
    })
    .await;
    Bytes::from(collected)
}

impl App {
    /// Handles one Cloudflare Workers [`worker::HttpRequest`].
    pub async fn handle_worker(
        &self,
        request: worker::HttpRequest,
    ) -> Response<WorkerBody> {
        self.handle_worker_with_context(request, || {}).await
    }

    /// Handles one Cloudflare Workers [`worker::HttpRequest`], calling
    /// `provide_ctx` inside the request's reactive [`Owner`] so server
    /// functions and components can read Worker bindings (such as
    /// `worker::Env` via `leptos::prelude::provide_context`).
    pub async fn handle_worker_with_context(
        &self,
        request: worker::HttpRequest,
        provide_ctx: impl FnOnce(),
    ) -> Response<WorkerBody> {
        self.handle_http_request(request, provide_ctx).await
    }

    pub(crate) async fn handle_http_request<B>(
        &self,
        request: Request<B>,
        provide_ctx: impl FnOnce(),
    ) -> Response<WorkerBody>
    where
        B: HttpBody<Data = Bytes> + Unpin,
    {
        let (req_parts, req_body) = request.into_parts();
        let method = req_parts.method;
        let body_mode = if method == Method::HEAD {
            BodyMode::HeadOnly
        } else {
            BodyMode::Send
        };
        let target = req_parts
            .uri
            .path_and_query()
            .map_or("/", http::uri::PathAndQuery::as_str);
        let path = req_parts.uri.path();
        let headers = req_parts.headers;

        #[cfg(feature = "tracing")]
        let _span = tracing::info_span!(
            "request",
            method = %method,
            path = path,
        )
        .entered();

        let lookup = if matches!(body_mode, BodyMode::HeadOnly) {
            Method::GET
        } else {
            method
        };

        if let Some(handler) = self.server_fns.get(&(path, lookup.clone())) {
            return self
                .handle_worker_server_fn(
                    *handler,
                    lookup,
                    target,
                    path,
                    headers,
                    req_body,
                    body_mode,
                    provide_ctx,
                )
                .await;
        }

        if lookup != Method::GET {
            let reply = Reply::text("Method not allowed")
                .with_status(StatusCode::METHOD_NOT_ALLOWED);
            return reply_to_http(reply, body_mode, None);
        }

        if let Some(reply) = self.handle_static_get(path, target) {
            return reply_to_http(reply, body_mode, None);
        }

        self.handle_worker_page(
            lookup,
            target,
            path,
            headers,
            body_mode,
            provide_ctx,
        )
        .await
    }

    fn handle_static_get(&self, path: &str, target: &str) -> Option<Reply> {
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

    #[expect(
        clippy::too_many_arguments,
        reason = "internal dispatch helper forwarding decomposed request parts"
    )]
    async fn handle_worker_server_fn<B>(
        &self,
        handler: crate::ServerFnHandler,
        lookup: Method,
        target: &str,
        path: &str,
        headers: HeaderMap,
        req_body: B,
        body_mode: BodyMode,
        provide_ctx: impl FnOnce(),
    ) -> Response<WorkerBody>
    where
        B: HttpBody<Data = Bytes> + Unpin,
    {
        let body = if lookup == Method::GET {
            AxumBody::empty()
        } else {
            match read_body_with_policy(req_body, &headers, self.body).await {
                Ok(bytes) => AxumBody::from(bytes),
                Err(refused) => {
                    return reply_to_http(refusal(refused), body_mode, None);
                }
            }
        };
        let load_headers = lookup != Method::GET
            || self.headers == crate::RequestHeaders::Always
            || self.parts;
        let shared_headers = Arc::new(headers);
        let mut req = Request::new(body);
        if load_headers {
            *req.headers_mut() = (*shared_headers).clone();
        }
        let Ok(uri) = target.parse() else {
            return reply_to_http(internal_error(), body_mode, None);
        };
        *req.uri_mut() = uri;
        *req.method_mut() = lookup.clone();

        let scope = Scope::new();
        let overrides = WorkerOverrides::default();
        let parts = self
            .parts
            .then(|| build_request_parts(&lookup, target, &shared_headers))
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
        let (resp_parts, body) = response.into_parts();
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
                &shared_headers,
            );
        }

        let (body, scope_for_body) = drain_axum_body(body, scope);
        reply.body = body;
        reply_to_http(reply, body_mode, scope_for_body)
    }

    fn render_worker_stream(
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

    async fn handle_worker_page(
        &self,
        lookup: Method,
        target: &str,
        path: &str,
        headers: HeaderMap,
        body_mode: BodyMode,
        provide_ctx: impl FnOnce(),
    ) -> Response<WorkerBody> {
        let Some(page) = self.page.as_ref() else {
            return reply_to_http(
                Reply::text("Not found").with_status(StatusCode::NOT_FOUND),
                body_mode,
                None,
            );
        };

        let (slot, mode, status) = self.resolve_page_route(path, target);

        let shared_headers = Arc::new(headers);
        let parts = self
            .parts
            .then(|| build_request_parts(&lookup, target, &shared_headers))
            .flatten();
        let scope = new_ssr_scope();
        let overrides = WorkerOverrides::default();
        #[cfg(feature = "nonce")]
        let (mut policy, mut page_nonce) = (None, None);
        let mut prefetch = None;

        #[cfg(feature = "islands-router")]
        let navigation =
            slot.is_none() && shared_headers.contains_key("islands-router");
        #[cfg(feature = "islands-router")]
        let mode = if navigation && mode == Mode::OutOfOrder {
            Mode::InOrder
        } else {
            mode
        };

        #[cfg(feature = "tracing")]
        let _render_span =
            tracing::info_span!("render", mode = ?mode).entered();

        let html = scope.owner.with(|| {
            provide_context(WorkerRequestHeaders(Arc::clone(&shared_headers)));
            provide_context(overrides.clone());
            provide_context(RequestUrl::new(target));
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
            if let Some(parts) = parts {
                provide_context(parts);
            }
            provide_ctx();
            #[cfg(feature = "nonce")]
            let nonce_ref = page_nonce.as_deref();
            #[cfg(not(feature = "nonce"))]
            let nonce_ref: Option<&str> = None;
            self.render_worker_stream(page.as_ref(), mode, nonce_ref)
        });

        #[cfg(not(feature = "nonce"))]
        let page_nonce: Option<String> = None;
        let rewrite = build_rewrite(self.split.as_ref(), prefetch, page_nonce);

        if let Some(slot) = slot {
            let page = collect_html(&scope.owner, html, rewrite).await;
            self.cached.borrow_mut()[slot].1 = Some(page.clone());
            return reply_to_http(
                Reply::new(StatusCode::OK, HTML, page),
                body_mode,
                None,
            );
        }

        #[cfg_attr(
            not(feature = "nonce"),
            expect(
                unused_mut,
                reason = "mutated when nonce feature sets CSP header"
            )
        )]
        let mut reply = Reply::new(status, HTML, Bytes::new());
        #[cfg(feature = "nonce")]
        if let Some(policy) = policy {
            reply
                .headers
                .insert(header::CONTENT_SECURITY_POLICY, policy);
        }

        finish_worker_page(
            reply, mode, html, rewrite, scope, &overrides, body_mode,
        )
        .await
    }

    fn resolve_page_route(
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

fn build_rewrite(
    split: Option<&crate::split::Split>,
    prefetch: Option<leptos::PrefetchLazyFn>,
    page_nonce: Option<String>,
) -> Option<Rewrite> {
    (prefetch.is_some() || page_nonce.is_some()).then(|| Rewrite {
        split: split.cloned().zip(prefetch),
        crossorigin: page_nonce.as_ref().map(|nonce| {
            (
                format!("crossorigin=\"{nonce}\""),
                format!("crossorigin=\"\" nonce=\"{nonce}\""),
            )
        }),
        nonce: page_nonce,
    })
}

async fn finish_worker_page(
    mut reply: Reply,
    mode: Mode,
    html: impl Stream<Item = String> + 'static,
    rewrite: Option<Rewrite>,
    scope: Scope,
    overrides: &WorkerOverrides,
    body_mode: BodyMode,
) -> Response<WorkerBody> {
    if mode == Mode::Async {
        let page = collect_html(&scope.owner, html, rewrite).await;
        overrides.apply(&mut reply);
        reply.body = Body::Full(page);
        return reply_to_http(reply, body_mode, None);
    }

    let Body::Stream(mut stream) = page_body(html, rewrite) else {
        return reply_to_http(internal_error(), body_mode, None);
    };

    let mut only: Option<Bytes> = None;
    let mut ready_buf: Vec<u8> = Vec::new();
    let ended = scope.owner.with(|| {
        loop {
            match stream.next().now_or_never() {
                Some(Some(chunk)) if only.is_none() && ready_buf.is_empty() => {
                    only = Some(chunk);
                }
                Some(Some(chunk)) => {
                    if let Some(first) = only.take() {
                        ready_buf.extend_from_slice(&first);
                    }
                    ready_buf.extend_from_slice(&chunk);
                }
                Some(None) => break true,
                None => break false,
            }
        }
    });

    overrides.apply(&mut reply);

    if ended {
        let body = only.unwrap_or_else(|| Bytes::from(ready_buf));
        reply.body = Body::Full(body);
        return reply_to_http(reply, body_mode, None);
    }

    let prefix = if let Some(first) = only {
        vec![first]
    } else if !ready_buf.is_empty() {
        vec![Bytes::from(ready_buf)]
    } else {
        Vec::new()
    };
    reply.body =
        Body::Stream(Box::pin(futures::stream::iter(prefix).chain(stream)));
    reply_to_http(reply, body_mode, Some(scope))
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::{BodyExt, Full};

    #[test]
    fn worker_body_full_has_exact_size_hint_and_single_frame() {
        let body = WorkerBody::full(Bytes::from_static(b"hello"));
        assert!(!body.is_end_stream());
        assert_eq!(body.size_hint().exact(), Some(5));
        let collected = futures::executor::block_on(body.collect())
            .expect("infallible")
            .to_bytes();
        assert_eq!(&collected[..], b"hello");
    }

    #[test]
    fn worker_body_empty_is_end_stream() {
        let body = WorkerBody::empty();
        assert!(body.is_end_stream());
        assert_eq!(body.size_hint().exact(), Some(0));
    }

    #[test]
    fn concurrent_interleaved_requests_isolate_headers_and_response_options() {
        use std::cell::Cell;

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

        let app = App::new()
            .ssr(|| {
                let tag = crate::request_header("x-req-id")
                    .and_then(|v| v.to_str().ok().map(str::to_owned))
                    .unwrap_or_default();
                view! {
                    {Suspend::new(async move {
                        YieldOnce(false).await;
                        // Read headers again AFTER yielding across an interleaved request.
                        let after = crate::request_header("x-req-id")
                            .and_then(|v| v.to_str().ok().map(str::to_owned))
                            .unwrap_or_default();
                        if let Ok(val) = HeaderValue::from_str(&after) {
                            crate::use_response().insert_header(
                                http::HeaderName::from_static("x-echo"),
                                val,
                            );
                        }
                        format!("{tag}:{after}")
                    })}
                }
            })
            .mode(Mode::Async);

        let req_a = Request::builder()
            .uri("/")
            .header("x-req-id", "alpha")
            .body(Full::new(Bytes::new()))
            .expect("valid request");
        let req_b = Request::builder()
            .uri("/")
            .header("x-req-id", "beta")
            .body(Full::new(Bytes::new()))
            .expect("valid request");

        let seen = Cell::new(0usize);
        let (resp_a, resp_b) = futures::executor::block_on(async {
            futures::future::join(
                app.handle_http_request(req_a, || {
                    seen.set(seen.get() + 1);
                }),
                app.handle_http_request(req_b, || {
                    seen.set(seen.get() + 1);
                }),
            )
            .await
        });

        assert_eq!(seen.get(), 2);
        assert_eq!(resp_a.status(), StatusCode::OK);
        assert_eq!(resp_b.status(), StatusCode::OK);
        assert_eq!(
            resp_a.headers().get("x-echo").and_then(|v| v.to_str().ok()),
            Some("alpha")
        );
        assert_eq!(
            resp_b.headers().get("x-echo").and_then(|v| v.to_str().ok()),
            Some("beta")
        );

        let body_a = futures::executor::block_on(resp_a.into_body().collect())
            .expect("infallible")
            .to_bytes();
        let body_b = futures::executor::block_on(resp_b.into_body().collect())
            .expect("infallible")
            .to_bytes();
        assert!(
            std::str::from_utf8(&body_a)
                .expect("utf8")
                .contains("alpha:alpha")
        );
        assert!(
            std::str::from_utf8(&body_b)
                .expect("utf8")
                .contains("beta:beta")
        );
    }

    #[test]
    fn body_policy_enforces_max_bytes_and_bad_content_length() {
        let mut bad_headers = HeaderMap::new();
        bad_headers.insert(
            header::CONTENT_LENGTH,
            HeaderValue::from_static("not-a-number"),
        );
        let err = futures::executor::block_on(read_body_with_policy(
            Full::new(Bytes::from_static(b"hi")),
            &bad_headers,
            BodyPolicy::default(),
        ));
        assert_eq!(err, Err(Refused::BadLength));

        let err = futures::executor::block_on(read_body_with_policy(
            Full::new(Bytes::from_static(b"0123456789")),
            &HeaderMap::new(),
            BodyPolicy {
                max_bytes: 4,
                timeout: None,
            },
        ));
        assert_eq!(err, Err(Refused::TooLarge));
    }

    #[test]
    fn get_server_fn_honors_request_headers_policy() {
        #[server(
            input = leptos::server_fn::codec::GetUrl,
            output = leptos::server_fn::codec::Json,
            endpoint = "worker_get_json"
        )]
        async fn worker_get_json() -> Result<String, ServerFnError> {
            ready(()).await;
            Ok("ok".to_owned())
        }

        let default_app = App::new().server_fn::<WorkerGetJson>();
        let req = Request::builder()
            .method(Method::GET)
            .uri("/api/worker_get_json")
            .header(header::ACCEPT, "text/html")
            .body(Full::new(Bytes::new()))
            .expect("request");
        let resp = futures::executor::block_on(
            default_app.handle_http_request(req, || {}),
        );
        assert_eq!(resp.status(), StatusCode::OK);
        let body = futures::executor::block_on(resp.into_body().collect())
            .expect("body")
            .to_bytes();
        assert_eq!(body.as_ref(), b"\"ok\"");

        let always_app = App::new()
            .request_headers(crate::RequestHeaders::Always)
            .server_fn::<WorkerGetJson>();
        let req = Request::builder()
            .method(Method::GET)
            .uri("/api/worker_get_json")
            .header(header::ACCEPT, "text/html")
            .body(Full::new(Bytes::new()))
            .expect("request");
        let resp = futures::executor::block_on(
            always_app.handle_http_request(req, || {}),
        );
        assert_eq!(resp.status(), StatusCode::FOUND);
        assert_eq!(
            resp.headers()
                .get(header::LOCATION)
                .and_then(|v| v.to_str().ok()),
            Some("/")
        );
    }
}
