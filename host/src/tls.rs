//! Opt-in TLS termination for `lean-wasmtime-host` (`rustls` + `tokio-rustls`).
//!
//! Cleartext HTTP/1.1 connections stay on [`ConnWriter::Tcp`] with no TLS state
//! or trait-object dispatch. When `--tls-cert` and `--tls-key` are configured,
//! accepted sockets complete a bounded TLS handshake negotiating ALPN `h2` or
//! `http/1.1`, running HTTP/2 via [`ConnWriter::H2`] or falling back to the
//! HTTP/1.1 connection loop over [`ConnWriter::Tls`].

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use anyhow::{Context, Result, bail};
use rustls::ServerConfig;
use rustls::client::verify_server_name;
use rustls::crypto::CryptoProvider;
use rustls::server::{ClientHello, ParsedCertificate, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer, ServerName};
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

    pub(crate) const fn protocol(&self) -> crate::k8s::RequestProtocol {
        match self {
            Self::Tcp(_) => crate::k8s::RequestProtocol::Http1,
            Self::Tls(_) => crate::k8s::RequestProtocol::Https1,
            Self::H2(_) => crate::k8s::RequestProtocol::H2,
        }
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

/// Disk paths for one PEM certificate chain and private key pair.
#[derive(Debug, Clone)]
pub(crate) struct CertSource {
    pub(crate) cert_path: PathBuf,
    pub(crate) key_path: PathBuf,
}

struct RawCertPair {
    cert_pem: Vec<u8>,
    key_pem: Vec<u8>,
}

struct RawSnapshot {
    default: Option<RawCertPair>,
    sni: Vec<(String, RawCertPair)>,
    fingerprint: Vec<[u8; 32]>,
}

fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    let digest = ring::digest::digest(&ring::digest::SHA256, bytes);
    let mut out = [0u8; 32];
    out.copy_from_slice(digest.as_ref());
    out
}

fn read_raw_pair(source: &CertSource) -> Result<RawCertPair> {
    let cert_pem = std::fs::read(&source.cert_path).with_context(|| {
        format!(
            "failed to open TLS certificate {}",
            source.cert_path.display()
        )
    })?;
    let key_pem = std::fs::read(&source.key_path).with_context(|| {
        format!(
            "failed to load TLS private key {}",
            source.key_path.display()
        )
    })?;
    Ok(RawCertPair { cert_pem, key_pem })
}

fn verify_leaf_matches_host(
    leaf: &CertificateDer<'_>,
    host: &str,
    cert_path: &Path,
) -> Result<()> {
    let server_name =
        ServerName::try_from(host.to_owned()).with_context(|| {
            format!(
                "invalid TLS SNI hostname {host:?} for {}",
                cert_path.display()
            )
        })?;
    let parsed = ParsedCertificate::try_from(leaf).with_context(|| {
        format!(
            "failed to parse leaf TLS certificate {} for tenant {host:?}",
            cert_path.display()
        )
    })?;
    verify_server_name(&parsed, &server_name).with_context(|| {
        format!(
            "TLS certificate {} is not valid for tenant hostname {host:?}",
            cert_path.display()
        )
    })?;
    Ok(())
}

fn load_certified_key_from_pem(
    raw: &RawCertPair,
    source: &CertSource,
    expected_host: Option<&str>,
    provider: &CryptoProvider,
) -> Result<Arc<CertifiedKey>> {
    let certs: Vec<CertificateDer<'static>> =
        CertificateDer::pem_slice_iter(&raw.cert_pem)
            .collect::<std::result::Result<Vec<_>, _>>()
            .with_context(|| {
                format!(
                    "failed to parse TLS certificate {}",
                    source.cert_path.display()
                )
            })?;
    if certs.is_empty() {
        bail!(
            "TLS certificate file {} contained no certificates",
            source.cert_path.display()
        );
    }

    if let Some(host) = expected_host {
        verify_leaf_matches_host(&certs[0], host, &source.cert_path)?;
    }

    let key =
        PrivateKeyDer::from_pem_slice(&raw.key_pem).with_context(|| {
            format!(
                "failed to load TLS private key {}",
                source.key_path.display()
            )
        })?;
    let ck = CertifiedKey::from_der(certs, key, provider).with_context(|| {
        format!(
            "TLS certificate {} and private key {} do not match or are invalid",
            source.cert_path.display(),
            source.key_path.display()
        )
    })?;
    ck.keys_match().with_context(|| {
        format!(
            "TLS certificate {} and private key {} do not match",
            source.cert_path.display(),
            source.key_path.display()
        )
    })?;
    Ok(Arc::new(ck))
}

#[derive(Debug)]
struct CertStore {
    default: Option<Arc<CertifiedKey>>,
    sni: HashMap<String, Arc<CertifiedKey>>,
    fingerprint: Vec<[u8; 32]>,
}

/// Dynamic TLS certificate resolver supporting per-tenant SNI selection and
/// atomic zero-downtime hot-reload from disk.
#[derive(Debug)]
pub(crate) struct DynamicCertResolver {
    provider: Arc<CryptoProvider>,
    default_source: Option<CertSource>,
    sni_sources: Vec<(String, CertSource)>,
    store: RwLock<CertStore>,
}

impl DynamicCertResolver {
    fn new(
        provider: Arc<CryptoProvider>,
        default_source: Option<CertSource>,
        sni_sources: Vec<(String, CertSource)>,
    ) -> Result<Self> {
        let snapshot =
            Self::read_snapshot(default_source.as_ref(), &sni_sources)?;
        let initial = Self::parse_snapshot(
            &provider,
            default_source.as_ref(),
            &sni_sources,
            &snapshot,
        )?;
        Ok(Self {
            provider,
            default_source,
            sni_sources,
            store: RwLock::new(initial),
        })
    }

    fn read_snapshot(
        default_source: Option<&CertSource>,
        sni_sources: &[(String, CertSource)],
    ) -> Result<RawSnapshot> {
        let mut fingerprint = Vec::with_capacity((1 + sni_sources.len()) * 2);
        let default = match default_source {
            Some(src) => {
                let raw = read_raw_pair(src)?;
                fingerprint.push(sha256_bytes(&raw.cert_pem));
                fingerprint.push(sha256_bytes(&raw.key_pem));
                Some(raw)
            }
            None => None,
        };
        let mut sni = Vec::with_capacity(sni_sources.len());
        for (host, src) in sni_sources {
            let raw = read_raw_pair(src)?;
            fingerprint.push(sha256_bytes(&raw.cert_pem));
            fingerprint.push(sha256_bytes(&raw.key_pem));
            sni.push((host.clone(), raw));
        }
        Ok(RawSnapshot {
            default,
            sni,
            fingerprint,
        })
    }

    fn parse_snapshot(
        provider: &CryptoProvider,
        default_source: Option<&CertSource>,
        sni_sources: &[(String, CertSource)],
        snapshot: &RawSnapshot,
    ) -> Result<CertStore> {
        let default = match (default_source, snapshot.default.as_ref()) {
            (Some(src), Some(raw)) => {
                Some(load_certified_key_from_pem(raw, src, None, provider)?)
            }
            _ => None,
        };
        let mut sni = HashMap::with_capacity(sni_sources.len());
        for ((host, src), (_, raw)) in
            sni_sources.iter().zip(snapshot.sni.iter())
        {
            let ck = load_certified_key_from_pem(
                raw,
                src,
                Some(host.as_str()),
                provider,
            )?;
            sni.insert(host.clone(), ck);
        }
        Ok(CertStore {
            default,
            sni,
            fingerprint: snapshot.fingerprint.clone(),
        })
    }

    /// Atomically reloads all configured certificate/key pairs from disk.
    ///
    /// If any file fails to read, parse, or validate, the previous known-good
    /// certificates remain active and an error is returned.
    pub(crate) fn reload(&self) -> Result<()> {
        let snapshot = Self::read_snapshot(
            self.default_source.as_ref(),
            &self.sni_sources,
        )?;
        let next = Self::parse_snapshot(
            &self.provider,
            self.default_source.as_ref(),
            &self.sni_sources,
            &snapshot,
        )?;
        let mut guard = self
            .store
            .write()
            .map_err(|_| anyhow::anyhow!("TLS cert store lock poisoned"))?;
        *guard = next;
        Ok(())
    }

    /// Reads configured PEM files, compares SHA-256 content fingerprints, and
    /// atomically reloads from those exact bytes only when at least one file's
    /// contents changed (including timestamp-preserving rotations).
    pub(crate) fn reload_if_changed(&self) -> Option<Result<()>> {
        let snapshot = match Self::read_snapshot(
            self.default_source.as_ref(),
            &self.sni_sources,
        ) {
            Ok(snap) => snap,
            Err(err) => return Some(Err(err)),
        };
        let unchanged = self
            .store
            .read()
            .is_ok_and(|guard| guard.fingerprint == snapshot.fingerprint);
        if unchanged {
            return None;
        }
        let next = match Self::parse_snapshot(
            &self.provider,
            self.default_source.as_ref(),
            &self.sni_sources,
            &snapshot,
        ) {
            Ok(store) => store,
            Err(err) => return Some(Err(err)),
        };
        let Ok(mut guard) = self.store.write() else {
            return Some(Err(anyhow::anyhow!("TLS cert store lock poisoned")));
        };
        *guard = next;
        Some(Ok(()))
    }

    #[cfg(test)]
    fn resolve_for_host(
        &self,
        host: Option<&str>,
    ) -> Option<Arc<CertifiedKey>> {
        let guard = self.store.read().ok()?;
        if let Some(name) = host {
            let normalized = name.trim_end_matches('.');
            if let Some(ck) = guard.sni.get(normalized) {
                return Some(Arc::clone(ck));
            }
            let lower = normalized.to_ascii_lowercase();
            if let Some(ck) = guard.sni.get(&lower) {
                return Some(Arc::clone(ck));
            }
        }
        guard.default.as_ref().map(Arc::clone)
    }
}

impl ResolvesServerCert for DynamicCertResolver {
    fn resolve(
        &self,
        client_hello: ClientHello<'_>,
    ) -> Option<Arc<CertifiedKey>> {
        let guard = self.store.read().ok()?;
        if let Some(name) = client_hello.server_name() {
            let normalized = name.trim_end_matches('.');
            if let Some(ck) = guard.sni.get(normalized) {
                return Some(Arc::clone(ck));
            }
            if normalized.bytes().any(|b| b.is_ascii_uppercase()) {
                let lower = normalized.to_ascii_lowercase();
                if let Some(ck) = guard.sni.get(&lower) {
                    return Some(Arc::clone(ck));
                }
            }
        }
        guard.default.as_ref().map(Arc::clone)
    }
}

/// Active TLS acceptor and its dynamic certificate reload handle.
#[derive(Clone)]
pub(crate) struct TlsBundle {
    pub(crate) acceptor: TlsAcceptor,
    pub(crate) reloader: Arc<DynamicCertResolver>,
}

/// Builds an optional [`TlsBundle`] from optional global `(tls_cert, tls_key)`
/// and optional per-tenant SNI `(host, cert_path, key_path)` pairs.
pub(crate) fn from_config(
    cert: Option<&Path>,
    key: Option<&Path>,
    tenant_certs: &[(String, PathBuf, PathBuf)],
) -> Result<Option<TlsBundle>> {
    let default_source = match (cert, key) {
        (None, None) => None,
        (Some(cert), Some(key)) => Some(CertSource {
            cert_path: cert.to_path_buf(),
            key_path: key.to_path_buf(),
        }),
        (Some(_), None) => {
            bail!("--tls-cert requires --tls-key (or LEAN_HOST_TLS_KEY)")
        }
        (None, Some(_)) => {
            bail!("--tls-key requires --tls-cert (or LEAN_HOST_TLS_CERT)")
        }
    };
    if default_source.is_none() && tenant_certs.is_empty() {
        return Ok(None);
    }
    let mut seen_hosts = HashSet::with_capacity(tenant_certs.len());
    let mut sni_sources = Vec::with_capacity(tenant_certs.len());
    for (host, c, k) in tenant_certs {
        let canonical = host.trim_end_matches('.').to_ascii_lowercase();
        if canonical.is_empty() {
            bail!("tenant TLS hostname must not be empty");
        }
        if !seen_hosts.insert(canonical.clone()) {
            bail!("duplicate tenant TLS hostname {canonical:?}");
        }
        sni_sources.push((
            canonical,
            CertSource {
                cert_path: c.clone(),
                key_path: k.clone(),
            },
        ));
    }
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let resolver = Arc::new(DynamicCertResolver::new(
        Arc::clone(&provider),
        default_source,
        sni_sources,
    )?);
    let cloned = Arc::clone(&resolver);
    let cert_resolver: Arc<dyn ResolvesServerCert> = cloned;
    let mut config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .context("failed to configure TLS protocol versions")?
        .with_no_client_auth()
        .with_cert_resolver(cert_resolver);
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(Some(TlsBundle {
        acceptor: TlsAcceptor::from(Arc::new(config)),
        reloader: resolver,
    }))
}

#[cfg(test)]
pub(crate) fn load_acceptor(
    cert_path: &Path,
    key_path: &Path,
) -> Result<TlsAcceptor> {
    from_config(Some(cert_path), Some(key_path), &[])?
        .map(|bundle| bundle.acceptor)
        .ok_or_else(|| anyhow::anyhow!("expected TLS bundle"))
}

#[cfg(test)]
pub(crate) fn from_paths(
    cert: Option<&Path>,
    key: Option<&Path>,
) -> Result<Option<TlsAcceptor>> {
    Ok(from_config(cert, key, &[])?.map(|bundle| bundle.acceptor))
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
        generate_ephemeral_cert_for_host(label, "localhost")
    }

    pub(crate) fn generate_ephemeral_cert_for_host(
        label: &str,
        dns_name: &str,
    ) -> EphemeralCert {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "lean-host-tls-test-{label}-{}-{id}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create temp cert dir");
        let cert_path = dir.join("cert.pem");
        let key_path = dir.join("key.pem");
        let subj = format!("/CN={dns_name}");
        let san = format!("subjectAltName=DNS:{dns_name},IP:127.0.0.1");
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
                &subj,
                "-addext",
                "basicConstraints=critical,CA:FALSE",
                "-addext",
                "keyUsage=critical,digitalSignature",
                "-addext",
                "extendedKeyUsage=serverAuth",
                "-addext",
                &san,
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

    #[test]
    fn dynamic_resolver_selects_sni_reloads_atomically_and_rolls_back_on_error()
    {
        let default_cert = generate_ephemeral_cert("default-sni");
        let tenant_a_v1 = generate_ephemeral_cert_for_host(
            "tenant-a-v1",
            "app-a.example.com",
        );
        let tenant_a_v2 = generate_ephemeral_cert_for_host(
            "tenant-a-v2",
            "app-a.example.com",
        );

        let bundle = from_config(
            Some(&default_cert.cert_path),
            Some(&default_cert.key_path),
            &[(
                "app-a.example.com.".to_owned(),
                tenant_a_v1.cert_path.clone(),
                tenant_a_v1.key_path.clone(),
            )],
        )
        .expect("load bundle with trailing-dot tenant")
        .expect("bundle present");

        let default_ck = bundle
            .reloader
            .resolve_for_host(Some("other.example.com"))
            .expect("fallback to default");
        let tenant_ck_v1 = bundle
            .reloader
            .resolve_for_host(Some("APP-A.EXAMPLE.COM."))
            .expect("case-insensitive FQDN SNI match");
        assert_ne!(
            default_ck.cert.first().map(AsRef::as_ref),
            tenant_ck_v1.cert.first().map(AsRef::as_ref),
            "tenant SNI must return its own certificate"
        );

        // No change yet -> reload_if_changed is a no-op.
        assert!(bundle.reloader.reload_if_changed().is_none());

        // Overwrite tenant_a_v1 files with tenant_a_v2 and reload.
        std::fs::copy(&tenant_a_v2.cert_path, &tenant_a_v1.cert_path)
            .expect("rotate cert");
        std::fs::copy(&tenant_a_v2.key_path, &tenant_a_v1.key_path)
            .expect("rotate key");
        bundle.reloader.reload().expect("atomic reload succeeds");
        let tenant_ck_v2 = bundle
            .reloader
            .resolve_for_host(Some("app-a.example.com"))
            .expect("reloaded cert");
        assert_ne!(
            tenant_ck_v1.cert.first().map(AsRef::as_ref),
            tenant_ck_v2.cert.first().map(AsRef::as_ref),
            "reloaded certificate must replace previous cert"
        );

        // Corrupt key on disk -> reload fails and keeps v2 active!
        std::fs::write(&tenant_a_v1.key_path, b"corrupted pem")
            .expect("corrupt key");
        assert!(bundle.reloader.reload().is_err());
        let after_failed_reload = bundle
            .reloader
            .resolve_for_host(Some("app-a.example.com"))
            .expect("rollback keeps v2");
        assert_eq!(
            tenant_ck_v2.cert.first().map(AsRef::as_ref),
            after_failed_reload.cert.first().map(AsRef::as_ref),
            "failed reload must preserve last known-good certificate"
        );
    }

    #[test]
    fn dynamic_resolver_detects_mtime_preserved_rotation_and_rejects_wrong_host()
     {
        let tenant_v1 =
            generate_ephemeral_cert_for_host("mtime-v1", "app-b.example.com");
        let tenant_v2 =
            generate_ephemeral_cert_for_host("mtime-v2", "app-b.example.com");
        let wrong_host = generate_ephemeral_cert_for_host(
            "mtime-wrong",
            "other.example.com",
        );

        let bundle = from_config(
            None,
            None,
            &[(
                "app-b.example.com.".to_owned(),
                tenant_v1.cert_path.clone(),
                tenant_v1.key_path.clone(),
            )],
        )
        .expect("load bundle")
        .expect("bundle present");

        let ck_v1 = bundle
            .reloader
            .resolve_for_host(Some("app-b.example.com"))
            .expect("v1 cert");

        // Rotate cert+key while preserving original mtime.
        let orig_cert_mtime = std::fs::metadata(&tenant_v1.cert_path)
            .expect("stat v1 cert")
            .modified()
            .expect("v1 cert mtime");
        let orig_key_mtime = std::fs::metadata(&tenant_v1.key_path)
            .expect("stat v1 key")
            .modified()
            .expect("v1 key mtime");
        std::fs::copy(&tenant_v2.cert_path, &tenant_v1.cert_path)
            .expect("rotate cert");
        std::fs::copy(&tenant_v2.key_path, &tenant_v1.key_path)
            .expect("rotate key");
        std::fs::File::options()
            .write(true)
            .open(&tenant_v1.cert_path)
            .expect("open rotated cert")
            .set_modified(orig_cert_mtime)
            .expect("preserve cert mtime");
        std::fs::File::options()
            .write(true)
            .open(&tenant_v1.key_path)
            .expect("open rotated key")
            .set_modified(orig_key_mtime)
            .expect("preserve key mtime");

        bundle
            .reloader
            .reload_if_changed()
            .expect("content-hashed poll must detect mtime-preserved rotation")
            .expect("atomic reload succeeds");
        let ck_v2 = bundle
            .reloader
            .resolve_for_host(Some("app-b.example.com"))
            .expect("v2 cert");
        assert_ne!(
            ck_v1.cert.first().map(AsRef::as_ref),
            ck_v2.cert.first().map(AsRef::as_ref)
        );

        // Replace with a valid cert/key for a different hostname -> rejected, keeps v2!
        std::fs::copy(&wrong_host.cert_path, &tenant_v1.cert_path)
            .expect("copy wrong-host cert");
        std::fs::copy(&wrong_host.key_path, &tenant_v1.key_path)
            .expect("copy wrong-host key");
        let err = bundle
            .reloader
            .reload()
            .expect_err("wrong-host cert must be rejected");
        assert!(
            err.to_string().contains("not valid for tenant hostname"),
            "unexpected error: {err:#}"
        );
        let after_wrong = bundle
            .reloader
            .resolve_for_host(Some("app-b.example.com"))
            .expect("v2 preserved");
        assert_eq!(
            ck_v2.cert.first().map(AsRef::as_ref),
            after_wrong.cert.first().map(AsRef::as_ref)
        );
    }
}
