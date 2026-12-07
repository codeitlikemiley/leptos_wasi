//! Static assets under a URL prefix.
//!
//! The path after the prefix is decoded once and normalized before any
//! source sees it. Anything that could escape the asset root, or change
//! meaning under a second decoding, is refused with 400.

use crate::{Body, Reply, with_headers};
use bytes::Bytes;
use http::{HeaderMap, HeaderValue, StatusCode, header};
use std::{collections::HashMap, fmt::Write as _};

/// Why an asset path was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum PathError {
    /// A `%` not followed by two hex digits.
    MalformedEscape,
    /// The decoded path is not UTF-8.
    InvalidUtf8,
    /// `%2F` or `%5C`: a separator hidden in an escape.
    EncodedSeparator,
    /// A literal `\`.
    Backslash,
    /// A NUL or other control character.
    ControlCharacter,
    /// The path starts with `/`.
    Absolute,
    /// A Windows drive prefix such as `C:`.
    DrivePrefix,
    /// A `.` or `..` segment.
    DotSegment,
    /// Decoding again would still change the path (double encoding).
    ResidualEscape,
}

/// How [`decode`] treats escapes it cannot or must not decode.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Escapes {
    /// Refuse malformed escapes and encoded separators.
    Strict,
    /// Keep malformed escapes literally.
    Lenient,
}

/// Residual-decoding passes before an input counts as unsafe. Each pass
/// is linear and legitimate names settle within one or two.
const MAX_PASSES: usize = 8;

/// Decodes `raw` once and returns a clean relative path: segments joined
/// by single `/`, none of them empty, `.` or `..`.
///
/// # Errors
/// The first rule `raw` breaks.
pub fn normalize(raw: &str) -> Result<String, PathError> {
    let decoded = decode(raw.as_bytes(), Escapes::Strict)?;
    let text =
        String::from_utf8(decoded).map_err(|_| PathError::InvalidUtf8)?;
    check_chars(&text)?;
    check_residual(&text)?;
    if text.starts_with('/') {
        return Err(PathError::Absolute);
    }
    let bytes = text.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(PathError::DrivePrefix);
    }
    let mut out = String::with_capacity(text.len());
    for segment in text.split('/').filter(|segment| !segment.is_empty()) {
        if segment == "." || segment == ".." {
            return Err(PathError::DotSegment);
        }
        if !out.is_empty() {
            out.push('/');
        }
        out.push_str(segment);
    }
    Ok(out)
}

fn hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// One percent-decoding pass.
fn decode(input: &[u8], escapes: Escapes) -> Result<Vec<u8>, PathError> {
    let strict = escapes == Escapes::Strict;
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        if input[i] == b'%' {
            let pair = input
                .get(i + 1)
                .and_then(|a| Some((hex(*a)?, hex(*input.get(i + 2)?)?)));
            match pair {
                Some((high, low)) => {
                    let byte = high << 4 | low;
                    if strict && matches!(byte, b'/' | b'\\') {
                        return Err(PathError::EncodedSeparator);
                    }
                    out.push(byte);
                    i += 3;
                    continue;
                }
                None if strict => return Err(PathError::MalformedEscape),
                None => {}
            }
        }
        out.push(input[i]);
        i += 1;
    }
    Ok(out)
}

fn check_chars(text: &str) -> Result<(), PathError> {
    for c in text.chars() {
        if c == '\\' {
            return Err(PathError::Backslash);
        }
        if c.is_control() {
            return Err(PathError::ControlCharacter);
        }
    }
    Ok(())
}

/// Refuses a decoded path that a later decoder could turn into a
/// separator, control character or dot segment.
fn check_residual(text: &str) -> Result<(), PathError> {
    let mut probe = text.as_bytes().to_vec();
    for _ in 0..MAX_PASSES {
        if !probe.contains(&b'%') {
            return Ok(());
        }
        let next = decode(&probe, Escapes::Lenient)?;
        if next == probe {
            return Ok(());
        }
        let unsafe_byte = next.iter().any(|byte| {
            matches!(byte, b'/' | b'\\') || byte.is_ascii_control()
        });
        let dot = String::from_utf8_lossy(&next)
            .split('/')
            .any(|segment| segment == "." || segment == "..");
        if unsafe_byte || dot {
            return Err(PathError::ResidualEscape);
        }
        probe = next;
    }
    Err(PathError::ResidualEscape)
}

/// The `Content-Type` for a file name, by extension.
pub fn content_type(path: &str) -> &'static str {
    let ext = path
        .rsplit_once('.')
        .map(|(_, ext)| ext)
        .unwrap_or_default();
    match ext.to_ascii_lowercase().as_str() {
        "wasm" => "application/wasm",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "html" | "htm" => "text/html; charset=utf-8",
        "json" | "map" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "ico" => "image/x-icon",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "txt" => "text/plain; charset=utf-8",
        "xml" => "application/xml",
        "pdf" => "application/pdf",
        _ => "application/octet-stream",
    }
}

type Callback = Box<dyn Fn(&str) -> Option<Bytes>>;

enum Source {
    Embedded(HashMap<&'static str, Embedded>),
    Callback(Callback),
    Dir(String),
}

struct Variant {
    bytes: &'static [u8],
    etag: HeaderValue,
}

struct Embedded {
    identity: Variant,
    br: Option<Variant>,
    gz: Option<Variant>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Encoding {
    Identity,
    Gzip,
    Brotli,
}

impl Encoding {
    fn header_value(self) -> Option<HeaderValue> {
        match self {
            Self::Identity => None,
            Self::Gzip => Some(HeaderValue::from_static("gzip")),
            Self::Brotli => Some(HeaderValue::from_static("br")),
        }
    }
}

/// Where the files under one prefix come from.
pub struct Assets {
    source: Source,
    cache_control: Option<HeaderValue>,
    etag: bool,
}

impl std::fmt::Debug for Assets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let source = match &self.source {
            Source::Embedded(files) => format!("embedded({})", files.len()),
            Source::Callback(_) => "callback".to_owned(),
            Source::Dir(root) => format!("dir({root})"),
        };
        f.debug_struct("Assets")
            .field("source", &source)
            .field("cache_control", &self.cache_control)
            .field("etag", &self.etag)
            .finish()
    }
}

impl Assets {
    /// Files compiled into the component, as `(relative path, bytes)`.
    /// Costs no host calls per request. Each file gets a strong `ETag`,
    /// computed once.
    ///
    /// Sibling `.br` and `.gz` entries (for example `app.js` + `app.js.br` +
    /// `app.js.gz`) are paired with their base file and negotiated from
    /// `Accept-Encoding` (`br` > `gzip` > `identity`, honoring `q=0`), with
    /// `Vary: accept-encoding` and encoding-specific `ETag` values.
    pub fn embedded(files: &[(&'static str, &'static [u8])]) -> Self {
        let mut raw: HashMap<&'static str, &'static [u8]> =
            files.iter().copied().collect();
        let mut br_siblings: HashMap<&'static str, &'static [u8]> =
            HashMap::new();
        let mut gz_siblings: HashMap<&'static str, &'static [u8]> =
            HashMap::new();
        let keys: Vec<&'static str> = raw.keys().copied().collect();
        for key in keys {
            if let Some(base) = key.strip_suffix(".br")
                && !is_compressed_ext(base)
                && raw.contains_key(base)
                && let Some(bytes) = raw.remove(key)
            {
                br_siblings.insert(base, bytes);
            } else if let Some(base) = key.strip_suffix(".gz")
                && !is_compressed_ext(base)
                && raw.contains_key(base)
                && let Some(bytes) = raw.remove(key)
            {
                gz_siblings.insert(base, bytes);
            }
        }
        let files = raw
            .into_iter()
            .map(|(path, bytes)| {
                let identity = Variant {
                    bytes,
                    etag: HeaderValue::from_str(&etag_of(bytes, ""))
                        .unwrap_or(HeaderValue::from_static("\"0\"")),
                };
                let br = br_siblings.remove(path).map(|bytes| Variant {
                    bytes,
                    etag: HeaderValue::from_str(&etag_of(bytes, "-br"))
                        .unwrap_or(HeaderValue::from_static("\"0-br\"")),
                });
                let gz = gz_siblings.remove(path).map(|bytes| Variant {
                    bytes,
                    etag: HeaderValue::from_str(&etag_of(bytes, "-gz"))
                        .unwrap_or(HeaderValue::from_static("\"0-gz\"")),
                });
                (path, Embedded { identity, br, gz })
            })
            .collect();
        Self {
            source: Source::Embedded(files),
            cache_control: None,
            etag: false,
        }
    }

    /// Files returned by `read`, which receives the normalized path. It
    /// must itself keep symlinks inside its root from leading outside it.
    pub fn callback(read: impl Fn(&str) -> Option<Bytes> + 'static) -> Self {
        Self {
            source: Source::Callback(Box::new(read)),
            cache_control: None,
            etag: false,
        }
    }

    /// Files read through `wasi:filesystem` from `root`, which must be a
    /// directory the host preopened. Each request costs the filesystem host
    /// calls; prefer [`Assets::embedded`] or a host fileserver for volume.
    pub fn dir(root: impl Into<String>) -> Self {
        Self {
            source: Source::Dir(root.into().trim_end_matches('/').to_owned()),
            cache_control: None,
            etag: false,
        }
    }

    /// Sends this `Cache-Control` value with every file.
    #[must_use]
    pub fn cache_control(mut self, value: &'static str) -> Self {
        self.cache_control = Some(HeaderValue::from_static(value));
        self
    }

    /// Answers `If-None-Match` with `304` for embedded files. Reads the
    /// request headers, so asset requests cost the header host calls.
    #[must_use]
    pub fn revalidate(mut self) -> Self {
        self.etag = true;
        self
    }

    /// Whether serving `rest` will inspect request headers (`Accept-Encoding`
    /// for precompressed siblings or `If-None-Match` when `revalidate()` is on).
    #[cfg(any(
        feature = "wasip3",
        all(
            feature = "workers",
            target_arch = "wasm32",
            not(target_feature = "atomics")
        )
    ))]
    pub(crate) fn needs_headers(&self, rest: &str) -> bool {
        let Source::Embedded(files) = &self.source else {
            return false;
        };
        let Ok(path) = normalize(rest) else {
            return false;
        };
        files.get(path.as_str()).is_some_and(|file| {
            self.etag || file.br.is_some() || file.gz.is_some()
        })
    }

    /// The reply for `rest`, the request path after the prefix.
    #[cfg_attr(
        not(any(
            feature = "wasi",
            feature = "wasip3",
            all(
                feature = "workers",
                target_arch = "wasm32",
                not(target_feature = "atomics")
            ),
            test
        )),
        expect(
            dead_code,
            reason = "other targets pass request headers directly"
        )
    )]
    pub(crate) fn serve(&self, rest: &str) -> Reply {
        self.serve_impl(rest, None)
    }

    /// The reply for `rest` using an already-parsed request header map.
    #[cfg(any(
        feature = "wasix",
        feature = "workers",
        feature = "wasip3",
        test
    ))]
    pub(crate) fn serve_with_headers(
        &self,
        rest: &str,
        req_headers: &HeaderMap,
    ) -> Reply {
        self.serve_impl(rest, Some(req_headers))
    }

    fn serve_impl(&self, rest: &str, req_headers: Option<&HeaderMap>) -> Reply {
        let path = match normalize(rest) {
            Ok(path) if !path.is_empty() => path,
            Ok(_) => return plain(StatusCode::NOT_FOUND, "Not found"),
            Err(_) => {
                return plain(StatusCode::BAD_REQUEST, "Invalid asset path");
            }
        };
        let (bytes, etag, has_compressed, encoding) = match &self.source {
            Source::Embedded(files) => match files.get(path.as_str()) {
                Some(file) => {
                    let has_compressed = file.br.is_some() || file.gz.is_some();
                    let encoding = if has_compressed {
                        let negotiated = match req_headers {
                            Some(h) => negotiate_from_map(h, file),
                            None => {
                                with_headers(|h| negotiate_from_map(h, file))
                            }
                        };
                        let Some(encoding) = negotiated else {
                            return not_acceptable();
                        };
                        encoding
                    } else {
                        Encoding::Identity
                    };
                    let variant = match encoding {
                        Encoding::Brotli => {
                            file.br.as_ref().unwrap_or(&file.identity)
                        }
                        Encoding::Gzip => {
                            file.gz.as_ref().unwrap_or(&file.identity)
                        }
                        Encoding::Identity => &file.identity,
                    };
                    (
                        Bytes::from_static(variant.bytes),
                        Some(&variant.etag),
                        has_compressed,
                        encoding,
                    )
                }
                None => return plain(StatusCode::NOT_FOUND, "Not found"),
            },
            Source::Callback(read) => match read(&path) {
                Some(bytes) => (bytes, None, false, Encoding::Identity),
                None => return plain(StatusCode::NOT_FOUND, "Not found"),
            },
            Source::Dir(root) => {
                match std::fs::read(format!("{root}/{path}")) {
                    Ok(bytes) => {
                        (Bytes::from(bytes), None, false, Encoding::Identity)
                    }
                    Err(_) => return plain(StatusCode::NOT_FOUND, "Not found"),
                }
            }
        };
        let mut headers = HeaderMap::with_capacity(7);
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static(content_type(&path)),
        );
        headers.insert(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        );
        if has_compressed {
            headers.insert(
                header::VARY,
                HeaderValue::from_static("accept-encoding"),
            );
        }
        if let Some(enc) = encoding.header_value() {
            headers.insert(header::CONTENT_ENCODING, enc);
        }
        if let Some(value) = &self.cache_control {
            headers.insert(header::CACHE_CONTROL, value.clone());
        }
        if let (true, Some(etag)) = (self.etag, etag) {
            headers.insert(header::ETAG, etag.clone());
            let fresh = match req_headers {
                Some(h) => header_map_none_match(h, etag),
                None => with_headers(|h| header_map_none_match(h, etag)),
            };
            if fresh {
                return Reply {
                    status: StatusCode::NOT_MODIFIED,
                    headers,
                    body: Body::Full(Bytes::new()),
                };
            }
        }
        headers.insert(header::CONTENT_LENGTH, HeaderValue::from(bytes.len()));
        Reply {
            status: StatusCode::OK,
            headers,
            body: Body::Full(bytes),
        }
    }
}

fn is_compressed_ext(path: &str) -> bool {
    std::path::Path::new(path).extension().is_some_and(|ext| {
        ext.eq_ignore_ascii_case("br") || ext.eq_ignore_ascii_case("gz")
    })
}

fn plain(status: StatusCode, message: &'static str) -> Reply {
    Reply::text(message).with_status(status)
}

fn not_acceptable() -> Reply {
    let mut reply = plain(StatusCode::NOT_ACCEPTABLE, "Not acceptable");
    reply
        .headers
        .insert(header::VARY, HeaderValue::from_static("accept-encoding"));
    reply
}

fn header_map_none_match(headers: &HeaderMap, etag: &HeaderValue) -> bool {
    headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .any(|value| none_match(value, etag))
}

fn negotiate_from_map(
    headers: &HeaderMap,
    file: &Embedded,
) -> Option<Encoding> {
    let mut br_q: Option<u16> = None;
    let mut gz_q: Option<u16> = None;
    let mut id_q: Option<u16> = None;
    let mut star_q: Option<u16> = None;
    for value in headers.get_all(header::ACCEPT_ENCODING) {
        let Ok(value) = value.to_str() else {
            continue;
        };
        for item in value.split(',') {
            let mut parts = item.split(';');
            let coding = parts.next().unwrap_or_default().trim();
            if coding.is_empty() {
                continue;
            }
            let Some(q) = parse_q(parts) else {
                continue;
            };
            if coding.eq_ignore_ascii_case("br") {
                br_q = Some(q);
            } else if coding.eq_ignore_ascii_case("gzip")
                || coding.eq_ignore_ascii_case("x-gzip")
            {
                gz_q = Some(q);
            } else if coding.eq_ignore_ascii_case("identity") {
                id_q = Some(q);
            } else if coding == "*" {
                star_q = Some(q);
            }
        }
    }
    let br = if file.br.is_some() {
        br_q.or(star_q).unwrap_or(0)
    } else {
        0
    };
    let gz = if file.gz.is_some() {
        gz_q.or(star_q).unwrap_or(0)
    } else {
        0
    };
    let id_acceptable = match (id_q, star_q) {
        (Some(q), _) => q > 0,
        (None, Some(0)) => false,
        (None, _) => true,
    };
    let id = id_q.unwrap_or(0);
    if br > 0 && br >= gz && br >= id {
        Some(Encoding::Brotli)
    } else if gz > 0 && gz >= id {
        Some(Encoding::Gzip)
    } else if id_acceptable {
        Some(Encoding::Identity)
    } else {
        None
    }
}

/// Parses RFC 9110 `qvalue` (`0`..=`1` with up to 3 decimals) into `0..=1000`.
fn parse_q<'a>(params: impl Iterator<Item = &'a str>) -> Option<u16> {
    let mut q = 1000u16;
    for param in params {
        let Some((k, v)) = param.split_once('=') else {
            continue;
        };
        if !k.trim().eq_ignore_ascii_case("q") {
            continue;
        }
        let v = v.trim();
        let parsed = if let Some(frac) = v.strip_prefix("1.") {
            if frac.is_empty()
                || frac.len() > 3
                || !frac.bytes().all(|b| b == b'0')
            {
                return None;
            }
            1000
        } else if v == "1" {
            1000
        } else if v == "0" {
            0
        } else {
            let frac = v.strip_prefix("0.")?;
            if frac.is_empty()
                || frac.len() > 3
                || !frac.bytes().all(|b| b.is_ascii_digit())
            {
                return None;
            }
            let mut val = frac.parse::<u16>().ok()?;
            for _ in frac.len()..3 {
                val *= 10;
            }
            val
        };
        q = parsed;
    }
    Some(q)
}

/// FNV-1a over the bytes: stable across builds of the same file.
fn etag_of(bytes: &[u8], suffix: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    let mut out = String::with_capacity(24);
    let _ = write!(out, "\"{hash:016x}-{:x}{suffix}\"", bytes.len());
    out
}

fn none_match(value: &HeaderValue, etag: &HeaderValue) -> bool {
    let Ok(value) = value.to_str() else {
        return false;
    };
    let etag = etag.to_str().unwrap_or_default();
    value.split(',').map(str::trim).any(|candidate| {
        candidate == "*" || candidate.trim_start_matches("W/") == etag
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refused(raw: &str, error: PathError) {
        assert_eq!(normalize(raw), Err(error), "{raw:?}");
    }

    #[test]
    fn accepts_plain_nested_and_dotted_names() {
        assert_eq!(normalize("").unwrap(), "");
        assert_eq!(normalize("app.wasm").unwrap(), "app.wasm");
        assert_eq!(normalize("a/b/c.js").unwrap(), "a/b/c.js");
        assert_eq!(normalize("a//b///c").unwrap(), "a/b/c");
        assert_eq!(normalize("a...b/..c").unwrap(), "a...b/..c");
        assert_eq!(normalize("my%20file.txt").unwrap(), "my file.txt");
        assert_eq!(normalize("%C3%A9t%C3%A9.css").unwrap(), "été.css");
    }

    #[test]
    fn refuses_bad_escapes_and_encodings() {
        refused("%", PathError::MalformedEscape);
        refused("a%2", PathError::MalformedEscape);
        refused("a%zz", PathError::MalformedEscape);
        refused("%ff%fe", PathError::InvalidUtf8);
        refused("a%2fb", PathError::EncodedSeparator);
        refused("a%2Fb", PathError::EncodedSeparator);
        refused("a%5cb", PathError::EncodedSeparator);
    }

    #[test]
    fn refuses_separators_controls_and_roots() {
        refused("a\\b", PathError::Backslash);
        refused("a%00b", PathError::ControlCharacter);
        refused("a\u{0}b", PathError::ControlCharacter);
        refused("a%0ab", PathError::ControlCharacter);
        refused("a%7fb", PathError::ControlCharacter);
        refused("/etc/passwd", PathError::Absolute);
        refused("c:/windows", PathError::DrivePrefix);
        refused("C:win", PathError::DrivePrefix);
    }

    #[test]
    fn refuses_dot_segments_literal_or_encoded() {
        refused(".", PathError::DotSegment);
        refused("a/./b", PathError::DotSegment);
        refused("../secret", PathError::DotSegment);
        refused("a/..", PathError::DotSegment);
        refused("%2e%2e/secret", PathError::DotSegment);
        refused("a/%2E/b", PathError::DotSegment);
    }

    #[test]
    fn refuses_double_encoding_that_hides_unsafe_bytes() {
        refused("a%252fb", PathError::ResidualEscape);
        refused("a%255cb", PathError::ResidualEscape);
        refused("a%2500b", PathError::ResidualEscape);
        refused("%252e%252e/x", PathError::ResidualEscape);
        refused("a%25252fb", PathError::ResidualEscape);
    }

    #[test]
    fn keeps_harmless_residual_escapes() {
        assert_eq!(normalize("100%25.txt").unwrap(), "100%.txt");
        assert_eq!(normalize("a%2541.txt").unwrap(), "a%41.txt");
        assert_eq!(normalize("v%252e1.js").unwrap(), "v%2e1.js");
    }

    fn separators(bytes: &[u8]) -> usize {
        bytes.split(|b| *b == b'/').count() - 1
    }

    /// No accepted path can be unsafe, for every short input.
    #[test]
    fn exhaustive_short_inputs_never_yield_an_unsafe_path() {
        const ALPHABET: &[u8] = b"./\\%25efa\0";
        fn walk(input: &mut Vec<u8>, depth: usize) {
            if let Ok(text) = std::str::from_utf8(input)
                && let Ok(path) = normalize(text)
            {
                assert_safe(text, &path);
            }
            if depth == 0 {
                return;
            }
            for byte in ALPHABET {
                input.push(*byte);
                walk(input, depth - 1);
                input.pop();
            }
        }
        walk(&mut Vec::new(), 6);
    }

    fn assert_safe(input: &str, path: &str) {
        assert!(!path.starts_with('/'), "{input:?} -> {path:?}");
        assert!(!path.contains('\\'), "{input:?} -> {path:?}");
        assert!(!path.chars().any(char::is_control), "{input:?} -> {path:?}");
        let mut probe = path.as_bytes().to_vec();
        for _ in 0..=MAX_PASSES {
            let text = String::from_utf8_lossy(&probe);
            assert!(
                !text.split('/').any(|s| s == "." || s == ".."),
                "{input:?} -> {path:?}"
            );
            let next = decode(&probe, Escapes::Lenient).unwrap();
            if next == probe {
                break;
            }
            assert!(
                !next.iter().any(|b| *b == b'\\' || b.is_ascii_control()),
                "{input:?} -> {path:?}"
            );
            assert_eq!(
                separators(&next),
                separators(&probe),
                "{input:?} -> {path:?} gains a separator when decoded"
            );
            probe = next;
        }
    }

    #[test]
    fn long_decoding_chains_stay_linear_and_are_refused() {
        let mut chain = String::from("%2f");
        for _ in 0..MAX_PASSES + 2 {
            chain = chain.replacen('%', "%25", 1);
        }
        let long = format!("a{}", chain.repeat(10_000));
        let start = std::time::Instant::now();
        assert!(normalize(&long).is_err());
        assert!(start.elapsed() < std::time::Duration::from_secs(2));
    }

    #[test]
    fn serves_embedded_files_with_type_length_and_nosniff() {
        let assets =
            Assets::embedded(&[("app.wasm", b"\0asm"), ("x.unknown", b"?")]);
        let reply = assets.serve("app.wasm");
        assert_eq!(reply.status, StatusCode::OK);
        assert_eq!(reply.headers[header::CONTENT_TYPE], "application/wasm");
        assert_eq!(reply.headers[header::CONTENT_LENGTH], "4");
        assert_eq!(reply.headers[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
        assert!(!reply.headers.contains_key(header::CACHE_CONTROL));
        assert!(!reply.headers.contains_key(header::ETAG));
        let reply = assets.serve("x.unknown");
        assert_eq!(
            reply.headers[header::CONTENT_TYPE],
            "application/octet-stream"
        );
        assert_eq!(assets.serve("missing.js").status, StatusCode::NOT_FOUND);
        assert_eq!(assets.serve("").status, StatusCode::NOT_FOUND);
        assert_eq!(assets.serve("../app.wasm").status, StatusCode::BAD_REQUEST);
    }

    #[test]
    fn callback_never_sees_a_refused_path() {
        let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let log = std::rc::Rc::clone(&seen);
        let assets = Assets::callback(move |path| {
            log.borrow_mut().push(path.to_owned());
            Some(Bytes::from_static(b"x"))
        });
        for raw in ["../x", "a%2fb", "a%252fb", "/abs", "a\\b", "ok//fine.css"]
        {
            assets.serve(raw);
        }
        assert_eq!(*seen.borrow(), ["ok/fine.css"]);
    }

    #[test]
    fn cache_control_and_etag_are_opt_in() {
        let assets = Assets::embedded(&[("a.css", b"body{}")])
            .cache_control("public, max-age=31536000, immutable")
            .revalidate();
        let reply = assets.serve("a.css");
        assert_eq!(
            reply.headers[header::CACHE_CONTROL],
            "public, max-age=31536000, immutable"
        );
        let etag = reply.headers[header::ETAG].clone();
        assert!(none_match(&etag, &etag));
        assert!(none_match(&HeaderValue::from_static("\"x\", *"), &etag));
        assert!(!none_match(&HeaderValue::from_static("\"x\""), &etag));
    }

    #[test]
    fn embedded_precompressed_negotiates_encoding_vary_and_etags() {
        let assets = Assets::embedded(&[
            ("app.js", b"console.log('raw')"),
            ("app.js.br", b"BR"),
            ("app.js.gz", b"GZ"),
            ("plain.css", b"body{}"),
            ("orphan.br", b"RAW_ORPHAN"),
        ])
        .revalidate();

        let mut ae_br_gz = HeaderMap::new();
        ae_br_gz.insert(
            header::ACCEPT_ENCODING,
            HeaderValue::from_static("gzip, br"),
        );

        // Plain file without compressed siblings omits Vary and Content-Encoding.
        let plain = assets.serve_with_headers("plain.css", &ae_br_gz);
        assert_eq!(plain.status, StatusCode::OK);
        assert!(!plain.headers.contains_key(header::VARY));
        assert!(!plain.headers.contains_key(header::CONTENT_ENCODING));

        // Paired .br sibling is not directly exposed; orphan .br still is.
        assert_eq!(assets.serve("app.js.br").status, StatusCode::NOT_FOUND);
        assert_eq!(assets.serve("orphan.br").status, StatusCode::OK);

        // Prefers br > gzip on equal quality.
        let br = assets.serve_with_headers("app.js", &ae_br_gz);
        assert_eq!(br.headers[header::CONTENT_ENCODING], "br");
        assert_eq!(br.headers[header::VARY], "accept-encoding");
        assert_eq!(br.headers[header::CONTENT_LENGTH], "2");
        let br_etag = br.headers[header::ETAG].clone();
        assert!(br_etag.to_str().unwrap().ends_with("-br\""));

        // q=0 disables br and falls back to gzip.
        let mut ae_gz = HeaderMap::new();
        ae_gz.insert(
            header::ACCEPT_ENCODING,
            HeaderValue::from_static("br;q=0, gzip;q=0.8"),
        );
        let gz = assets.serve_with_headers("app.js", &ae_gz);
        assert_eq!(gz.headers[header::CONTENT_ENCODING], "gzip");
        assert_eq!(gz.headers[header::VARY], "accept-encoding");

        // Identity fallback still emits Vary: accept-encoding and distinct ETag.
        let id = assets.serve_with_headers("app.js", &HeaderMap::new());
        assert!(!id.headers.contains_key(header::CONTENT_ENCODING));
        assert_eq!(id.headers[header::VARY], "accept-encoding");
        assert_ne!(id.headers[header::ETAG], br_etag);

        // 304 matches per-encoding ETag only.
        let mut inm_br_on_id = HeaderMap::new();
        inm_br_on_id.insert(header::IF_NONE_MATCH, br_etag);
        assert_eq!(
            assets.serve_with_headers("app.js", &inm_br_on_id).status,
            StatusCode::OK
        );
        inm_br_on_id
            .insert(header::ACCEPT_ENCODING, HeaderValue::from_static("br"));
        let not_mod = assets.serve_with_headers("app.js", &inm_br_on_id);
        assert_eq!(not_mod.status, StatusCode::NOT_MODIFIED);
        assert_eq!(not_mod.headers[header::CONTENT_ENCODING], "br");
        assert_eq!(not_mod.headers[header::VARY], "accept-encoding");

        // Explicit identity refusal returns 406 Not Acceptable with Vary.
        let br_only =
            Assets::embedded(&[("only.js", b"raw"), ("only.js.br", b"BR")])
                .revalidate();
        let mut refuse_id = HeaderMap::new();
        refuse_id.insert(
            header::ACCEPT_ENCODING,
            HeaderValue::from_static("gzip, identity;q=0"),
        );
        let refused = br_only.serve_with_headers("only.js", &refuse_id);
        assert_eq!(refused.status, StatusCode::NOT_ACCEPTABLE);
        assert_eq!(refused.headers[header::VARY], "accept-encoding");
    }
}
