//! Live-connection coverage for the serve harness's graceful shutdown:
//! an idle keep-alive connection must not hold the drain open, while a
//! request in flight when the signal arrives must complete in full. This
//! lives in its own integration test process because the serve executor
//! is process-global state - in-process parallel tests cannot install it
//! reliably, and the signal is process-wide by nature.

#![cfg(all(feature = "serve", unix))]
#![expect(
    clippy::unwrap_used,
    clippy::panic,
    reason = "a failed unwrap or explicit panic in an integration test should abort the test"
)]

use bytes::Bytes;
use http::{Request, Response};
use hyper::body::Incoming;
use leptos_wasi::response::Body;
use leptos_wasi::serve::run;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

// Reads until `marker` appears in the accumulated bytes or the peer
// closes. Raw parsing is deliberate: the assertions are about what
// arrives over the wire, not about a client library's view of it.
async fn read_until(stream: &mut TcpStream, marker: &'static [u8]) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        match stream.read(&mut chunk).await {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if buf.windows(marker.len()).any(|w| w == marker) {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    buf
}

// The graceful-shutdown contract in one timeline. Both halves regress
// invisibly without coverage - the join-set version of this server hung
// the drain on the idle connection, and the signal-per-iteration version
// could lose the signal entirely.
#[tokio::test]
async fn shutdown_completes_in_flight_and_closes_idle() {
    let probe = std::net::TcpListener::bind("127.0.0.1:0").expect("bind probe");
    let addr = probe.local_addr().expect("local addr");
    drop(probe);

    let slow_entered = std::sync::Arc::new(tokio::sync::Notify::new());
    let handler_notify = slow_entered.clone();
    let server = tokio::spawn(run(addr, move |request: Request<Incoming>| {
        let slow = request.uri().path() == "/slow";
        let entered = handler_notify.clone();
        async move {
            if slow {
                // Handshake, not timing: the test signals only after this
                // fires, so the request is provably in flight at shutdown.
                entered.notify_one();
                tokio::time::sleep(Duration::from_millis(600)).await;
            }
            let body = if slow { "slow-done" } else { "fast" };
            Ok::<_, std::io::Error>(Response::new(Body::Sync(Bytes::from(
                body,
            ))))
        }
    }));

    // The spawned server task binds asynchronously; connect only once the
    // listener is actually accepting.
    let mut idle = None;
    for _ in 0..50 {
        match TcpStream::connect(addr).await {
            Ok(stream) => {
                idle = Some(stream);
                break;
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
        }
    }
    // Connection A: one fast request, then held open as an idle
    // keep-alive. A completed response also proves the accept loop - and
    // therefore the registered signal handler - is live, which is what
    // makes raising SIGTERM at this process safe below.
    let mut idle = idle.expect("server never started accepting");
    idle.write_all(b"GET /fast HTTP/1.1\r\nHost: x\r\n\r\n")
        .await
        .expect("write fast");
    let fast = tokio::time::timeout(
        Duration::from_secs(3),
        read_until(&mut idle, b"fast"),
    )
    .await
    .expect("fast response never arrived - server accepted but did not answer");
    assert!(
        fast.windows(4).any(|w| w == b"fast"),
        "fast response never arrived: {}",
        String::from_utf8_lossy(&fast)
    );

    // Connection B: the slow request, in flight when the signal lands.
    let mut inflight = TcpStream::connect(addr).await.expect("connect slow");
    inflight
        .write_all(b"GET /slow HTTP/1.1\r\nHost: x\r\n\r\n")
        .await
        .expect("write slow");
    let slow_reader = tokio::spawn(async move {
        let buf = read_until(&mut inflight, b"slow-done").await;
        (buf, inflight)
    });

    tokio::time::timeout(Duration::from_secs(3), slow_entered.notified())
        .await
        .expect("slow handler never entered - cannot prove in-flight shutdown");
    // SIGTERM is the container-platform contract the implementation
    // listens for. tokio's registered handler consumes it, so the test
    // process survives; if the handler were missing the process would
    // die - which is itself the regression this test exists to catch,
    // so no safer signal can substitute.
    let status = std::process::Command::new("kill")
        .args(["-TERM", &std::process::id().to_string()])
        .status()
        .expect("kill invocation");
    assert!(status.success());

    // Half one: the in-flight response completes in full.
    let (slow_buf, _) =
        tokio::time::timeout(Duration::from_secs(3), slow_reader)
            .await
            .expect("in-flight response timed out")
            .expect("reader task panicked");
    assert!(
        slow_buf.windows(9).any(|w| w == b"slow-done"),
        "in-flight response did not complete: {}",
        String::from_utf8_lossy(&slow_buf)
    );

    // Half two: the drain does not wait on the idle keep-alive. The
    // server future resolving is the assertion; a hung drain was the
    // exact failure of the join-set implementation.
    tokio::time::timeout(Duration::from_secs(3), server)
        .await
        .expect("server did not drain - idle keep-alive held it open")
        .expect("server task panicked")
        .expect("server returned an error");

    // And the idle connection is actually closed, not just ignored.
    let mut chunk = [0u8; 16];
    let closed =
        tokio::time::timeout(Duration::from_secs(2), idle.read(&mut chunk))
            .await;
    match closed {
        // EOF or reset: the close was actually observed.
        Ok(Ok(0)) | Ok(Err(_)) => {}
        Ok(Ok(n)) => {
            panic!("idle keep-alive still readable after shutdown ({n} bytes)")
        }
        Err(_) => {
            panic!("idle keep-alive close never observed - read timed out")
        }
    }
}
