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
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use rustls::ServerConfig;
use rustls::client::verify_server_name;
use rustls::crypto::CryptoProvider;
use rustls::server::{ClientHello, ParsedCertificate, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, DnsName, PrivateKeyDer, ServerName};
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
    H3(Box<crate::h3::H3Responder>),
}

impl ConnWriter {
    pub(crate) const fn is_framed(&self) -> bool {
        matches!(self, Self::H2(_) | Self::H3(_))
    }

    pub(crate) const fn protocol(&self) -> crate::k8s::RequestProtocol {
        match self {
            Self::Tcp(_) => crate::k8s::RequestProtocol::Http1,
            Self::Tls(_) => crate::k8s::RequestProtocol::Https1,
            Self::H2(_) => crate::k8s::RequestProtocol::H2,
            Self::H3(_) => crate::k8s::RequestProtocol::H3,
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
            Self::H3(responder) => Box::pin(responder.send_http1(buf)).await,
        }
    }

    /// Sends a buffered guest response directly over HTTP/2 or HTTP/3 without
    /// formatting or re-parsing an HTTP/1.1 wire buffer.
    pub(crate) async fn framed_send_buffered(
        &mut self,
        status: u16,
        headers_raw: &[u8],
        declared_length: Option<u64>,
        body: bytes::Bytes,
    ) -> std::io::Result<()> {
        match self {
            Self::H2(responder) => {
                Box::pin(responder.send_buffered(
                    status,
                    headers_raw,
                    declared_length,
                    body,
                ))
                .await
            }
            Self::H3(responder) => {
                Box::pin(responder.send_buffered(
                    status,
                    headers_raw,
                    declared_length,
                    body,
                ))
                .await
            }
            Self::Tcp(_) | Self::Tls(_) => Ok(()),
        }
    }

    /// Sends HTTP/2 or HTTP/3 streaming response headers without HTTP/1.1
    /// chunked framing.
    pub(crate) async fn framed_send_head(
        &mut self,
        status: u16,
        headers_raw: &[u8],
        declared_length: Option<u64>,
    ) -> std::io::Result<()> {
        match self {
            Self::H2(responder) => {
                responder.send_head(status, headers_raw, declared_length)
            }
            Self::H3(responder) => {
                Box::pin(responder.send_head(
                    status,
                    headers_raw,
                    declared_length,
                ))
                .await
            }
            Self::Tcp(_) | Self::Tls(_) => Ok(()),
        }
    }

    /// Sends one HTTP/2 or HTTP/3 streaming body chunk (or finishes the
    /// stream).
    pub(crate) async fn framed_send_chunk(
        &mut self,
        data: &[u8],
        end: crate::h2::StreamEnd,
    ) -> std::io::Result<()> {
        match self {
            Self::H2(responder) => {
                Box::pin(responder.send_chunk(data, end)).await
            }
            Self::H3(responder) => {
                Box::pin(responder.send_chunk(data, end)).await
            }
            Self::Tcp(_) | Self::Tls(_) => Ok(()),
        }
    }

    /// Resets an open HTTP/2 or HTTP/3 stream (no-op for HTTP/1.1 transports).
    pub(crate) fn framed_reset(&mut self, reason: h2::Reason) {
        match self {
            Self::H2(responder) => responder.reset(reason),
            Self::H3(responder) => responder.reset(),
            Self::Tcp(_) | Self::Tls(_) => {}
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

type PairFingerprint = ([u8; 32], [u8; 32]);

struct RawCertPair {
    cert_pem: Vec<u8>,
    key_pem: Vec<u8>,
}

struct RawSnapshot {
    default: Option<(RawCertPair, PairFingerprint)>,
    sni: Vec<(String, RawCertPair, PairFingerprint)>,
    fingerprint: Vec<PairFingerprint>,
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

fn read_der_tlv(input: &[u8]) -> Result<(u8, &[u8], &[u8])> {
    let (&tag, rest) = input
        .split_first()
        .ok_or_else(|| anyhow::anyhow!("truncated DER element"))?;
    let (&len_byte, rest) = rest
        .split_first()
        .ok_or_else(|| anyhow::anyhow!("truncated DER length"))?;
    let (len, rest) = if len_byte & 0x80 == 0 {
        (usize::from(len_byte), rest)
    } else {
        let count = usize::from(len_byte & 0x7f);
        if count == 0 || count > std::mem::size_of::<usize>() {
            bail!("unsupported DER length encoding");
        }
        if rest.len() < count {
            bail!("truncated DER long length");
        }
        let mut len = 0usize;
        for &b in &rest[..count] {
            len = (len << 8) | usize::from(b);
        }
        (len, &rest[count..])
    };
    if rest.len() < len {
        bail!("truncated DER value");
    }
    Ok((tag, &rest[..len], &rest[len..]))
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = month;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn parse_ascii_digits(bytes: &[u8]) -> Result<i64> {
    let s = std::str::from_utf8(bytes)
        .context("non-UTF8 bytes in X.509 certificate timestamp")?;
    s.parse::<i64>()
        .context("invalid numeric field in X.509 certificate timestamp")
}

fn parse_x509_time_unix(tag: u8, bytes: &[u8]) -> Result<i64> {
    let (year, rest) = match tag {
        // UTCTime: YYMMDDHHMMSSZ (RFC 5280 section 4.1.2.5.1)
        0x17 => {
            if bytes.len() != 13 || bytes[12] != b'Z' {
                bail!("unsupported X.509 UTCTime format");
            }
            let yy = parse_ascii_digits(&bytes[0..2])?;
            let year = if yy >= 50 { 1900 + yy } else { 2000 + yy };
            (year, &bytes[2..12])
        }
        // GeneralizedTime: YYYYMMDDHHMMSSZ (RFC 5280 section 4.1.2.5.2)
        0x18 => {
            if bytes.len() != 15 || bytes[14] != b'Z' {
                bail!("unsupported X.509 GeneralizedTime format");
            }
            let year = parse_ascii_digits(&bytes[0..4])?;
            (year, &bytes[4..14])
        }
        _ => bail!("unexpected ASN.1 tag 0x{tag:02x} for X.509 Time"),
    };
    let month = parse_ascii_digits(&rest[0..2])?;
    let day = parse_ascii_digits(&rest[2..4])?;
    let hour = parse_ascii_digits(&rest[4..6])?;
    let min = parse_ascii_digits(&rest[6..8])?;
    let sec = parse_ascii_digits(&rest[8..10])?;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&min)
        || !(0..=60).contains(&sec)
    {
        bail!("out-of-range X.509 timestamp");
    }
    let days = days_from_civil(year, month, day);
    Ok(days * 86_400 + hour * 3_600 + min * 60 + sec)
}

fn verify_leaf_validity_window(
    leaf: &CertificateDer<'_>,
    cert_path: &Path,
) -> Result<()> {
    let (cert_tag, cert_body, _) =
        read_der_tlv(leaf.as_ref()).with_context(|| {
            format!("invalid DER certificate {}", cert_path.display())
        })?;
    if cert_tag != 0x30 {
        bail!("certificate {} is not a DER SEQUENCE", cert_path.display());
    }
    let (tbs_tag, mut tbs, _) = read_der_tlv(cert_body).with_context(|| {
        format!("invalid TBSCertificate in {}", cert_path.display())
    })?;
    if tbs_tag != 0x30 {
        bail!(
            "TBSCertificate in {} is not a DER SEQUENCE",
            cert_path.display()
        );
    }
    // Optional explicit [0] version.
    if tbs.first() == Some(&0xa0) {
        let (_, _, rest) = read_der_tlv(tbs)?;
        tbs = rest;
    }
    // Skip serialNumber, signature, issuer.
    for _ in 0..3 {
        let (_, _, rest) = read_der_tlv(tbs)?;
        tbs = rest;
    }
    let (val_tag, validity, _) = read_der_tlv(tbs).with_context(|| {
        format!("missing Validity in {}", cert_path.display())
    })?;
    if val_tag != 0x30 {
        bail!("Validity in {} is not a DER SEQUENCE", cert_path.display());
    }
    let (start_tag, start_bytes, rest) = read_der_tlv(validity)?;
    let (end_tag, end_bytes, _) = read_der_tlv(rest)?;
    let not_before = parse_x509_time_unix(start_tag, start_bytes)?;
    let not_after = parse_x509_time_unix(end_tag, end_bytes)?;

    let now_u64 = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let now = i64::try_from(now_u64).unwrap_or(i64::MAX);
    if now < not_before {
        bail!(
            "TLS certificate {} is not yet valid (notBefore={not_before}, now={now})",
            cert_path.display()
        );
    }
    if now > not_after {
        bail!(
            "TLS certificate {} has expired (notAfter={not_after}, now={now})",
            cert_path.display()
        );
    }
    Ok(())
}

fn verify_leaf_matches_host(
    leaf: &CertificateDer<'_>,
    host: &str,
    cert_path: &Path,
) -> Result<()> {
    let dns = DnsName::try_from(host.to_owned()).with_context(|| {
        format!(
            "tenant TLS hostname {host:?} must be a DNS name (SNI does not carry IP literals; use --tls-cert/--tls-key for IP endpoints)"
        )
    })?;
    let server_name = ServerName::DnsName(dns);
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

    verify_leaf_validity_window(&certs[0], &source.cert_path)?;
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
    default: Option<(Arc<CertifiedKey>, PairFingerprint)>,
    sni: HashMap<String, (Arc<CertifiedKey>, PairFingerprint)>,
    fingerprint: Vec<PairFingerprint>,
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
            None,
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
        let mut fingerprint = Vec::with_capacity(1 + sni_sources.len());
        let default = match default_source {
            Some(src) => {
                let raw = read_raw_pair(src)?;
                let fp =
                    (sha256_bytes(&raw.cert_pem), sha256_bytes(&raw.key_pem));
                fingerprint.push(fp);
                Some((raw, fp))
            }
            None => None,
        };
        let mut sni = Vec::with_capacity(sni_sources.len());
        for (host, src) in sni_sources {
            let raw = read_raw_pair(src)?;
            let fp = (sha256_bytes(&raw.cert_pem), sha256_bytes(&raw.key_pem));
            fingerprint.push(fp);
            sni.push((host.clone(), raw, fp));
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
        prev: Option<&CertStore>,
    ) -> Result<CertStore> {
        let default = match (default_source, snapshot.default.as_ref()) {
            (Some(src), Some((raw, fp))) => {
                let ck = if let Some((existing, prev_fp)) =
                    prev.and_then(|p| p.default.as_ref())
                    && prev_fp == fp
                {
                    Arc::clone(existing)
                } else {
                    load_certified_key_from_pem(raw, src, None, provider)?
                };
                Some((ck, *fp))
            }
            _ => None,
        };
        let mut sni = HashMap::with_capacity(sni_sources.len());
        for ((host, src), (_, raw, fp)) in
            sni_sources.iter().zip(snapshot.sni.iter())
        {
            let ck = if let Some((existing, prev_fp)) =
                prev.and_then(|p| p.sni.get(host))
                && prev_fp == fp
            {
                Arc::clone(existing)
            } else {
                load_certified_key_from_pem(
                    raw,
                    src,
                    Some(host.as_str()),
                    provider,
                )?
            };
            sni.insert(host.clone(), (ck, *fp));
        }
        Ok(CertStore {
            default,
            sni,
            fingerprint: snapshot.fingerprint.clone(),
        })
    }

    /// Atomically reloads configured certificate/key pairs from disk.
    ///
    /// Unchanged cert/key pairs reuse their already-installed [`CertifiedKey`]
    /// so an unchanged tenant certificate that expired after startup cannot
    /// block another tenant's valid renewal. If any changed file fails to read,
    /// parse, or validate, the previous known-good store remains active.
    pub(crate) fn reload(&self) -> Result<()> {
        let snapshot = Self::read_snapshot(
            self.default_source.as_ref(),
            &self.sni_sources,
        )?;
        let next = {
            let guard = self
                .store
                .read()
                .map_err(|_| anyhow::anyhow!("TLS cert store lock poisoned"))?;
            Self::parse_snapshot(
                &self.provider,
                self.default_source.as_ref(),
                &self.sni_sources,
                &snapshot,
                Some(&guard),
            )?
        };
        let mut guard = self
            .store
            .write()
            .map_err(|_| anyhow::anyhow!("TLS cert store lock poisoned"))?;
        *guard = next;
        Ok(())
    }

    /// Reads configured PEM files, compares SHA-256 content fingerprints, and
    /// atomically reloads changed pairs from those exact bytes (including
    /// timestamp-preserving rotations).
    pub(crate) fn reload_if_changed(&self) -> Option<Result<()>> {
        let snapshot = match Self::read_snapshot(
            self.default_source.as_ref(),
            &self.sni_sources,
        ) {
            Ok(snap) => snap,
            Err(err) => return Some(Err(err)),
        };
        let next = {
            let Ok(guard) = self.store.read() else {
                return Some(Err(anyhow::anyhow!(
                    "TLS cert store lock poisoned"
                )));
            };
            if guard.fingerprint == snapshot.fingerprint {
                return None;
            }
            match Self::parse_snapshot(
                &self.provider,
                self.default_source.as_ref(),
                &self.sni_sources,
                &snapshot,
                Some(&guard),
            ) {
                Ok(store) => store,
                Err(err) => return Some(Err(err)),
            }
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
            if let Some((ck, _)) = guard.sni.get(normalized) {
                return Some(Arc::clone(ck));
            }
            let lower = normalized.to_ascii_lowercase();
            if let Some((ck, _)) = guard.sni.get(&lower) {
                return Some(Arc::clone(ck));
            }
        }
        guard.default.as_ref().map(|(ck, _)| Arc::clone(ck))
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
            if let Some((ck, _)) = guard.sni.get(normalized) {
                return Some(Arc::clone(ck));
            }
            if normalized.bytes().any(|b| b.is_ascii_uppercase()) {
                let lower = normalized.to_ascii_lowercase();
                if let Some((ck, _)) = guard.sni.get(&lower) {
                    return Some(Arc::clone(ck));
                }
            }
        }
        guard.default.as_ref().map(|(ck, _)| Arc::clone(ck))
    }
}

/// Active TLS acceptor and its dynamic certificate reload handle.
#[derive(Clone)]
pub(crate) struct TlsBundle {
    pub(crate) acceptor: TlsAcceptor,
    pub(crate) reloader: Arc<DynamicCertResolver>,
}

impl TlsBundle {
    /// Builds a QUIC/HTTP/3 [`quinn::ServerConfig`] sharing the exact same
    /// [`DynamicCertResolver`] (per-tenant SNI + `SIGHUP`/polling hot-reload)
    /// as the TCP TLS acceptor.
    pub(crate) fn build_quic_server_config(
        &self,
        threads: usize,
        idle_timeout: std::time::Duration,
    ) -> Result<quinn::ServerConfig> {
        let cloned = Arc::clone(&self.reloader);
        let cert_resolver: Arc<dyn ResolvesServerCert> = cloned;
        let mut tls_config = ServerConfig::builder_with_provider(Arc::clone(
            &self.reloader.provider,
        ))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .context("failed to configure TLS 1.3 for QUIC/HTTP/3")?
        .with_no_client_auth()
        .with_cert_resolver(cert_resolver);
        tls_config.max_early_data_size = 0;
        tls_config.alpn_protocols = vec![b"h3".to_vec()];
        let quic_crypto =
            quinn::crypto::rustls::QuicServerConfig::try_from(tls_config)
                .context("failed to build QUIC TLS server config")?;
        let mut server_config =
            quinn::ServerConfig::with_crypto(Arc::new(quic_crypto));
        let mut transport = quinn::TransportConfig::default();
        transport.max_concurrent_bidi_streams(128u32.into());
        let idle = idle_timeout.max(std::time::Duration::from_secs(30));
        if let Ok(timeout) = quinn::IdleTimeout::try_from(idle) {
            transport.max_idle_timeout(Some(timeout));
        }
        server_config.transport_config(Arc::new(transport));
        if threads > 1 {
            // Per-worker SO_REUSEPORT UDP sockets hash by 4-tuple; advertise
            // disable_active_migration (RFC 9000) so clients reconnect cleanly
            // instead of hitting another worker after a NAT rebind.
            server_config.migration(false);
        }
        Ok(server_config)
    }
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
        if DnsName::try_from(canonical.clone()).is_err() {
            bail!(
                "tenant TLS hostname {canonical:?} must be a DNS name (SNI does not carry IP literals; use --tls-cert/--tls-key for IP endpoints)"
            );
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

    fn generate_dated_cert(
        label: &str,
        dns_name: &str,
        startdate: &str,
        enddate: &str,
    ) -> EphemeralCert {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "lean-host-tls-dated-{label}-{}-{id}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create temp cert dir");
        let cert_path = dir.join("cert.pem");
        let key_path = dir.join("key.pem");
        let csr_path = dir.join("req.csr");
        let conf_path = dir.join("ca.cnf");
        let index_path = dir.join("index.txt");
        let serial_path = dir.join("serial");
        std::fs::write(&index_path, b"").expect("write index");
        std::fs::write(&serial_path, b"01\n").expect("write serial");
        let conf = format!(
            "[ca]\ndefault_ca = CA_default\n[CA_default]\ndir = {dir}\ndatabase = {index}\nnew_certs_dir = {dir}\nserial = {serial}\ndefault_md = sha256\npolicy = policy_any\ncopy_extensions = copy\n[policy_any]\ncommonName = supplied\n[req]\ndistinguished_name = dn\n[dn]\n",
            dir = dir.display(),
            index = index_path.display(),
            serial = serial_path.display(),
        );
        std::fs::write(&conf_path, conf).expect("write ca.cnf");
        let subj = format!("/CN={dns_name}");
        let san = format!("subjectAltName=DNS:{dns_name}");
        let req_out = Command::new("openssl")
            .args([
                "req",
                "-new",
                "-newkey",
                "ec",
                "-pkeyopt",
                "ec_paramgen_curve:prime256v1",
                "-nodes",
                "-keyout",
            ])
            .arg(&key_path)
            .arg("-out")
            .arg(&csr_path)
            .args(["-subj", &subj, "-addext", &san])
            .output()
            .expect("openssl req");
        assert!(
            req_out.status.success(),
            "openssl req failed: {}",
            String::from_utf8_lossy(&req_out.stderr)
        );
        let ca_out = Command::new("openssl")
            .args(["ca", "-batch", "-selfsign", "-config"])
            .arg(&conf_path)
            .arg("-keyfile")
            .arg(&key_path)
            .arg("-in")
            .arg(&csr_path)
            .arg("-out")
            .arg(&cert_path)
            .args(["-startdate", startdate, "-enddate", enddate])
            .output()
            .expect("openssl ca");
        assert!(
            ca_out.status.success(),
            "openssl ca failed: {}",
            String::from_utf8_lossy(&ca_out.stderr)
        );
        EphemeralCert {
            dir,
            cert_path,
            key_path,
        }
    }

    #[test]
    fn dynamic_resolver_rejects_expired_future_and_ip_literal_certs() {
        let valid = generate_ephemeral_cert_for_host(
            "validity-ok",
            "app-c.example.com",
        );
        let expired = generate_dated_cert(
            "validity-expired",
            "app-c.example.com",
            "20200101000000Z",
            "20200102000000Z",
        );
        let future = generate_dated_cert(
            "validity-future",
            "app-c.example.com",
            "20990101000000Z",
            "20990102000000Z",
        );

        let bundle = from_config(
            None,
            None,
            &[(
                "app-c.example.com".to_owned(),
                valid.cert_path.clone(),
                valid.key_path.clone(),
            )],
        )
        .expect("valid cert loads")
        .expect("bundle present");
        let active = bundle
            .reloader
            .resolve_for_host(Some("app-c.example.com"))
            .expect("active cert");

        // Expired replacement must be rejected and keep active cert.
        std::fs::copy(&expired.cert_path, &valid.cert_path)
            .expect("copy expired cert");
        std::fs::copy(&expired.key_path, &valid.key_path)
            .expect("copy expired key");
        let exp_err = bundle
            .reloader
            .reload()
            .expect_err("expired cert must be rejected");
        assert!(
            exp_err.to_string().contains("has expired"),
            "got: {exp_err:#}"
        );
        assert_eq!(
            active.cert.first().map(AsRef::as_ref),
            bundle
                .reloader
                .resolve_for_host(Some("app-c.example.com"))
                .expect("still active")
                .cert
                .first()
                .map(AsRef::as_ref)
        );

        // Not-yet-valid replacement must be rejected and keep active cert.
        std::fs::copy(&future.cert_path, &valid.cert_path)
            .expect("copy future cert");
        std::fs::copy(&future.key_path, &valid.key_path)
            .expect("copy future key");
        let fut_err = bundle
            .reloader
            .reload()
            .expect_err("future cert must be rejected");
        assert!(
            fut_err.to_string().contains("not yet valid"),
            "got: {fut_err:#}"
        );
        assert_eq!(
            active.cert.first().map(AsRef::as_ref),
            bundle
                .reloader
                .resolve_for_host(Some("app-c.example.com"))
                .expect("still active")
                .cert
                .first()
                .map(AsRef::as_ref)
        );

        // IPv4 literal per-tenant SNI cert must be rejected.
        let ip_cert = generate_ephemeral_cert("ip-literal");
        let ip_err = from_config(
            None,
            None,
            &[(
                "127.0.0.1".to_owned(),
                ip_cert.cert_path.clone(),
                ip_cert.key_path.clone(),
            )],
        )
        .err()
        .expect("IPv4 literal tenant TLS cert must be rejected");
        assert!(
            ip_err.to_string().contains("must be a DNS name"),
            "got: {ip_err:#}"
        );
    }

    fn format_utc_x509(unix_secs: i64) -> String {
        let days = unix_secs.div_euclid(86_400);
        let rem = unix_secs.rem_euclid(86_400);
        let hour = rem / 3_600;
        let min = (rem % 3_600) / 60;
        let sec = rem % 60;
        // Howard Hinnant's civil_from_days algorithm.
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
        let y = yoe + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let day = doy - (153 * mp + 2) / 5 + 1;
        let month = if mp < 10 { mp + 3 } else { mp - 9 };
        let year = if month <= 2 { y + 1 } else { y };
        format!("{year:04}{month:02}{day:02}{hour:02}{min:02}{sec:02}Z")
    }

    #[test]
    fn unchanged_expired_tenant_does_not_block_other_tenant_renewal() {
        let now = i64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock")
                .as_secs(),
        )
        .expect("unix secs");
        // Tenant A's cert is valid now, then expires in 2 seconds.
        let tenant_a = generate_dated_cert(
            "expiring-a",
            "expiring-a.example.com",
            &format_utc_x509(now - 60),
            &format_utc_x509(now + 2),
        );
        let tenant_b_v1 = generate_ephemeral_cert_for_host(
            "renew-b-v1",
            "renew-b.example.com",
        );
        let tenant_b_v2 = generate_ephemeral_cert_for_host(
            "renew-b-v2",
            "renew-b.example.com",
        );

        let bundle = from_config(
            None,
            None,
            &[
                (
                    "expiring-a.example.com".to_owned(),
                    tenant_a.cert_path.clone(),
                    tenant_a.key_path.clone(),
                ),
                (
                    "renew-b.example.com".to_owned(),
                    tenant_b_v1.cert_path.clone(),
                    tenant_b_v1.key_path.clone(),
                ),
            ],
        )
        .expect("initial load succeeds while A is valid")
        .expect("bundle present");

        let b_before = bundle
            .reloader
            .resolve_for_host(Some("renew-b.example.com"))
            .expect("B v1");

        // Wait until Tenant A's unchanged certificate has expired.
        std::thread::sleep(std::time::Duration::from_secs(3));

        // Rotate Tenant B's certificate -> must succeed despite A being expired!
        std::fs::copy(&tenant_b_v2.cert_path, &tenant_b_v1.cert_path)
            .expect("rotate B cert");
        std::fs::copy(&tenant_b_v2.key_path, &tenant_b_v1.key_path)
            .expect("rotate B key");
        bundle
            .reloader
            .reload_if_changed()
            .expect("B changed")
            .expect("B renewal must not be blocked by unchanged expired A");

        let b_after = bundle
            .reloader
            .resolve_for_host(Some("renew-b.example.com"))
            .expect("B v2");
        assert_ne!(
            b_before.cert.first().map(AsRef::as_ref),
            b_after.cert.first().map(AsRef::as_ref),
            "B must serve its renewed certificate"
        );
    }
}
