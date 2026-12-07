//! Opt-in TLS termination for `lean-wasmtime-host` (`rustls` + `tokio-rustls`).
//!
//! Cleartext HTTP/1.1 connections stay on [`ConnWriter::Tcp`] with no TLS state
//! or trait-object dispatch. When `--tls-cert` and `--tls-key` are configured,
//! accepted sockets complete a bounded TLS handshake negotiating ALPN `h2` or
//! `http/1.1`, running HTTP/2 via [`ConnWriter::H2`] or falling back to the
//! HTTP/1.1 connection loop over [`ConnWriter::Tls`].

use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use rustls::ServerConfig;
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};
use tokio::io::{AsyncWriteExt, WriteHalf};
use tokio::net::TcpStream;
use tokio::net::tcp::OwnedWriteHalf;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::server::TlsStream;

/// Write half of a cleartext TCP socket, a TLS HTTP/1.1 socket, or an HTTP/2
/// stream responder.
///
/// Using a concrete enum keeps `wasmtime::Store<Host>` non-generic (so guest
/// instances remain reusable across connections) without trait-object dispatch
/// on the cleartext fast path.
pub(crate) enum ConnWriter {
    Tcp(OwnedWriteHalf),
    Tls(WriteHalf<TlsStream<TcpStream>>),
    H2(Box<crate::h2::H2Responder>),
}

impl ConnWriter {
    pub(crate) const fn is_h2(&self) -> bool {
        matches!(self, Self::H2(_))
    }

    /// Writes all of `buf` to the underlying transport.
    pub(crate) async fn write_all(
        &mut self,
        buf: &[u8],
    ) -> std::io::Result<()> {
        match self {
            Self::Tcp(writer) => writer.write_all(buf).await,
            Self::Tls(writer) => {
                writer.write_all(buf).await?;
                writer.flush().await
            }
            Self::H2(responder) => Box::pin(responder.send_http1(buf)).await,
        }
    }

    /// Sends a buffered guest response directly over HTTP/2 without formatting
    /// or re-parsing an HTTP/1.1 wire buffer.
    pub(crate) async fn h2_send_buffered(
        &mut self,
        status: u16,
        headers_raw: &[u8],
        declared_length: Option<u64>,
        body: bytes::Bytes,
    ) -> std::io::Result<()> {
        if let Self::H2(responder) = self {
            return Box::pin(responder.send_buffered(
                status,
                headers_raw,
                declared_length,
                body,
            ))
            .await;
        }
        Ok(())
    }

    /// Sends HTTP/2 streaming response headers without HTTP/1.1 chunked framing.
    pub(crate) fn h2_send_head(
        &mut self,
        status: u16,
        headers_raw: &[u8],
        declared_length: Option<u64>,
    ) -> std::io::Result<()> {
        if let Self::H2(responder) = self {
            return responder.send_head(status, headers_raw, declared_length);
        }
        Ok(())
    }

    /// Sends one HTTP/2 streaming body chunk (or finishes the stream).
    pub(crate) async fn h2_send_chunk(
        &mut self,
        data: &[u8],
        end: crate::h2::StreamEnd,
    ) -> std::io::Result<()> {
        if let Self::H2(responder) = self {
            return Box::pin(responder.send_chunk(data, end)).await;
        }
        Ok(())
    }

    /// Resets an open HTTP/2 stream (no-op for HTTP/1.1 transports).
    pub(crate) fn h2_reset(&mut self, reason: h2::Reason) {
        if let Self::H2(responder) = self {
            responder.reset(reason);
        }
    }

    /// Sends a bounded TLS `close_notify` alert before dropping the writer so
    /// peers observe a clean TLS EOF rather than unexpected truncation.
    ///
    /// Cleartext TCP and HTTP/2 connections return immediately (HTTP/2 closes
    /// at the connection level via `GOAWAY` + `poll_closed`).
    pub(crate) async fn shutdown(&mut self, timeout: std::time::Duration) {
        if let Self::Tls(writer) = self {
            let bound = timeout.min(std::time::Duration::from_secs(2));
            let _ = tokio::time::timeout(bound, writer.shutdown()).await;
        }
    }
}

/// Loads a PEM certificate chain and private key from disk and constructs a
/// [`TlsAcceptor`] configured for HTTP/2 with HTTP/1.1 fallback (ALPN `h2`,
/// `http/1.1`).
pub(crate) fn load_acceptor(
    cert_path: &Path,
    key_path: &Path,
) -> Result<TlsAcceptor> {
    let certs: Vec<CertificateDer<'static>> =
        CertificateDer::pem_file_iter(cert_path)
            .with_context(|| {
                format!(
                    "failed to open TLS certificate {}",
                    cert_path.display()
                )
            })?
            .collect::<std::result::Result<Vec<_>, _>>()
            .with_context(|| {
                format!(
                    "failed to parse TLS certificate {}",
                    cert_path.display()
                )
            })?;
    if certs.is_empty() {
        bail!(
            "TLS certificate file {} contained no certificates",
            cert_path.display()
        );
    }

    let key = PrivateKeyDer::from_pem_file(key_path).with_context(|| {
        format!("failed to load TLS private key {}", key_path.display())
    })?;

    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .context("failed to configure TLS protocol versions")?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .with_context(|| {
            format!(
                "TLS certificate {} and private key {} do not match or are invalid",
                cert_path.display(),
                key_path.display()
            )
        })?;
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(TlsAcceptor::from(Arc::new(config)))
}

/// Builds an optional [`TlsAcceptor`] from `(tls_cert, tls_key)`.
pub(crate) fn from_paths(
    cert: Option<&Path>,
    key: Option<&Path>,
) -> Result<Option<TlsAcceptor>> {
    match (cert, key) {
        (None, None) => Ok(None),
        (Some(cert), Some(key)) => load_acceptor(cert, key).map(Some),
        (Some(_), None) => {
            bail!("--tls-cert requires --tls-key (or LEAN_HOST_TLS_KEY)")
        }
        (None, Some(_)) => {
            bail!("--tls-key requires --tls-cert (or LEAN_HOST_TLS_CERT)")
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::process::Command;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);

    pub(crate) struct EphemeralCert {
        pub dir: PathBuf,
        pub cert_path: PathBuf,
        pub key_path: PathBuf,
    }

    impl Drop for EphemeralCert {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    pub(crate) fn generate_ephemeral_cert(label: &str) -> EphemeralCert {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "lean-host-tls-test-{label}-{}-{id}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create temp cert dir");
        let cert_path = dir.join("cert.pem");
        let key_path = dir.join("key.pem");
        let status = Command::new("openssl")
            .args([
                "req",
                "-x509",
                "-newkey",
                "ec",
                "-pkeyopt",
                "ec_paramgen_curve:prime256v1",
                "-nodes",
                "-keyout",
            ])
            .arg(&key_path)
            .arg("-out")
            .arg(&cert_path)
            .args([
                "-days",
                "1",
                "-subj",
                "/CN=localhost",
                "-addext",
                "basicConstraints=critical,CA:FALSE",
                "-addext",
                "keyUsage=critical,digitalSignature",
                "-addext",
                "extendedKeyUsage=serverAuth",
                "-addext",
                "subjectAltName=DNS:localhost,IP:127.0.0.1",
            ])
            .output()
            .expect("invoke openssl to generate ephemeral test cert");
        assert!(
            status.status.success(),
            "openssl failed: {}",
            String::from_utf8_lossy(&status.stderr)
        );
        EphemeralCert {
            dir,
            cert_path,
            key_path,
        }
    }

    #[test]
    fn from_paths_handles_none_and_half_configured() {
        assert!(from_paths(None, None).expect("none/none").is_none());

        let err = from_paths(Some(Path::new("cert.pem")), None)
            .err()
            .expect("cert without key must fail");
        assert!(err.to_string().contains("--tls-key"), "got: {err}");

        let err = from_paths(None, Some(Path::new("key.pem")))
            .err()
            .expect("key without cert must fail");
        assert!(err.to_string().contains("--tls-cert"), "got: {err}");
    }

    #[test]
    fn load_acceptor_rejects_missing_empty_malformed_and_mismatched() {
        let valid_a = generate_ephemeral_cert("valid-a");
        let valid_b = generate_ephemeral_cert("valid-b");

        // Valid cert + key loads cleanly.
        assert!(load_acceptor(&valid_a.cert_path, &valid_a.key_path).is_ok());

        // Missing cert file.
        let missing = valid_a.dir.join("does-not-exist.pem");
        let err = load_acceptor(&missing, &valid_a.key_path)
            .err()
            .expect("missing cert must fail");
        assert!(err.to_string().contains("failed to open"), "got: {err}");

        // Empty cert file.
        let empty = valid_a.dir.join("empty.pem");
        std::fs::write(&empty, b"").expect("write empty cert");
        let err = load_acceptor(&empty, &valid_a.key_path)
            .err()
            .expect("empty cert must fail");
        assert!(err.to_string().contains("no certificates"), "got: {err}");

        // Malformed key file.
        let bad_key = valid_a.dir.join("bad-key.pem");
        std::fs::write(&bad_key, b"not a pem key").expect("write bad key");
        let err = load_acceptor(&valid_a.cert_path, &bad_key)
            .err()
            .expect("malformed key must fail");
        assert!(err.to_string().contains("private key"), "got: {err}");

        // Mismatched cert and key.
        let err = load_acceptor(&valid_a.cert_path, &valid_b.key_path)
            .err()
            .expect("mismatched cert/key must fail");
        assert!(err.to_string().contains("do not match"), "got: {err}");
    }
}
