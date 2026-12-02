//! Native HTTP server harness for container-shaped platforms.
//!
//! Cloud Run, Azure Container Apps, Fly, a bare VPS - every target that
//! hands the application a port and expects it to listen is the same shape:
//! no wasm, no event envelope, just HTTP. This module bundles the boilerplate
//! those targets share into one harness: install the tokio spawner, bind the
//! listener, serve each connection with hyper, stop accepting on the
//! shutdown signal so the platform's termination grace period belongs to
//! in-flight requests.
//!
//! Applications that need their own listener logic - TLS termination,
//! multiple sockets, integration into an existing server - use
//! [`Handler`](crate::handler::serve::Handler) directly and drive hyper
//! themselves; the harness is convenience, not a cage.

use crate::executor::init_serve_spawner;
use crate::response::Body;
use http::{Request, Response};
use hyper::body::Incoming;
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto;
use thiserror::Error;

// Hardening note: hyper without a timer imposes no deadline on receiving
// complete HTTP/1 headers, so a client can hold a socket open indefinitely
// before the request-body policy ever applies. Container platforms front
// the listener with their own ingress timeout, which is the deployment
// shape this harness targets; applications exposing the listener directly
// should drive [`Handler`](crate::handler::serve::Handler) themselves with
// a hyper `Timer` rather than relying on the convenience harness.

/// Errors returned by the bundled server harness.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ServeError {
    /// The tokio spawner could not be installed because a different
    /// executor was already initialized.
    #[error("failed to install the tokio spawner: {0}")]
    Spawner(#[from] crate::executor::ExecutorError),

    /// Binding the listen socket failed.
    #[error("failed to bind the listener: {0}")]
    Bind(#[source] std::io::Error),
}

/// Serves `service` on `addr` until the shutdown signal, then stops accepting.
///
/// `service` is called once per request and typically builds a
/// [`Handler`](crate::handler::serve::Handler), registers server functions
/// and routes on it, and renders. Connections already in flight when the
/// signal arrives are left to finish: the process exits only when they do,
/// which is exactly what container platforms expect during their
/// termination grace period. The signal is SIGTERM or SIGINT on unix and
/// Ctrl+C elsewhere, matching what Cloud Run and Kubernetes send.
///
/// # Errors
///
/// Returns [`ServeError::Spawner`] if a different executor was installed
/// first, or [`ServeError::Bind`] if the socket cannot be bound.
pub async fn run<F, Fut, E>(
    addr: impl Into<std::net::SocketAddr>,
    service: F,
) -> Result<(), ServeError>
where
    F: Fn(Request<Incoming>) -> Fut + Clone + Send + 'static,
    Fut: std::future::Future<Output = Result<Response<Body>, E>>
        + Send
        + 'static,
    E: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    init_serve_spawner()?;
    let listener = tokio::net::TcpListener::bind(addr.into())
        .await
        .map_err(ServeError::Bind)?;

    // The shutdown future is created once and pinned outside the loop:
    // recreating it per iteration would open a window where a signal that
    // fires between a completed accept and the next registration is never
    // observed, because tokio's signal streams only deliver notifications
    // that arrive while a receiver exists. The select is biased so a
    // signal that is already pending wins over a simultaneous accept -
    // otherwise the loop could keep accepting while shutdown waits.
    let shutdown = shutdown_signal();
    tokio::pin!(shutdown);
    // Connections are watched rather than join-setted. The watcher is
    // what makes the drain below able to finish: when the signal fires it
    // tells every hyper connection to close after its current request, so
    // an idle keep-alive cannot hold the process open. Detaching the
    // spawned tasks is deliberate - a join set nobody polls during normal
    // operation accumulates one record per completed connection for the
    // process lifetime, and the watcher already knows how to wait for
    // every connection it tracks.
    let graceful = hyper_util::server::graceful::GracefulShutdown::new();

    loop {
        tokio::select! {
            biased;
            () = &mut shutdown => break,
            accepted = listener.accept() => {
                let Ok((stream, _peer)) = accepted else {
                    continue;
                };
                let service = service.clone();
                let io = TokioIo::new(stream);
                let service_fn = hyper::service::service_fn(move |request| {
                    let response = service(request);
                    async move {
                        response.await.map(|response| {
                            response.map(|body| {
                                // `throw_error::Error` deliberately implements
                                // no `std::error::Error`, which hyper requires
                                // of body streams; rewrap the failure into an
                                // io error. A body that fails mid-stream kills
                                // the connection either way, so the
                                // representation only carries the message.
                                http_body_util::BodyExt::map_err(body, |error| {
                                    std::io::Error::other(error.to_string())
                                })
                            })
                        })
                    }
                });
                // A connection-level error - the client vanished, the
                // protocol was violated - ends that connection only; it is
                // not a server failure, and the detached task simply drops it.
                //  borrows the builder, so the connection
                // is converted to its owned form before crossing into the
                // task - the same shape hyper-util's graceful example uses.
                let connection = auto::Builder::new(TokioExecutor::new())
                    .serve_connection(io, service_fn)
                    .into_owned();
                tokio::spawn(graceful.watch(connection));
            }
        }
    }

    // Stopping the accept loop is only half of the shutdown contract; the
    // other half is that connections already in flight finish before the
    // process exits. `shutdown` first signals every watched connection to
    // close gracefully - in-flight responses complete, idle keep-alives
    // close instead of hanging the drain - and then resolves when the last
    // one does, which is what makes the platform's termination grace
    // period belong to in-flight requests rather than cutting them off.
    // The platform's own deadline (SIGKILL after the grace period) is the
    // outer bound, so this wait needs no timeout of its own.
    drop(listener);
    graceful.shutdown().await;
    Ok(())
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        // unix SIGTERM is the container-platform shutdown contract; SIGINT
        // covers the interactive Ctrl+C case. Either one ends the accept
        // loop, so listen for both rather than first-one-wins racily.
        use tokio::signal::unix::{SignalKind, signal};
        // Signal registration failing is exotic enough that waiting on
        // ctrl-c alone is the honest fallback either way.
        let Ok(mut term) = signal(SignalKind::terminate()) else {
            let _ = tokio::signal::ctrl_c().await;
            return;
        };
        let Ok(mut int) = signal(SignalKind::interrupt()) else {
            let _ = tokio::signal::ctrl_c().await;
            return;
        };
        tokio::select! {
            _ = term.recv() => {}
            _ = int.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
