//! Native static files: `--assets /pkg=target/site/pkg`.
//!
//! Every regular file under the directory is read into memory at startup,
//! keyed by its relative path. A request under the prefix is percent-decoded
//! once and looked up exactly, so only files that existed at startup can be
//! served and no request path ever reaches the filesystem. These requests
//! never enter the guest.

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};

struct Variant {
    bytes: Vec<u8>,
    etag: String,
}

struct File {
    identity: Variant,
    br: Option<Variant>,
    gz: Option<Variant>,
    content_type: &'static str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Encoding {
    Identity,
    Gzip,
    Brotli,
}

impl Encoding {
    fn header_value(self) -> Option<&'static str> {
        match self {
            Self::Identity => None,
            Self::Gzip => Some("gzip"),
            Self::Brotli => Some("br"),
        }
    }
}

pub(crate) struct Mount {
    prefix: String,
    files: HashMap<String, File>,
}

#[derive(Clone, Default)]
pub(crate) struct Assets {
    mounts: Arc<[Mount]>,
    cache_control: Option<Arc<str>>,
}

impl Assets {
    /// Parses `--assets` values of the form `/prefix=dir`.
    pub(crate) fn load(
        specs: &[String],
        cache_control: Option<String>,
    ) -> Result<Self> {
        let mut mounts = Vec::new();
        for spec in specs {
            let (prefix, dir) = spec.split_once('=').with_context(|| {
                format!("--assets {spec}: expected /prefix=dir")
            })?;
            let prefix = prefix.trim_end_matches('/');
            if !prefix.starts_with('/') {
                bail!("--assets {spec}: prefix must start with /");
            }
            let root = Path::new(dir)
                .canonicalize()
                .with_context(|| format!("--assets {spec}: {dir}"))?;
            let mut raw = HashMap::new();
            walk(&root, &root, &mut raw, &mut HashSet::new())?;
            let files = pair_compressed(raw);
            eprintln!(
                "serving {} files under {prefix}/ from {}",
                files.len(),
                root.display()
            );
            mounts.push(Mount {
                prefix: prefix.to_owned(),
                files,
            });
        }
        Ok(Self {
            mounts: mounts.into(),
            cache_control: cache_control.map(Into::into),
        })
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.mounts.is_empty()
    }

    /// Writes the response for `target` if it is under a mount.
    pub(crate) fn respond(
        &self,
        method: &[u8],
        target: &[u8],
        headers: &[u8],
        out: &mut Vec<u8>,
    ) -> bool {
        let path = target
            .split(|byte| *byte == b'?')
            .next()
            .unwrap_or_default();
        let Some((mount, rest)) = self.mounts.iter().find_map(|mount| {
            let rest = path.strip_prefix(mount.prefix.as_bytes())?;
            Some((mount, rest.strip_prefix(b"/")?))
        }) else {
            return false;
        };
        let head = method == b"HEAD";
        if method != b"GET" && !head {
            simple(out, 405, "Method not allowed");
            return true;
        }
        let file = decode(rest).and_then(|key| mount.files.get(&key));
        let Some(file) = file else {
            simple(out, 404, "Not found");
            return true;
        };
        let has_compressed = file.br.is_some() || file.gz.is_some();
        let encoding = if has_compressed {
            let Some(encoding) = negotiate_encoding(headers, file) else {
                not_acceptable(out, method);
                return true;
            };
            encoding
        } else {
            Encoding::Identity
        };
        let variant = match encoding {
            Encoding::Brotli => file.br.as_ref().unwrap_or(&file.identity),
            Encoding::Gzip => file.gz.as_ref().unwrap_or(&file.identity),
            Encoding::Identity => &file.identity,
        };
        let fresh = header_values(headers, "if-none-match").any(|value| {
            value.split(',').map(str::trim).any(|candidate| {
                candidate == "*"
                    || candidate.trim_start_matches("W/") == variant.etag
            })
        });
        let status = if fresh { "304 Not Modified" } else { "200 OK" };
        let _ = write!(
            out,
            "HTTP/1.1 {status}\r\ncontent-type: {}\r\nx-content-type-options: nosniff\r\netag: {}\r\n",
            file.content_type, variant.etag
        );
        if has_compressed {
            out.extend_from_slice(b"vary: accept-encoding\r\n");
        }
        if let Some(enc) = encoding.header_value() {
            let _ = write!(out, "content-encoding: {enc}\r\n");
        }
        if let Some(value) = &self.cache_control {
            let _ = write!(out, "cache-control: {value}\r\n");
        }
        if fresh {
            out.extend_from_slice(b"\r\n");
            return true;
        }
        let _ = write!(out, "content-length: {}\r\n\r\n", variant.bytes.len());
        if !head {
            out.extend_from_slice(&variant.bytes);
        }
        true
    }
}

fn is_compressed_ext(path: &str) -> bool {
    Path::new(path).extension().is_some_and(|ext| {
        ext.eq_ignore_ascii_case("br") || ext.eq_ignore_ascii_case("gz")
    })
}

fn pair_compressed(mut raw: HashMap<String, Vec<u8>>) -> HashMap<String, File> {
    let mut br_siblings = HashMap::new();
    let mut gz_siblings = HashMap::new();
    let keys: Vec<String> = raw.keys().cloned().collect();
    for key in keys {
        if let Some(base) = key.strip_suffix(".br")
            && !is_compressed_ext(base)
            && raw.contains_key(base)
            && let Some(bytes) = raw.remove(&key)
        {
            br_siblings.insert(base.to_owned(), bytes);
        } else if let Some(base) = key.strip_suffix(".gz")
            && !is_compressed_ext(base)
            && raw.contains_key(base)
            && let Some(bytes) = raw.remove(&key)
        {
            gz_siblings.insert(base.to_owned(), bytes);
        }
    }
    raw.into_iter()
        .map(|(key, bytes)| {
            let content_type = content_type(&key);
            let identity = Variant {
                etag: etag_of(&bytes, ""),
                bytes,
            };
            let br = br_siblings.remove(&key).map(|bytes| Variant {
                etag: etag_of(&bytes, "-br"),
                bytes,
            });
            let gz = gz_siblings.remove(&key).map(|bytes| Variant {
                etag: etag_of(&bytes, "-gz"),
                bytes,
            });
            (
                key,
                File {
                    identity,
                    br,
                    gz,
                    content_type,
                },
            )
        })
        .collect()
}

fn walk(
    root: &Path,
    dir: &Path,
    files: &mut HashMap<String, Vec<u8>>,
    seen: &mut HashSet<PathBuf>,
) -> Result<()> {
    // A symlink back to a directory already walked would loop forever.
    if !seen.insert(dir.to_path_buf()) {
        return Ok(());
    }
    for entry in std::fs::read_dir(dir)? {
        let path: PathBuf = entry?.path().canonicalize()?;
        // A symlink that leads outside the root is skipped.
        if !path.starts_with(root) {
            continue;
        }
        if path.is_dir() {
            walk(root, &path, files, seen)?;
        } else if path.is_file() {
            let Some(key) = path
                .strip_prefix(root)
                .ok()
                .and_then(|relative| relative.to_str())
                .map(|relative| relative.replace('\\', "/"))
            else {
                continue;
            };
            files.insert(key, std::fs::read(&path)?);
        }
    }
    Ok(())
}

fn simple(out: &mut Vec<u8>, status: u16, message: &str) {
    let _ = write!(
        out,
        "HTTP/1.1 {status} {}\r\ncontent-type: text/plain; charset=utf-8\r\ncontent-length: {}\r\n\r\n{message}",
        crate::imports::reason(status),
        message.len()
    );
}

fn not_acceptable(out: &mut Vec<u8>, method: &[u8]) {
    const MSG: &str = "Not acceptable";
    let _ = write!(
        out,
        "HTTP/1.1 406 Not Acceptable\r\ncontent-type: text/plain; charset=utf-8\r\nvary: accept-encoding\r\ncontent-length: {}\r\n\r\n",
        MSG.len()
    );
    if method != b"HEAD" {
        out.extend_from_slice(MSG.as_bytes());
    }
}

fn header_values<'a>(
    headers: &'a [u8],
    name: &'a str,
) -> impl Iterator<Item = &'a str> {
    headers
        .split(|byte| *byte == b'\n')
        .filter_map(move |line| {
            let line = std::str::from_utf8(line).ok()?;
            let (key, value) = line.split_once(':')?;
            key.trim().eq_ignore_ascii_case(name).then(|| value.trim())
        })
}

fn negotiate_encoding(headers: &[u8], file: &File) -> Option<Encoding> {
    let mut br_q: Option<u16> = None;
    let mut gz_q: Option<u16> = None;
    let mut id_q: Option<u16> = None;
    let mut star_q: Option<u16> = None;
    for value in header_values(headers, "accept-encoding") {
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
    // Prefer br > gzip > identity by highest positive quality; return None when
    // no available encoding is acceptable (e.g. identity;q=0 or *;q=0).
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

/// One percent-decoding pass, refusing malformed escapes and non-UTF-8.
fn decode(input: &[u8]) -> Option<String> {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        if input[i] == b'%' {
            let high = char::from(*input.get(i + 1)?).to_digit(16)?;
            let low = char::from(*input.get(i + 2)?).to_digit(16)?;
            out.push(u8::try_from(high * 16 + low).ok()?);
            i += 3;
        } else {
            out.push(input[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn etag_of(bytes: &[u8], suffix: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("\"{hash:016x}-{:x}{suffix}\"", bytes.len())
}

fn content_type(path: &str) -> &'static str {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn mount() -> Assets {
        let mut raw = HashMap::new();
        for (key, bytes) in [("app.js", &b"js"[..]), ("a b/c.wasm", b"\0asm")] {
            raw.insert(key.to_owned(), bytes.to_vec());
        }
        Assets {
            mounts: Arc::from(vec![Mount {
                prefix: "/pkg".to_owned(),
                files: pair_compressed(raw),
            }]),
            cache_control: Some("public, max-age=60".into()),
        }
    }

    fn get(
        assets: &Assets,
        method: &str,
        target: &str,
        headers: &str,
    ) -> Option<String> {
        let mut out = Vec::new();
        assets
            .respond(
                method.as_bytes(),
                target.as_bytes(),
                headers.as_bytes(),
                &mut out,
            )
            .then(|| String::from_utf8_lossy(&out).into_owned())
    }

    #[cfg(unix)]
    #[test]
    fn symlink_loop_is_walked_once() {
        let dir = std::env::temp_dir()
            .join(format!("lean-assets-loop-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub/app.js"), "js").unwrap();
        std::os::unix::fs::symlink(&dir, dir.join("sub/up")).unwrap();
        let root = dir.canonicalize().unwrap();
        let mut files = HashMap::new();
        walk(&root, &root, &mut files, &mut HashSet::new()).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(files.keys().collect::<Vec<_>>(), ["sub/app.js"]);
    }

    #[test]
    fn serves_files_with_headers() {
        let assets = mount();
        let out = get(&assets, "GET", "/pkg/app.js?v=1", "").unwrap();
        assert!(out.starts_with("HTTP/1.1 200 OK\r\n"), "{out}");
        assert!(
            out.contains("content-type: text/javascript; charset=utf-8\r\n")
        );
        assert!(out.contains("x-content-type-options: nosniff\r\n"));
        assert!(out.contains("cache-control: public, max-age=60\r\n"));
        assert!(out.ends_with("content-length: 2\r\n\r\njs"), "{out}");
        let out = get(&assets, "GET", "/pkg/a%20b/c.wasm", "").unwrap();
        assert!(out.contains("application/wasm"));
    }

    #[test]
    fn head_and_revalidation() {
        let assets = mount();
        let out = get(&assets, "HEAD", "/pkg/app.js", "").unwrap();
        assert!(out.ends_with("content-length: 2\r\n\r\n"), "{out}");
        let etag = etag_of(b"js", "");
        let out = get(
            &assets,
            "GET",
            "/pkg/app.js",
            &format!("If-None-Match: {etag}\r\n"),
        )
        .unwrap();
        assert!(out.starts_with("HTTP/1.1 304"), "{out}");
        assert!(out.ends_with("\r\n\r\n"));
    }

    #[test]
    fn only_known_files_under_the_prefix() {
        let assets = mount();
        assert!(get(&assets, "GET", "/pkgx/app.js", "").is_none());
        assert!(get(&assets, "GET", "/", "").is_none());
        for target in [
            "/pkg/../app.js",
            "/pkg/%2e%2e/app.js",
            "/pkg/a%2fb",
            "/pkg/%",
            "/pkg/",
        ] {
            let out = get(&assets, "GET", target, "").unwrap();
            assert!(out.starts_with("HTTP/1.1 404"), "{target}: {out}");
        }
        let out = get(&assets, "POST", "/pkg/app.js", "").unwrap();
        assert!(out.starts_with("HTTP/1.1 405"));
    }

    #[test]
    fn loads_a_directory_and_skips_escaping_symlinks() {
        let root = std::env::temp_dir()
            .join(format!("lean-assets-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("site/nested")).unwrap();
        std::fs::write(root.join("site/nested/x.css"), "body{}").unwrap();
        std::fs::write(root.join("secret.txt"), "no").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(
            root.join("secret.txt"),
            root.join("site/leak.txt"),
        )
        .unwrap();
        let spec = format!("/pkg={}", root.join("site").display());
        let assets = Assets::load(&[spec], None).unwrap();
        assert!(
            get(&assets, "GET", "/pkg/nested/x.css", "")
                .unwrap()
                .ends_with("body{}")
        );
        assert!(
            get(&assets, "GET", "/pkg/leak.txt", "")
                .unwrap()
                .starts_with("HTTP/1.1 404")
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn negotiates_precompressed_br_and_gz_with_vary_and_etags() {
        let mut raw = HashMap::new();
        raw.insert("app.js".to_owned(), b"console.log('raw')".to_vec());
        raw.insert("app.js.br".to_owned(), b"BR_BYTES".to_vec());
        raw.insert("app.js.gz".to_owned(), b"GZ_BYTES".to_vec());
        raw.insert("plain.txt".to_owned(), b"hello".to_vec());
        raw.insert("orphan.br".to_owned(), b"RAW_ORPHAN".to_vec());
        let assets = Assets {
            mounts: Arc::from(vec![Mount {
                prefix: "/pkg".to_owned(),
                files: pair_compressed(raw),
            }]),
            cache_control: None,
        };

        // Uncompressed-only file skips Vary and Content-Encoding.
        let plain = get(
            &assets,
            "GET",
            "/pkg/plain.txt",
            "Accept-Encoding: br, gzip\r\n",
        )
        .unwrap();
        assert!(!plain.contains("vary:"), "{plain}");
        assert!(!plain.contains("content-encoding:"), "{plain}");
        assert!(plain.ends_with("hello"), "{plain}");

        // Paired siblings are not directly served under .br / .gz routes.
        assert!(
            get(&assets, "GET", "/pkg/app.js.br", "")
                .unwrap()
                .starts_with("HTTP/1.1 404")
        );
        // Orphan .br with no base file remains directly servable.
        assert!(
            get(&assets, "GET", "/pkg/orphan.br", "")
                .unwrap()
                .ends_with("RAW_ORPHAN")
        );

        // Prefers br over gzip on equal quality.
        let br = get(
            &assets,
            "GET",
            "/pkg/app.js",
            "Accept-Encoding: gzip, deflate, br\r\n",
        )
        .unwrap();
        assert!(br.contains("content-type: text/javascript"), "{br}");
        assert!(br.contains("content-encoding: br\r\n"), "{br}");
        assert!(br.contains("vary: accept-encoding\r\n"), "{br}");
        assert!(br.ends_with("BR_BYTES"), "{br}");

        // Respects q=0 for br and falls back to gzip.
        let gz = get(
            &assets,
            "GET",
            "/pkg/app.js",
            "Accept-Encoding: br;q=0, gzip;q=0.8\r\n",
        )
        .unwrap();
        assert!(gz.contains("content-encoding: gzip\r\n"), "{gz}");
        assert!(gz.contains("vary: accept-encoding\r\n"), "{gz}");
        assert!(gz.ends_with("GZ_BYTES"), "{gz}");

        // Respects higher q for gzip over br.
        let gz_pref = get(
            &assets,
            "GET",
            "/pkg/app.js",
            "Accept-Encoding: br;q=0.5, gzip;q=0.9\r\n",
        )
        .unwrap();
        assert!(gz_pref.contains("content-encoding: gzip\r\n"), "{gz_pref}");
        assert!(gz_pref.ends_with("GZ_BYTES"), "{gz_pref}");

        // Identity fallback still emits Vary: accept-encoding.
        let id = get(&assets, "GET", "/pkg/app.js", "").unwrap();
        assert!(!id.contains("content-encoding:"), "{id}");
        assert!(id.contains("vary: accept-encoding\r\n"), "{id}");
        assert!(id.ends_with("console.log('raw')"), "{id}");

        // Distinct ETags per encoding: br ETag does not match identity, matches br.
        let br_etag = br
            .lines()
            .find_map(|line| line.strip_prefix("etag: "))
            .unwrap();
        let id_etag = id
            .lines()
            .find_map(|line| line.strip_prefix("etag: "))
            .unwrap();
        assert_ne!(br_etag, id_etag);
        assert!(br_etag.ends_with("-br\""));

        let miss = get(
            &assets,
            "GET",
            "/pkg/app.js",
            &format!("If-None-Match: {br_etag}\r\n"),
        )
        .unwrap();
        assert!(miss.starts_with("HTTP/1.1 200 OK"), "{miss}");

        let hit = get(
            &assets,
            "GET",
            "/pkg/app.js",
            &format!("Accept-Encoding: br\r\nIf-None-Match: {br_etag}\r\n"),
        )
        .unwrap();
        assert!(hit.starts_with("HTTP/1.1 304 Not Modified"), "{hit}");
        assert!(hit.contains("content-encoding: br\r\n"), "{hit}");
        assert!(hit.contains("vary: accept-encoding\r\n"), "{hit}");
    }

    #[test]
    fn explicit_identity_refusal_returns_406_with_vary() {
        let mut br_only = HashMap::new();
        br_only.insert("only.js".to_owned(), b"raw".to_vec());
        br_only.insert("only.js.br".to_owned(), b"BR".to_vec());
        let br_only_assets = Assets {
            mounts: Arc::from(vec![Mount {
                prefix: "/pkg".to_owned(),
                files: pair_compressed(br_only),
            }]),
            cache_control: None,
        };
        let refused = get(
            &br_only_assets,
            "GET",
            "/pkg/only.js",
            "Accept-Encoding: gzip, identity;q=0\r\n",
        )
        .unwrap();
        assert!(
            refused.starts_with("HTTP/1.1 406 Not Acceptable"),
            "{refused}"
        );
        assert!(refused.contains("vary: accept-encoding\r\n"), "{refused}");
        let refused_star = get(
            &br_only_assets,
            "GET",
            "/pkg/only.js",
            "Accept-Encoding: *;q=0\r\n",
        )
        .unwrap();
        assert!(
            refused_star.starts_with("HTTP/1.1 406 Not Acceptable"),
            "{refused_star}"
        );
        assert!(
            refused_star.contains("vary: accept-encoding\r\n"),
            "{refused_star}"
        );
        let refused_head = get(
            &br_only_assets,
            "HEAD",
            "/pkg/only.js",
            "Accept-Encoding: gzip, identity;q=0\r\n",
        )
        .unwrap();
        assert!(
            refused_head.starts_with("HTTP/1.1 406 Not Acceptable"),
            "{refused_head}"
        );
        assert!(
            refused_head.contains("vary: accept-encoding\r\n"),
            "{refused_head}"
        );
        assert!(
            refused_head.contains("content-length: 14\r\n"),
            "{refused_head}"
        );
        assert!(refused_head.ends_with("\r\n\r\n"), "{refused_head}");
    }
}
