//! Every `wasi:http` call the adapter makes for the incoming request and
//! its response lives in this file.

use crate::{
    exec,
    request::{BodyChunkStream, BodyPolicy, Refused, Source},
};
use bytes::Bytes;
use futures::Stream;
use http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use std::{
    future::Future,
    pin::Pin,
    task::{Context, Poll},
};
use wasi::{
    clocks::monotonic_clock,
    http::types::{
        ErrorCode, Fields, IncomingBody, IncomingRequest, Method as WasiMethod,
        OutgoingBody, OutgoingResponse, ResponseOutparam,
    },
    io::{
        poll,
        streams::{InputStream, OutputStream, StreamError},
    },
};

pub(crate) fn method(request: &IncomingRequest) -> Method {
    match request.method() {
        WasiMethod::Get => Method::GET,
        WasiMethod::Head => Method::HEAD,
        WasiMethod::Post => Method::POST,
        WasiMethod::Put => Method::PUT,
        WasiMethod::Delete => Method::DELETE,
        WasiMethod::Connect => Method::CONNECT,
        WasiMethod::Options => Method::OPTIONS,
        WasiMethod::Trace => Method::TRACE,
        WasiMethod::Patch => Method::PATCH,
        WasiMethod::Other(name) => {
            Method::from_bytes(name.as_bytes()).unwrap_or(Method::GET)
        }
    }
}

impl Source for IncomingRequest {
    fn headers(&self) -> HeaderMap {
        let entries = IncomingRequest::headers(self).entries();
        let mut headers = HeaderMap::with_capacity(entries.len());
        for (name, value) in entries {
            if let (Ok(name), Ok(value)) = (
                HeaderName::from_bytes(name.as_bytes()),
                HeaderValue::from_bytes(&value),
            ) {
                headers.append(name, value);
            }
        }
        headers
    }

    fn has_header(&self, name: &str) -> bool {
        IncomingRequest::headers(self).has(name)
    }

    fn body(&self, policy: BodyPolicy) -> Result<Bytes, Refused> {
        let body = self.consume().map_err(|()| Refused::Failed)?;
        let stream = body.stream().map_err(|()| Refused::Failed)?;
        let deadline = policy.timeout.map(|timeout| {
            let nanos = u64::try_from(timeout.as_nanos()).unwrap_or(u64::MAX);
            monotonic_clock::now().saturating_add(nanos)
        });
        let mut bytes = Vec::new();
        loop {
            // Without a deadline one blocking read per chunk is cheapest.
            let read = match deadline {
                None => stream.blocking_read(64 * 1024),
                Some(_) => stream.read(64 * 1024),
            };
            match read {
                Ok(chunk) if chunk.is_empty() => {
                    if let Some(deadline) = deadline {
                        let ready = stream.subscribe();
                        let timer =
                            monotonic_clock::subscribe_instant(deadline);
                        if !poll::poll(&[&ready, &timer]).contains(&0) {
                            return Err(Refused::TimedOut);
                        }
                    }
                }
                Ok(chunk) => {
                    if bytes.len() + chunk.len() > policy.max_bytes {
                        return Err(Refused::TooLarge);
                    }
                    bytes.extend_from_slice(&chunk);
                }
                Err(StreamError::Closed) => break,
                Err(StreamError::LastOperationFailed(_)) => {
                    return Err(Refused::Failed);
                }
            }
        }
        drop(stream);
        Ok(bytes.into())
    }

    fn body_stream(
        &self,
        policy: BodyPolicy,
    ) -> Option<Result<BodyChunkStream, Refused>> {
        let Ok(body) = self.consume() else {
            return Some(Err(Refused::Failed));
        };
        let Ok(stream) = body.stream() else {
            return Some(Err(Refused::Failed));
        };
        let deadline = policy.timeout.map(|timeout| {
            let nanos = u64::try_from(timeout.as_nanos()).unwrap_or(u64::MAX);
            monotonic_clock::now().saturating_add(nanos)
        });
        Some(Ok(Box::pin(SendWasiBodyStream(WasiInputBodyStream {
            // Field drop order matters: pollables drop before `stream` before `_body`.
            pending_wait: None,
            pending_timer: None,
            stream,
            _body: body,
            deadline,
            done: false,
        }))))
    }
}

struct WasiInputBodyStream {
    pending_wait: Option<exec::Wait>,
    pending_timer: Option<exec::Wait>,
    stream: InputStream,
    _body: IncomingBody,
    deadline: Option<u64>,
    done: bool,
}

struct SendWasiBodyStream(WasiInputBodyStream);

// SAFETY: `wasi` Preview 2 guests are single-threaded (`wasm32-wasip2` without
// atomics); the stream is only polled inside `exec::drive` on the request thread.
unsafe impl Send for SendWasiBodyStream {}

impl Stream for SendWasiBodyStream {
    type Item = Result<Bytes, Refused>;

    fn poll_next(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Self::Item>> {
        let this = &mut self.as_mut().get_mut().0;
        if this.done {
            return Poll::Ready(None);
        }
        if let Some(timer) = this.pending_timer.as_mut()
            && Pin::new(timer).poll(cx).is_ready()
        {
            this.done = true;
            this.pending_wait = None;
            this.pending_timer = None;
            return Poll::Ready(Some(Err(Refused::TimedOut)));
        }
        if let Some(wait) = this.pending_wait.as_mut() {
            if Pin::new(wait).poll(cx).is_pending() {
                return Poll::Pending;
            }
            this.pending_wait = None;
        }
        match this.stream.read(64 * 1024) {
            Ok(chunk) if !chunk.is_empty() => {
                Poll::Ready(Some(Ok(Bytes::from(chunk))))
            }
            Ok(_) => {
                if let Some(dl) = this.deadline
                    && monotonic_clock::now() >= dl
                {
                    this.done = true;
                    this.pending_timer = None;
                    return Poll::Ready(Some(Err(Refused::TimedOut)));
                }
                let mut wait = exec::wait(this.stream.subscribe());
                let _ = Pin::new(&mut wait).poll(cx);
                this.pending_wait = Some(wait);
                if let Some(dl) = this.deadline
                    && this.pending_timer.is_none()
                {
                    let mut timer =
                        exec::wait(monotonic_clock::subscribe_instant(dl));
                    if Pin::new(&mut timer).poll(cx).is_ready() {
                        this.done = true;
                        this.pending_wait = None;
                        return Poll::Ready(Some(Err(Refused::TimedOut)));
                    }
                    this.pending_timer = Some(timer);
                }
                Poll::Pending
            }
            Err(StreamError::Closed) => {
                this.done = true;
                this.pending_timer = None;
                Poll::Ready(None)
            }
            Err(StreamError::LastOperationFailed(_)) => {
                this.done = true;
                this.pending_timer = None;
                Poll::Ready(Some(Err(Refused::Failed)))
            }
        }
    }
}

/// Writes one response. `start` sends the head, `write` sends and flushes
/// body bytes, `finish` ends the body.
pub(crate) struct Sink {
    out: Option<ResponseOutparam>,
    body: Option<(OutgoingBody, OutputStream)>,
    failed: bool,
}

impl Sink {
    pub(crate) fn new(out: ResponseOutparam) -> Self {
        Self {
            out: Some(out),
            body: None,
            failed: false,
        }
    }

    pub(crate) fn started(&self) -> bool {
        self.out.is_none()
    }

    pub(crate) fn start(&mut self, status: StatusCode, headers: &HeaderMap) {
        let Some(out) = self.out.take() else { return };
        let fields: Vec<(String, Vec<u8>)> = headers
            .iter()
            .map(|(name, value)| {
                (name.as_str().to_owned(), value.as_bytes().to_vec())
            })
            .collect();
        let prepared = Fields::from_list(&fields).ok().and_then(|fields| {
            let response = OutgoingResponse::new(fields);
            if status != StatusCode::OK {
                response.set_status_code(status.as_u16()).ok()?;
            }
            let body = response.body().ok()?;
            let stream = body.write().ok()?;
            Some((response, body, stream))
        });
        if let Some((response, body, stream)) = prepared {
            ResponseOutparam::set(out, Ok(response));
            self.body = Some((body, stream));
        } else {
            ResponseOutparam::set(out, Err(ErrorCode::InternalError(None)));
            self.failed = true;
        }
    }

    pub(crate) fn write(&mut self, bytes: &[u8]) {
        let Some((_, stream)) = &self.body else {
            return;
        };
        // `blocking-write-and-flush` takes at most 4096 bytes per call.
        for chunk in bytes.chunks(4096) {
            if self.failed || stream.blocking_write_and_flush(chunk).is_err() {
                self.failed = true;
                return;
            }
        }
    }

    /// Leaves an unused outparam to the host without a drop call.
    pub(crate) fn forget(mut self) {
        std::mem::forget(self.out.take());
    }

    /// Ends the body. Without this the host reports a truncated response.
    pub(crate) fn finish(&mut self) {
        if let Some((body, stream)) = self.body.take() {
            drop(stream);
            if !self.failed {
                let _ = OutgoingBody::finish(body, None);
            }
        }
    }
}
