//! Multi-tenant configuration, `--tenant` parsing, and strict RFC 9110 `Host`
//! header normalization/validation for `lean-wasmtime-host`.

use anyhow::{Context, Result, bail};

/// Configuration for one tenant in multi-tenant mode (`--tenant`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TenantConfig {
    /// Normalized lowercase hostname without port (e.g. `"app-a.example.com"`
    /// or `"[::1]"`).
    pub host: String,
    /// Path to the tenant's `.wasm` core module or `.cwasm` artifact.
    pub module: String,
    /// Optional per-tenant static asset mounts (`prefix=dir`).
    pub assets: Vec<String>,
    /// Optional per-tenant override for max linear memory in bytes.
    pub max_memory: Option<usize>,
    /// Optional per-tenant override for max concurrent instances per worker
    /// thread.
    pub instances_per_thread: Option<usize>,
}

/// Errors returned when validating an incoming HTTP/1.1 `Host` header in
/// multi-tenant mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HostError {
    /// No `Host` header was sent (or its value was empty).
    Missing,
    /// More than one `Host` header was sent (ambiguous / smuggling risk).
    Duplicate,
    /// The `Host` header value was syntactically invalid.
    Invalid,
}

/// Parses one `--tenant` spec:
/// `<host>=<module>[,assets=<prefix>=<dir>][,max-memory-mib=<N>][,instances=<N>]`.
pub(crate) fn parse_tenant_spec(raw: &str) -> Result<TenantConfig> {
    let mut parts = raw.split(',');
    let first = parts
        .next()
        .filter(|s| !s.is_empty())
        .with_context(|| format!("empty tenant spec {raw:?}"))?;
    let (raw_host, module) = first.split_once('=').with_context(|| {
        format!("tenant spec {raw:?} must start with <host>=<module>")
    })?;
    let host = normalize_host(raw_host)
        .ok_or_else(|| anyhow::anyhow!("invalid tenant host {raw_host:?}"))?;
    let module = module.trim();
    if module.is_empty() {
        bail!("tenant {host:?} requires a non-empty module path");
    }
    let mut config = TenantConfig {
        host,
        module: module.to_owned(),
        assets: Vec::new(),
        max_memory: None,
        instances_per_thread: None,
    };
    for opt in parts {
        let opt = opt.trim();
        if opt.is_empty() {
            continue;
        }
        let (key, val) = opt.split_once('=').with_context(|| {
            format!("invalid tenant option {opt:?} in {raw:?}")
        })?;
        match key.trim() {
            "assets" => {
                if !val.contains('=') {
                    bail!(
                        "tenant assets option {val:?} must be <prefix>=<dir>"
                    );
                }
                config.assets.push(val.to_owned());
            }
            "max-memory-mib" => {
                let mib: usize = val.parse().with_context(|| {
                    format!("invalid max-memory-mib {val:?}")
                })?;
                if mib == 0 {
                    bail!("tenant max-memory-mib must be at least 1");
                }
                config.max_memory = Some(mib << 20);
            }
            "instances" => {
                let n: usize = val
                    .parse()
                    .with_context(|| format!("invalid instances {val:?}"))?;
                if n == 0 {
                    bail!("tenant instances must be at least 1");
                }
                config.instances_per_thread = Some(n);
            }
            other => bail!("unknown tenant option {other:?} in {raw:?}"),
        }
    }
    Ok(config)
}

/// Normalizes a `Host` header or configured tenant hostname:
/// strips an optional valid `:port`, lowercases ASCII, and rejects empty or
/// malformed hostnames (whitespace, control chars, `@`, `/`, etc.).
pub(crate) fn normalize_host(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let host_part = if let Some(rest) = trimmed.strip_prefix('[') {
        let (addr, after) = rest.split_once(']')?;
        if addr.is_empty()
            || !addr
                .bytes()
                .all(|b| b.is_ascii_hexdigit() || b == b':' || b == b'.')
        {
            return None;
        }
        if !after.is_empty() {
            let port = after.strip_prefix(':')?;
            if port.is_empty()
                || !port.bytes().all(|b| b.is_ascii_digit())
                || port.parse::<u16>().is_err()
            {
                return None;
            }
        }
        &trimmed[..=addr.len() + 1]
    } else if let Some((h, port)) = trimmed.split_once(':') {
        if port.is_empty()
            || !port.bytes().all(|b| b.is_ascii_digit())
            || port.parse::<u16>().is_err()
        {
            return None;
        }
        h
    } else {
        trimmed
    };
    if host_part.is_empty() {
        return None;
    }
    if !host_part.starts_with('[')
        && !host_part.bytes().all(|b| {
            b.is_ascii_alphanumeric() || b == b'.' || b == b'-' || b == b'_'
        })
    {
        return None;
    }
    Some(host_part.to_ascii_lowercase())
}

/// Extracts and validates the single `Host` header from raw HTTP/1.1 headers.
pub(crate) fn extract_host(headers: &[u8]) -> Result<String, HostError> {
    let mut found: Option<String> = None;
    for line in headers.split(|b| *b == b'\n') {
        let Ok(line) = std::str::from_utf8(line) else {
            continue;
        };
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        if !key.trim().eq_ignore_ascii_case("host") {
            continue;
        }
        if found.is_some() {
            return Err(HostError::Duplicate);
        }
        let normalized = normalize_host(value).ok_or(HostError::Invalid)?;
        found = Some(normalized);
    }
    found.ok_or(HostError::Missing)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_hosts_and_strips_valid_ports() {
        assert_eq!(
            normalize_host("App-A.Example.COM:8080").as_deref(),
            Some("app-a.example.com")
        );
        assert_eq!(normalize_host("localhost").as_deref(), Some("localhost"));
        assert_eq!(normalize_host("[::1]:3000").as_deref(), Some("[::1]"));
        assert_eq!(normalize_host("[::1]").as_deref(), Some("[::1]"));
        assert_eq!(normalize_host(""), None);
        assert_eq!(normalize_host("bad host"), None);
        assert_eq!(normalize_host("evil@example.com"), None);
        assert_eq!(normalize_host("example.com/path"), None);
        assert_eq!(normalize_host("example.com:abc"), None);
        assert_eq!(normalize_host("example.com:"), None);
    }

    #[test]
    fn extract_host_rejects_missing_duplicate_and_invalid() {
        assert_eq!(
            extract_host(b"Accept: */*\r\nHost: API.Example.com:443\r\n"),
            Ok("api.example.com".into())
        );
        assert_eq!(extract_host(b"Accept: */*\r\n"), Err(HostError::Missing));
        assert_eq!(
            extract_host(b"Host: a.example.com\r\nHost: b.example.com\r\n"),
            Err(HostError::Duplicate)
        );
        assert_eq!(
            extract_host(b"Host: bad/host\r\n"),
            Err(HostError::Invalid)
        );
    }

    #[test]
    fn parses_tenant_spec_with_options() {
        let cfg = parse_tenant_spec(
            "App-A.Local:8080=/srv/a.wasm,assets=/pkg=/srv/a/pkg,max-memory-mib=64,instances=12",
        )
        .expect("valid tenant spec");
        assert_eq!(cfg.host, "app-a.local");
        assert_eq!(cfg.module, "/srv/a.wasm");
        assert_eq!(cfg.assets, vec!["/pkg=/srv/a/pkg"]);
        assert_eq!(cfg.max_memory, Some(64 << 20));
        assert_eq!(cfg.instances_per_thread, Some(12));

        assert!(parse_tenant_spec("missing_equals").is_err());
        assert!(parse_tenant_spec("a.local=/a.wasm,instances=0").is_err());
        assert!(parse_tenant_spec("a.local=/a.wasm,max-memory-mib=0").is_err());
        assert!(parse_tenant_spec("a.local=/a.wasm,bogus=1").is_err());
    }
}
