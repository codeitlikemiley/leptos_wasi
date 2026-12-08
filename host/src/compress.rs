//! Opt-in dynamic HTTP response compression (`--compress` / `LEAN_HOST_COMPRESS`).
//!
//! Negotiates `br` (Brotli) or `gzip` from the incoming `Accept-Encoding`
//! header for buffered dynamic responses (SSR HTML, JSON, JS, CSS, SVG, Wasm)
//! when `Content-Encoding` is absent and the body exceeds [`MIN_COMPRESS_BYTES`].
//! Disabled by default so stateless benchmarks and CDN-fronted deployments pay
//! zero overhead.

use std::io::Write;

/// Minimum response body size in bytes to consider for dynamic compression.
pub(crate) const MIN_COMPRESS_BYTES: usize = 1024;

/// Supported dynamic response encodings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Encoding {
    /// Brotli (`content-encoding: br`).
    Brotli,
    /// Gzip (`content-encoding: gzip`).
    Gzip,
}

impl Encoding {
    fn header_value(self) -> &'static str {
        match self {
            Self::Brotli => "br",
            Self::Gzip => "gzip",
        }
    }
}

/// Negotiates the preferred encoding from raw HTTP/1.1 request headers.
///
/// Prefers `br` over `gzip` when both have equal non-zero quality values,
/// respects `q=0` refusals, and returns `None` when neither is acceptable.
pub(crate) fn negotiate(request_headers: &[u8]) -> Option<Encoding> {
    let mut br_q: Option<u16> = None;
    let mut gzip_q: Option<u16> = None;
    let mut star_q: Option<u16> = None;

    for line in request_headers.split(|b| *b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let Some(colon) = line.iter().position(|b| *b == b':') else {
            continue;
        };
        if !line[..colon].eq_ignore_ascii_case(b"accept-encoding") {
            continue;
        }
        let Ok(value) = std::str::from_utf8(&line[colon + 1..]) else {
            continue;
        };
        for item in value.split(',') {
            let mut parts = item.split(';');
            let token = parts.next().unwrap_or("").trim();
            if token.is_empty() {
                continue;
            }
            let mut q: u16 = 1000;
            for param in parts {
                let param = param.trim();
                if let Some(raw_q) = param
                    .strip_prefix("q=")
                    .or_else(|| param.strip_prefix("Q="))
                    && let Some(parsed) = parse_qvalue(raw_q.trim())
                {
                    q = parsed;
                }
            }
            if token.eq_ignore_ascii_case("br") {
                br_q = Some(q);
            } else if token.eq_ignore_ascii_case("gzip")
                || token.eq_ignore_ascii_case("x-gzip")
            {
                gzip_q = Some(q);
            } else if token == "*" {
                star_q = Some(q);
            }
        }
    }

    let br = br_q.or(star_q).unwrap_or(0);
    let gzip = gzip_q.or(star_q).unwrap_or(0);
    if br == 0 && gzip == 0 {
        return None;
    }
    if br >= gzip {
        Some(Encoding::Brotli)
    } else {
        Some(Encoding::Gzip)
    }
}

fn parse_qvalue(raw: &str) -> Option<u16> {
    let val: f32 = raw.parse().ok()?;
    if !(0.0..=1.0).contains(&val) {
        return None;
    }
    #[expect(
        clippy::as_conversions,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "val is clamped to 0.0..=1.0 so (val * 1000.0).round() is 0..=1000"
    )]
    Some((val * 1000.0).round() as u16)
}

/// Returns true if `content_type` (without parameters) is a compressible MIME type.
pub(crate) fn is_compressible_type(content_type: &[u8]) -> bool {
    let Ok(ct) = std::str::from_utf8(content_type) else {
        return false;
    };
    let mime = ct.split(';').next().unwrap_or("").trim();
    if mime.is_empty() {
        return false;
    }
    let lower = mime.to_ascii_lowercase();
    lower.starts_with("text/")
        || matches!(
            lower.as_str(),
            "application/json"
                | "application/javascript"
                | "application/ecmascript"
                | "application/xml"
                | "application/xhtml+xml"
                | "application/wasm"
                | "image/svg+xml"
        )
        || lower.ends_with("+json")
        || lower.ends_with("+xml")
}

/// Compresses `body` using fast dynamic settings for `encoding`.
pub(crate) fn compress_bytes(
    body: &[u8],
    encoding: Encoding,
) -> Option<Vec<u8>> {
    match encoding {
        Encoding::Gzip => {
            let mut enc = flate2::write::GzEncoder::new(
                Vec::with_capacity(body.len() / 2),
                flate2::Compression::fast(),
            );
            enc.write_all(body).ok()?;
            enc.finish().ok()
        }
        Encoding::Brotli => {
            let mut out = Vec::with_capacity(body.len() / 2);
            let mut writer =
                brotli::CompressorWriter::new(&mut out, 4096, 4, 22);
            writer.write_all(body).ok()?;
            writer.flush().ok()?;
            drop(writer);
            Some(out)
        }
    }
}

/// Conditionally compresses a buffered response's `headers` and `body` in place.
///
/// Works for both buffered HTTP/1.1 (`Host::response_headers` / `response_body`)
/// and buffered HTTP/2 (`H2Reply::Buffered`). When a response is eligible for
/// compression, adds `vary: accept-encoding` even if the client does not accept
/// a compressed encoding so downstream caches do not serve the identity variant
/// to clients requesting `br` or `gzip`.
#[cold]
#[inline(never)]
pub(crate) fn maybe_compress_parts(
    request_method: &[u8],
    request_headers: &[u8],
    status: u16,
    response_headers: &mut Vec<u8>,
    response_body: &mut Vec<u8>,
) -> Option<Encoding> {
    if request_method == b"HEAD"
        || status < 200
        || status == 204
        || status == 206
        || status == 304
        || response_body.len() < MIN_COMPRESS_BYTES
    {
        return None;
    }
    let (
        has_content_encoding,
        has_vary_accept_encoding,
        compressible,
        has_strong_etag,
    ) = inspect_response_headers(response_headers);
    if has_content_encoding || !compressible {
        return None;
    }
    if !has_vary_accept_encoding {
        response_headers.extend_from_slice(b"vary: accept-encoding\r\n");
    }
    let encoding = negotiate(request_headers)?;
    let compressed = compress_bytes(response_body, encoding)?;
    if compressed.len() >= response_body.len() {
        return None;
    }
    if has_strong_etag {
        weaken_etag_in_place(response_headers);
    }
    response_headers.extend_from_slice(b"content-encoding: ");
    response_headers.extend_from_slice(encoding.header_value().as_bytes());
    response_headers.extend_from_slice(b"\r\n");
    *response_body = compressed;
    Some(encoding)
}

/// Conditionally compresses a full HTTP/1.1 formatted buffer (from the mailbox
/// fast path) in place, updating `content-length` and headers.
#[cold]
#[inline(never)]
pub(crate) fn maybe_compress_http1_buffer(
    request_method: &[u8],
    request_headers: &[u8],
    out: &mut Vec<u8>,
) -> Option<Encoding> {
    if request_method == b"HEAD" {
        return None;
    }
    let sep = out.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = &out[..sep];
    let body = &out[sep + 4..];
    if body.len() < MIN_COMPRESS_BYTES {
        return None;
    }
    let first_crlf = head.windows(2).position(|w| w == b"\r\n")?;
    let status_line = &head[..first_crlf];
    let status = parse_status_line(status_line)?;
    if status < 200 || status == 204 || status == 206 || status == 304 {
        return None;
    }
    let raw_headers = &head[first_crlf + 2..];
    let (has_ce, has_vary_ae, compressible, has_strong_etag) =
        inspect_response_headers(raw_headers);
    if has_ce || !compressible {
        return None;
    }
    let encoding = negotiate(request_headers);
    let compressed = encoding
        .and_then(|enc| compress_bytes(body, enc).map(|buf| (enc, buf)))
        .filter(|(_, buf)| buf.len() < body.len());
    let Some((encoding, compressed)) = compressed else {
        if !has_vary_ae {
            let vary = b"\r\nvary: accept-encoding";
            out.splice(sep..sep, vary.iter().copied());
        }
        return None;
    };

    let mut rebuilt = Vec::with_capacity(
        first_crlf + raw_headers.len() + 96 + compressed.len(),
    );
    rebuilt.extend_from_slice(status_line);
    rebuilt.extend_from_slice(b"\r\n");
    for line in raw_headers.split(|b| *b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() {
            continue;
        }
        if let Some(colon) = line.iter().position(|b| *b == b':') {
            let name = &line[..colon];
            if name.eq_ignore_ascii_case(b"content-length") {
                continue;
            }
            if has_strong_etag && name.eq_ignore_ascii_case(b"etag") {
                let val = trim_ascii_start(&line[colon + 1..]);
                if val.starts_with(b"\"") {
                    rebuilt.extend_from_slice(b"etag: W/");
                    rebuilt.extend_from_slice(val);
                    rebuilt.extend_from_slice(b"\r\n");
                    continue;
                }
            }
        }
        rebuilt.extend_from_slice(line);
        rebuilt.extend_from_slice(b"\r\n");
    }
    rebuilt.extend_from_slice(b"content-encoding: ");
    rebuilt.extend_from_slice(encoding.header_value().as_bytes());
    rebuilt.extend_from_slice(b"\r\n");
    if !has_vary_ae {
        rebuilt.extend_from_slice(b"vary: accept-encoding\r\n");
    }
    let _ = write!(rebuilt, "content-length: {}\r\n\r\n", compressed.len());
    rebuilt.extend_from_slice(&compressed);
    *out = rebuilt;
    Some(encoding)
}

fn parse_status_line(line: &[u8]) -> Option<u16> {
    let mut parts = line.split(|b| *b == b' ');
    let _version = parts.next()?;
    let code = parts.next()?;
    std::str::from_utf8(code).ok()?.parse().ok()
}

fn trim_ascii_start(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|b| *b != b' ' && *b != b'\t')
        .unwrap_or(bytes.len());
    &bytes[start..]
}

fn inspect_response_headers(raw: &[u8]) -> (bool, bool, bool, bool) {
    let mut has_ce = false;
    let mut has_vary_ae = false;
    let mut compressible = false;
    let mut has_strong_etag = false;

    for line in raw.split(|b| *b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let Some(colon) = line.iter().position(|b| *b == b':') else {
            continue;
        };
        let name = &line[..colon];
        let val = trim_ascii_start(&line[colon + 1..]);
        if name.eq_ignore_ascii_case(b"content-encoding") {
            has_ce = true;
        } else if name.eq_ignore_ascii_case(b"content-type") {
            compressible = is_compressible_type(val);
        } else if name.eq_ignore_ascii_case(b"vary") {
            if let Ok(s) = std::str::from_utf8(val)
                && s.split(',').any(|token| {
                    token.trim().eq_ignore_ascii_case("accept-encoding")
                })
            {
                has_vary_ae = true;
            }
        } else if name.eq_ignore_ascii_case(b"etag") && val.starts_with(b"\"") {
            has_strong_etag = true;
        }
    }
    (has_ce, has_vary_ae, compressible, has_strong_etag)
}

fn weaken_etag_in_place(raw: &mut Vec<u8>) {
    let mut out = Vec::with_capacity(raw.len() + 4);
    for line in raw.split(|b| *b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() {
            continue;
        }
        if let Some(colon) = line.iter().position(|b| *b == b':')
            && line[..colon].eq_ignore_ascii_case(b"etag")
        {
            let val = trim_ascii_start(&line[colon + 1..]);
            if val.starts_with(b"\"") {
                out.extend_from_slice(b"etag: W/");
                out.extend_from_slice(val);
                out.extend_from_slice(b"\r\n");
                continue;
            }
        }
        out.extend_from_slice(line);
        out.extend_from_slice(b"\r\n");
    }
    *raw = out;
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use super::*;

    #[test]
    fn negotiates_br_gzip_and_qvalues() {
        assert_eq!(
            negotiate(b"accept-encoding: gzip, deflate, br\r\n"),
            Some(Encoding::Brotli)
        );
        assert_eq!(
            negotiate(b"accept-encoding: gzip, deflate\r\n"),
            Some(Encoding::Gzip)
        );
        assert_eq!(
            negotiate(b"accept-encoding: br;q=0.5, gzip;q=1.0\r\n"),
            Some(Encoding::Gzip)
        );
        assert_eq!(negotiate(b"accept-encoding: br;q=0, gzip;q=0\r\n"), None);
        assert_eq!(negotiate(b"host: example.com\r\n"), None);
    }

    #[test]
    fn compresses_html_with_br_and_gzip_and_roundtrips() {
        let html = format!(
            "<html><body>{}</body></html>",
            "Hello from Leptos WASI SSR! ".repeat(80)
        );
        for (ae, enc_header, is_br) in [
            (
                b"accept-encoding: br, gzip\r\n".as_slice(),
                "content-encoding: br\r\n",
                true,
            ),
            (
                b"accept-encoding: gzip\r\n".as_slice(),
                "content-encoding: gzip\r\n",
                false,
            ),
        ] {
            let mut headers =
                b"content-type: text/html; charset=utf-8\r\netag: \"v1\"\r\n"
                    .to_vec();
            let mut body = html.as_bytes().to_vec();
            assert!(
                maybe_compress_parts(b"GET", ae, 200, &mut headers, &mut body)
                    .is_some()
            );
            let hdr_str = std::str::from_utf8(&headers).expect("utf8 headers");
            assert!(
                hdr_str.contains(enc_header),
                "missing encoding: {hdr_str}"
            );
            assert!(
                hdr_str.contains("vary: accept-encoding\r\n"),
                "missing vary: {hdr_str}"
            );
            assert!(
                hdr_str.contains("etag: W/\"v1\"\r\n"),
                "strong etag must be weakened: {hdr_str}"
            );
            assert!(body.len() < html.len());

            let mut decoded = Vec::new();
            if is_br {
                brotli::Decompressor::new(body.as_slice(), 4096)
                    .read_to_end(&mut decoded)
                    .expect("decompress br");
            } else {
                flate2::read::GzDecoder::new(body.as_slice())
                    .read_to_end(&mut decoded)
                    .expect("decompress gzip");
            }
            assert_eq!(decoded, html.as_bytes());
        }
    }

    #[test]
    fn skips_small_head_binary_and_already_encoded() {
        let big = vec![b'a'; 2048];
        let ae = b"accept-encoding: br, gzip\r\n";

        // Small body skipped.
        let mut h = b"content-type: text/html\r\n".to_vec();
        let mut b = b"tiny".to_vec();
        assert!(
            maybe_compress_parts(b"GET", ae, 200, &mut h, &mut b).is_none()
        );

        // HEAD skipped.
        let mut b2 = big.clone();
        assert!(
            maybe_compress_parts(b"HEAD", ae, 200, &mut h, &mut b2).is_none()
        );

        // Binary content-type skipped.
        let mut bin_h = b"content-type: image/png\r\n".to_vec();
        let mut b3 = big.clone();
        assert!(
            maybe_compress_parts(b"GET", ae, 200, &mut bin_h, &mut b3)
                .is_none()
        );

        // Already compressed skipped.
        let mut ce_h =
            b"content-type: text/html\r\ncontent-encoding: gzip\r\n".to_vec();
        let mut b4 = big;
        assert!(
            maybe_compress_parts(b"GET", ae, 200, &mut ce_h, &mut b4).is_none()
        );
    }

    #[test]
    fn compresses_direct_http1_buffer_and_updates_content_length() {
        let payload = "Leptos SSR payload ".repeat(100);
        let mut wire = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncontent-length: {}\r\n\r\n{}",
            payload.len(),
            payload
        )
        .into_bytes();
        assert_eq!(
            maybe_compress_http1_buffer(
                b"GET",
                b"accept-encoding: gzip\r\n",
                &mut wire
            ),
            Some(Encoding::Gzip)
        );
        let sep = wire.windows(4).position(|w| w == b"\r\n\r\n").expect("sep");
        let head = std::str::from_utf8(&wire[..sep]).expect("utf8 head");
        let body = &wire[sep + 4..];
        assert!(head.contains("content-encoding: gzip"));
        assert!(head.contains("vary: accept-encoding"));
        assert!(head.contains(&format!("content-length: {}", body.len())));
        let mut decoded = Vec::new();
        flate2::read::GzDecoder::new(body)
            .read_to_end(&mut decoded)
            .expect("gunzip");
        assert_eq!(decoded, payload.as_bytes());
    }

    #[test]
    fn adds_vary_on_eligible_identity_responses_and_skips_206() {
        let payload = "Leptos SSR payload ".repeat(100);

        // Eligible identity response in maybe_compress_parts gets Vary.
        let mut h = b"content-type: text/html\r\n".to_vec();
        let mut b = payload.as_bytes().to_vec();
        assert!(
            maybe_compress_parts(b"GET", b"", 200, &mut h, &mut b).is_none()
        );
        let h_str = std::str::from_utf8(&h).expect("utf8");
        assert!(h_str.contains("vary: accept-encoding"));
        assert!(!h_str.contains("content-encoding:"));

        // Eligible identity response in maybe_compress_http1_buffer gets Vary.
        let mut wire = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncontent-length: {}\r\n\r\n{}",
            payload.len(),
            payload
        )
        .into_bytes();
        assert!(maybe_compress_http1_buffer(b"GET", b"", &mut wire).is_none());
        let sep = wire.windows(4).position(|w| w == b"\r\n\r\n").expect("sep");
        let head = std::str::from_utf8(&wire[..sep]).expect("utf8");
        assert!(head.contains("vary: accept-encoding"));
        assert!(!head.contains("content-encoding:"));

        // 206 Partial Content is never compressed and does not get Vary.
        let mut h206 =
            b"content-type: text/html\r\ncontent-range: bytes 0-1899/5000\r\n"
                .to_vec();
        let mut b206 = payload.as_bytes().to_vec();
        assert!(
            maybe_compress_parts(
                b"GET",
                b"accept-encoding: br, gzip\r\n",
                206,
                &mut h206,
                &mut b206,
            )
            .is_none()
        );
        assert!(
            !std::str::from_utf8(&h206)
                .expect("utf8")
                .contains("vary: accept-encoding")
        );
    }
}
