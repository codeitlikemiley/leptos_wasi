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
    /// Optional per-tenant guest environment variables (`KEY=VAL`), merged on
    /// top of global [`crate::Options::env`].
    pub env: Vec<(String, String)>,
    /// Optional per-tenant PEM certificate chain for TLS SNI selection.
    pub tls_cert: Option<std::path::PathBuf>,
    /// Optional per-tenant PEM private key for TLS SNI selection.
    pub tls_key: Option<std::path::PathBuf>,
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
        env: Vec::new(),
        tls_cert: None,
        tls_key: None,
    };
    for opt in parts {
        if opt.trim().is_empty() {
            continue;
        }
        apply_tenant_option(&mut config, opt)?;
    }
    if config.tls_cert.is_some() != config.tls_key.is_some() {
        bail!(
            "tenant {:?} must specify both tls-cert and tls-key",
            config.host
        );
    }
    Ok(config)
}

fn apply_tenant_option(config: &mut TenantConfig, opt: &str) -> Result<()> {
    let opt_trimmed_start = opt.trim_start();
    let (key, val) = opt_trimmed_start.split_once('=').with_context(|| {
        format!("invalid tenant option for host {:?}", config.host)
    })?;
    match key.trim() {
        "assets" => {
            let val = val.trim();
            if !val.contains('=') {
                bail!(
                    "tenant assets option for host {:?} must be <prefix>=<dir>",
                    config.host
                );
            }
            config.assets.push(val.to_owned());
        }
        "max-memory-mib" => {
            let val = val.trim();
            let mib: usize = val
                .parse()
                .with_context(|| format!("invalid max-memory-mib {val:?}"))?;
            if mib == 0 {
                bail!("tenant max-memory-mib must be at least 1");
            }
            config.max_memory = Some(mib << 20);
        }
        "instances" => {
            let val = val.trim();
            let n: usize = val
                .parse()
                .with_context(|| format!("invalid instances {val:?}"))?;
            if n == 0 {
                bail!("tenant instances must be at least 1");
            }
            config.instances_per_thread = Some(n);
        }
        "env" => {
            let (env_key, env_val) =
                val.split_once('=').with_context(|| {
                    format!(
                        "tenant env option for host {:?} must be KEY=VALUE",
                        config.host
                    )
                })?;
            let env_key = env_key.trim();
            if env_key.is_empty() || env_key.contains('\0') {
                bail!(
                    "tenant env option for host {:?} has invalid key",
                    config.host
                );
            }
            config.env.push((env_key.to_owned(), env_val.to_owned()));
        }
        "tls-cert" => {
            let val = val.trim();
            if val.is_empty() {
                bail!(
                    "tenant tls-cert option for host {:?} must be non-empty",
                    config.host
                );
            }
            config.tls_cert = Some(std::path::PathBuf::from(val));
        }
        "tls-key" => {
            let val = val.trim();
            if val.is_empty() {
                bail!(
                    "tenant tls-key option for host {:?} must be non-empty",
                    config.host
                );
            }
            config.tls_key = Some(std::path::PathBuf::from(val));
        }
        other => {
            bail!("unknown tenant option {other:?} for host {:?}", config.host)
        }
    }
    Ok(())
}

/// Normalizes a `Host` header or configured tenant hostname:
/// strips an optional valid `:port`, lowercases ASCII, and rejects empty or
/// malformed hostnames (whitespace, control chars, `@`, `/`, etc.).
pub(crate) fn normalize_host(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix('[') {
        let (addr, after) = rest.split_once(']')?;
        let ipv6: std::net::Ipv6Addr = addr.parse().ok()?;
        if !after.is_empty() {
            let port = after.strip_prefix(':')?;
            if port.is_empty()
                || !port.bytes().all(|b| b.is_ascii_digit())
                || port.parse::<u16>().is_err()
            {
                return None;
            }
        }
        return Some(format!("[{ipv6}]"));
    }
    let host_part = if let Some((h, port)) = trimmed.split_once(':') {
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
    let host_part = host_part.trim_end_matches('.');
    if host_part.is_empty()
        || !host_part.bytes().all(|b| {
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
        let Some(colon) = line.iter().position(|b| *b == b':') else {
            continue;
        };
        let key = trim_ascii(&line[..colon]);
        if !key.eq_ignore_ascii_case(b"host") {
            continue;
        }
        if found.is_some() {
            return Err(HostError::Duplicate);
        }
        let value = std::str::from_utf8(&line[colon + 1..])
            .map_err(|_| HostError::Invalid)?;
        let normalized = normalize_host(value).ok_or(HostError::Invalid)?;
        found = Some(normalized);
    }
    found.ok_or(HostError::Missing)
}

fn trim_ascii(mut bytes: &[u8]) -> &[u8] {
    while let Some((first, rest)) = bytes.split_first() {
        if first.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    while let Some((last, rest)) = bytes.split_last() {
        if last.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    bytes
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
        assert_eq!(
            normalize_host("[0:0:0:0:0:0:0:1]:8080").as_deref(),
            Some("[::1]")
        );
        assert_eq!(normalize_host("[not-ipv6]").as_deref(), None);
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
        assert_eq!(
            extract_host(b"Host: a.example.com\r\nHost: \xff\r\n"),
            Err(HostError::Duplicate)
        );
        assert_eq!(extract_host(b"Host: \xff\r\n"), Err(HostError::Invalid));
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
        assert!(
            parse_tenant_spec("a.local=/a.wasm,tls-cert=/etc/a.crt").is_err()
        );
        assert!(
            parse_tenant_spec("a.local=/a.wasm,tls-key=/etc/a.key").is_err()
        );
        let tls_cfg = parse_tenant_spec(
            "a.local=/a.wasm,tls-cert=/etc/a.crt,tls-key=/etc/a.key",
        )
        .expect("tenant tls pair");
        assert_eq!(
            tls_cfg.tls_cert.as_deref(),
            Some(std::path::Path::new("/etc/a.crt"))
        );
        assert_eq!(
            tls_cfg.tls_key.as_deref(),
            Some(std::path::Path::new("/etc/a.key"))
        );
    }
}
