//! Incremental HTTP/1.1 request-body reader for streaming uploads in the
//! custom Wasmtime host (`Transfer-Encoding: chunked` and `Content-Length > 64 KiB`).

use std::sync::Arc;

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::{Notify, mpsc};
use tokio::time::Instant;

use crate::imports::StreamBodyError;

pub(crate) const STREAM_BODY_THRESHOLD: usize = 64 * 1024;
pub(crate) const STREAM_CHANNEL_CAPACITY: usize = 8;
const STREAM_CHUNK_BYTES: usize = 64 * 1024;
const MAX_CHUNK_LINE_BYTES: usize = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StreamBodyMode {
    Fixed(usize),
    Chunked,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct StreamBodyConfig {
    pub mode: StreamBodyMode,
    pub max_body: usize,
    pub deadline: Instant,
    pub max_trailer_bytes: usize,
}

/// Ensures the guest poll loop wakes if the reader task finishes or is aborted.
struct NotifyOnDrop(Arc<Notify>);

impl Drop for NotifyOnDrop {
    fn drop(&mut self) {
        self.0.notify_waiters();
    }
}

/// Reads a streaming request body from `reader` into `tx` while waking `notify`
/// on each chunk or terminal event.
///
/// Returns `Some((reader, leftover))` when the request body reaches clean EOF
/// so the connection can be reused for HTTP/1.1 keep-alive; returns `None` on
/// framing error, timeout, size overflow, disconnect, or receiver drop.
pub(crate) async fn read_stream_body<R: AsyncRead + Unpin + 'static>(
    mut reader: R,
    mut buf: Vec<u8>,
    config: StreamBodyConfig,
    tx: mpsc::Sender<std::result::Result<Vec<u8>, StreamBodyError>>,
    notify: Arc<Notify>,
) -> Option<(R, Vec<u8>)> {
    let _wake_on_drop = NotifyOnDrop(Arc::clone(&notify));
    let deadline = config.deadline;
    let outcome = match config.mode {
        StreamBodyMode::Fixed(total) => {
            read_fixed(&mut reader, &mut buf, total, deadline, &tx, &notify)
                .await
        }
        StreamBodyMode::Chunked => {
            read_chunked(
                &mut reader,
                &mut buf,
                config.max_body,
                config.max_trailer_bytes,
                deadline,
                &tx,
                &notify,
            )
            .await
        }
    };
    match outcome {
        Ok(()) => Some((reader, buf)),
        Err(Some(err)) => {
            let _ = tx.send(Err(err)).await;
            notify.notify_waiters();
            None
        }
        Err(None) => None,
    }
}

async fn fill_buf<R: AsyncRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    deadline: Instant,
) -> Result<(), Option<StreamBodyError>> {
    if buf.capacity() - buf.len() < 8192 {
        buf.reserve(16 * 1024);
    }
    match tokio::time::timeout_at(deadline, reader.read_buf(buf)).await {
        Ok(Ok(0) | Err(_)) => Err(Some(StreamBodyError::Disconnected)),
        Ok(Ok(_)) => Ok(()),
        Err(_) => Err(Some(StreamBodyError::TimedOut)),
    }
}

async fn send_chunk(
    tx: &mpsc::Sender<std::result::Result<Vec<u8>, StreamBodyError>>,
    notify: &Notify,
    chunk: Vec<u8>,
) -> Result<(), Option<StreamBodyError>> {
    tx.send(Ok(chunk)).await.map_err(|_| None)?;
    notify.notify_waiters();
    Ok(())
}

async fn read_fixed<R: AsyncRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    mut remaining: usize,
    deadline: Instant,
    tx: &mpsc::Sender<std::result::Result<Vec<u8>, StreamBodyError>>,
    notify: &Notify,
) -> Result<(), Option<StreamBodyError>> {
    while remaining > 0 {
        if buf.is_empty() {
            fill_buf(reader, buf, deadline).await?;
        }
        let take = buf.len().min(remaining).min(STREAM_CHUNK_BYTES);
        let chunk = if take == buf.len() {
            std::mem::take(buf)
        } else {
            buf.drain(..take).collect()
        };
        remaining -= take;
        send_chunk(tx, notify, chunk).await?;
    }
    Ok(())
}

async fn read_chunked<R: AsyncRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_body: usize,
    max_trailer_bytes: usize,
    deadline: Instant,
    tx: &mpsc::Sender<std::result::Result<Vec<u8>, StreamBodyError>>,
    notify: &Notify,
) -> Result<(), Option<StreamBodyError>> {
    let mut seen: usize = 0;
    loop {
        let crlf = read_until_crlf(reader, buf, MAX_CHUNK_LINE_BYTES, deadline)
            .await?;
        let chunk_size = parse_chunk_size_line(buf, crlf)?;
        buf.drain(..crlf + 2);
        if chunk_size == 0 {
            read_trailers(reader, buf, max_trailer_bytes, deadline).await?;
            return Ok(());
        }
        let Some(next_seen) = seen.checked_add(chunk_size) else {
            return Err(Some(StreamBodyError::TooLarge));
        };
        if next_seen > max_body {
            return Err(Some(StreamBodyError::TooLarge));
        }
        seen = next_seen;
        let mut remaining = chunk_size;
        while remaining > 0 {
            if buf.is_empty() {
                fill_buf(reader, buf, deadline).await?;
            }
            let take = buf.len().min(remaining).min(STREAM_CHUNK_BYTES);
            let chunk = if take == buf.len() {
                std::mem::take(buf)
            } else {
                buf.drain(..take).collect()
            };
            remaining -= take;
            send_chunk(tx, notify, chunk).await?;
        }
        while buf.len() < 2 {
            fill_buf(reader, buf, deadline).await?;
        }
        if &buf[..2] != b"\r\n" {
            return Err(Some(StreamBodyError::BadFraming));
        }
        buf.drain(..2);
    }
}

async fn read_until_crlf<R: AsyncRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_line: usize,
    deadline: Instant,
) -> Result<usize, Option<StreamBodyError>> {
    loop {
        if let Some(pos) = find_crlf(buf) {
            if pos > max_line {
                return Err(Some(StreamBodyError::BadFraming));
            }
            return Ok(pos);
        }
        if buf.len() > max_line {
            return Err(Some(StreamBodyError::BadFraming));
        }
        fill_buf(reader, buf, deadline).await?;
    }
}

async fn read_trailers<R: AsyncRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_trailer_bytes: usize,
    deadline: Instant,
) -> Result<(), Option<StreamBodyError>> {
    let mut seen_bytes: usize = 0;
    loop {
        let limit = max_trailer_bytes.saturating_sub(seen_bytes);
        let crlf = read_until_crlf(reader, buf, limit, deadline).await?;
        seen_bytes = seen_bytes.saturating_add(crlf + 2);
        if seen_bytes > max_trailer_bytes {
            return Err(Some(StreamBodyError::BadFraming));
        }
        buf.drain(..crlf + 2);
        if crlf == 0 {
            return Ok(());
        }
    }
}

fn find_crlf(buf: &[u8]) -> Option<usize> {
    buf.windows(2).position(|w| w == b"\r\n")
}

fn parse_chunk_size_line(
    buf: &[u8],
    crlf: usize,
) -> Result<usize, Option<StreamBodyError>> {
    let line = &buf[..crlf];
    let size_part = line
        .split(|b| *b == b';')
        .next()
        .unwrap_or(line)
        .trim_ascii();
    let size_str = std::str::from_utf8(size_part)
        .map_err(|_| Some(StreamBodyError::BadFraming))?;
    if size_str.is_empty() || !size_str.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Some(StreamBodyError::BadFraming));
    }
    usize::from_str_radix(size_str, 16)
        .map_err(|_| Some(StreamBodyError::TooLarge))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::io::AsyncWriteExt;
    use tokio::net::{TcpListener, TcpStream};

    async fn tcp_pair() -> (tokio::net::tcp::OwnedReadHalf, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let client = TcpStream::connect(addr).await.expect("connect");
        let (server, _) = listener.accept().await.expect("accept");
        let (reader, _) = server.into_split();
        (reader, client)
    }

    #[tokio::test]
    async fn chunked_decodes_extensions_trailers_and_leftover() {
        let (reader, mut client) = tcp_pair().await;
        let (tx, mut rx) = mpsc::channel(4);
        let notify = Arc::new(Notify::new());

        let writer = tokio::spawn(async move {
            client
                .write_all(b"5;ext=1\r\nhello\r\n")
                .await
                .expect("write chunk 1");
            tokio::time::sleep(Duration::from_millis(10)).await;
            client
                .write_all(
                    b"6\r\n world\r\n0\r\nX-Checksum: abc\r\n\r\nGET /next",
                )
                .await
                .expect("write chunk 2");
            client
        });

        let reader_handle = tokio::spawn(read_stream_body(
            reader,
            Vec::new(),
            StreamBodyConfig {
                mode: StreamBodyMode::Chunked,
                max_body: 1024,
                deadline: Instant::now() + Duration::from_secs(2),
                max_trailer_bytes: 4096,
            },
            tx,
            notify,
        ));

        let mut received = Vec::new();
        while let Some(item) = rx.recv().await {
            received.extend_from_slice(&item.expect("chunk ok"));
        }
        assert_eq!(received, b"hello world");

        let (_client, done) = tokio::join!(writer, reader_handle);
        let (_, leftover) = done.expect("join").expect("clean EOF");
        assert_eq!(leftover, b"GET /next");
    }

    #[tokio::test]
    async fn chunked_enforces_max_body_and_bad_framing() {
        let (reader, mut client) = tcp_pair().await;
        let (tx, mut rx) = mpsc::channel(4);
        let notify = Arc::new(Notify::new());

        client
            .write_all(b"4\r\nabcd\r\n4\r\nefgh\r\n0\r\n\r\n")
            .await
            .expect("write");

        let done = read_stream_body(
            reader,
            Vec::new(),
            StreamBodyConfig {
                mode: StreamBodyMode::Chunked,
                max_body: 6,
                deadline: Instant::now() + Duration::from_secs(2),
                max_trailer_bytes: 4096,
            },
            tx,
            notify,
        )
        .await;
        assert!(done.is_none());
        assert_eq!(rx.recv().await, Some(Ok(b"abcd".to_vec())));
        assert_eq!(rx.recv().await, Some(Err(StreamBodyError::TooLarge)));

        let (reader, mut client) = tcp_pair().await;
        let (tx, mut rx) = mpsc::channel(4);
        let notify = Arc::new(Notify::new());
        client
            .write_all(b"3\r\nabcXX0\r\n\r\n")
            .await
            .expect("write bad crlf");
        let done = read_stream_body(
            reader,
            Vec::new(),
            StreamBodyConfig {
                mode: StreamBodyMode::Chunked,
                max_body: 1024,
                deadline: Instant::now() + Duration::from_secs(2),
                max_trailer_bytes: 4096,
            },
            tx,
            notify,
        )
        .await;
        assert!(done.is_none());
        assert_eq!(rx.recv().await, Some(Ok(b"abc".to_vec())));
        assert_eq!(rx.recv().await, Some(Err(StreamBodyError::BadFraming)));
    }

    #[tokio::test]
    async fn chunked_enforces_whole_body_timeout() {
        let (reader, mut client) = tcp_pair().await;
        let (tx, mut rx) = mpsc::channel(4);
        let notify = Arc::new(Notify::new());

        client
            .write_all(b"3\r\nabc\r\n")
            .await
            .expect("write partial");

        let done = read_stream_body(
            reader,
            Vec::new(),
            StreamBodyConfig {
                mode: StreamBodyMode::Chunked,
                max_body: 1024,
                deadline: Instant::now() + Duration::from_millis(60),
                max_trailer_bytes: 4096,
            },
            tx,
            notify,
        )
        .await;
        assert!(done.is_none());
        assert_eq!(rx.recv().await, Some(Ok(b"abc".to_vec())));
        assert_eq!(rx.recv().await, Some(Err(StreamBodyError::TimedOut)));
    }

    #[tokio::test]
    async fn fixed_streams_large_body_and_preserves_leftover() {
        let (reader, mut client) = tcp_pair().await;
        let (tx, mut rx) = mpsc::channel(4);
        let notify = Arc::new(Notify::new());
        let payload = vec![b'x'; STREAM_BODY_THRESHOLD + 1024];
        let expected = payload.clone();

        let writer = tokio::spawn(async move {
            client.write_all(&payload).await.expect("write payload");
            client.write_all(b"NEXT").await.expect("write next");
            client
        });

        let reader_handle = tokio::spawn(read_stream_body(
            reader,
            Vec::new(),
            StreamBodyConfig {
                mode: StreamBodyMode::Fixed(expected.len()),
                max_body: expected.len(),
                deadline: Instant::now() + Duration::from_secs(2),
                max_trailer_bytes: 4096,
            },
            tx,
            notify,
        ));

        let mut received = Vec::new();
        while let Some(item) = rx.recv().await {
            received.extend_from_slice(&item.expect("chunk ok"));
        }
        assert_eq!(received, expected);

        let (_client, done) = tokio::join!(writer, reader_handle);
        let (_, leftover) = done.expect("join").expect("clean EOF");
        assert_eq!(leftover, b"NEXT");
    }
}
