//! Custom Wasmtime host for the lean adapter's core module.
//!
//! Each worker thread runs a single-threaded tokio runtime with its own
//! `SO_REUSEPORT` listener and its own pool of guest instances. A request
//! borrows an idle instance (or creates one), calls the guest's
//! `wasi:http/incoming-handler#handle` export directly and returns the
//! instance to the pool. A request that waits on host I/O suspends only
//! its own instance; other requests on the thread keep running.
//!
//! Exposes a library API ([`Options`], [`precompile`], [`run`],
//! [`run_with_state`]) so both the standalone `lean-wasmtime-host` binary
//! and future `containerd-shim-wasm` shims can share the exact same runtime.

mod assets;
mod compress;
mod crypto;
mod h2;
mod h3;
mod imports;
pub mod k8s;
mod mailbox;
mod rng;
mod stream_body;
mod tenant;
mod tls;

pub use tenant::TenantConfig;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use assets::Assets;
use imports::{
    BodyWaitTracker, Framing, Host, INCOMING_REQUEST, RESPONSE_OUTPARAM,
    RequestBodyStream, StreamBodyError, write_chunk,
};
use k8s::RuntimeState;
use mailbox::Mailbox;
use socket2::{Domain, Protocol, Socket, Type};
use stream_body::{
    STREAM_BODY_THRESHOLD, STREAM_CHANNEL_CAPACITY, StreamBodyConfig,
    StreamBodyMode, read_stream_body,
};
use tls::ConnWriter;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::net::TcpStream;
use tokio::sync::{Notify, Semaphore, mpsc};
use tokio_rustls::TlsAcceptor;
use wasmtime::{
    Config, Engine, InstanceAllocationStrategy, InstancePre, Linker, Module,
    OptLevel, PoolingAllocationConfig, Store, StoreLimitsBuilder, TypedFunc,
};

const HANDLE: &str = "wasi:http/incoming-handler@0.2.12#handle";
const EPOCH_TICK: Duration = Duration::from_millis(10);
const MAX_HEAD: usize = 64 * 1024;
const MAX_CONCURRENT_TLS_HANDSHAKES_PER_WORKER: usize = 256;

/// Source of a Wasm core module or AOT-precompiled `.cwasm` artifact.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum ModuleSource {
    /// Load a `.wasm` or `.cwasm` file from disk.
    File(std::path::PathBuf),
    /// Load a module from in-memory bytes (for example, an OCI Wasm layer
    /// supplied by `containerd-shim-wasm`).
    Bytes {
        /// Raw `.wasm` core module bytes or AOT-precompiled `.cwasm` bytes.
        bytes: Vec<u8>,
        /// Whether `bytes` were AOT-precompiled by [`precompile_bytes`] with
        /// matching Wasmtime version and engine settings.
        precompiled: bool,
    },
}

/// Configuration for [`run`], [`run_with_state`], [`run_with_source`], and
/// [`precompile`].
#[derive(Debug, Clone)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "CLI flag options naturally carry independent boolean toggles"
)]
pub struct Options {
    /// Listen address for HTTP traffic (default: `127.0.0.1:8080`).
    pub addr: SocketAddr,
    /// Optional Kubernetes admin address serving `/healthz`, `/readyz`,
    /// and Prometheus `/metrics`.
    pub admin_addr: Option<SocketAddr>,
    /// Optional per-request access log format (default: [`k8s::LogFormat::Off`]).
    pub log_format: k8s::LogFormat,
    /// Number of `SO_REUSEPORT` worker threads (or cgroup-aware `auto`).
    pub threads: usize,
    /// Max concurrent Wasm instances per worker thread.
    pub instances_per_thread: usize,
    /// Max requests an instance handles before being recycled.
    pub max_reuse: u64,
    /// Max linear memory per instance in bytes.
    pub max_memory: usize,
    /// Max HTTP request body size in bytes.
    pub max_body: usize,
    /// Per-request execution timeout.
    pub timeout: Duration,
    /// Timeout to finish reading a started HTTP request.
    pub read_timeout: Duration,
    /// Idle keep-alive timeout (`None` disables it).
    pub idle_timeout: Option<Duration>,
    /// Max time to drain in-flight requests on `SIGTERM`/`SIGINT`.
    pub shutdown_timeout: Duration,
    /// Enable Wasmtime's pooling allocator.
    pub pooling: bool,
    /// Enable Wasmtime epoch interruption.
    pub epoch: bool,
    /// Path prefixes that run on the epoch-interrupted lane.
    pub epoch_paths: Vec<String>,
    /// Serve a static `"Hello, World!"` response without loading a module.
    pub static_mode: bool,
    /// Native static asset mounts (`prefix=dir`).
    pub assets: Vec<String>,
    /// Optional `Cache-Control` header for static assets.
    pub assets_cache_control: Option<String>,
    /// Path to a `.wasm` core module or AOT-precompiled `.cwasm` artifact.
    pub module: Option<String>,
    /// Multi-tenant configurations (`--tenant host=module,...`). When
    /// non-empty, incoming requests are routed by normalized `Host` header to
    /// isolated per-tenant pools.
    pub tenants: Vec<TenantConfig>,
    /// Optional explicit Wasmtime target triple (e.g.
    /// `x86_64-unknown-linux-gnu`) to disable host-CPU feature inference
    /// during `--precompile` for portable cluster-wide `.cwasm` images.
    pub target: Option<String>,
    /// When set, precompile `module` to this `.cwasm` output path and exit.
    pub precompile_out: Option<String>,
    /// Optional PEM-encoded TLS certificate chain. Must be paired with
    /// [`Self::tls_key`]; when both are set, [`Self::addr`] serves HTTPS
    /// (HTTP/1.1 with ALPN `http/1.1`) while [`Self::admin_addr`] remains
    /// cleartext HTTP/1.1.
    pub tls_cert: Option<std::path::PathBuf>,
    /// Optional PEM-encoded TLS private key paired with [`Self::tls_cert`].
    pub tls_key: Option<std::path::PathBuf>,
    /// Optional interval for polling TLS certificate/key files on disk and
    /// hot-reloading on change (`--tls-reload-secs` / `LEAN_HOST_TLS_RELOAD_SECS`).
    /// `SIGHUP` always triggers an immediate reload on Unix when TLS is enabled.
    pub tls_reload_interval: Option<Duration>,
    /// Explicit guest environment variables (`wasi:cli/environment`). Empty by
    /// default so host process secrets are never leaked to guests.
    pub env: Vec<(String, String)>,
    /// Enable opt-in dynamic `br`/`gzip` compression for buffered text/HTML/JSON
    /// responses above 1 KiB (`--compress` / `LEAN_HOST_COMPRESS`). Off by default.
    pub compress: bool,
    /// Enable opt-in HTTP/3 (QUIC) over UDP alongside TCP TLS (`--http3` /
    /// `LEAN_HOST_HTTP3`). Requires TLS to be configured. Off by default.
    pub http3: bool,
    /// Optional external UDP port advertised in TCP HTTPS `Alt-Svc` headers
    /// when `--http3` is enabled (`--http3-alt-svc-port` /
    /// `LEAN_HOST_HTTP3_ALT_SVC_PORT`). Defaults to the bound `--addr` port;
    /// set this when a Kubernetes Service or load balancer maps external UDP
    /// (e.g. 443) to a different pod port (e.g. 8080).
    pub http3_alt_svc_port: Option<u16>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            addr: "127.0.0.1:8080"
                .parse()
                .expect("hardcoded default SocketAddr is valid"),
            admin_addr: None,
            log_format: k8s::LogFormat::Off,
            threads: 4,
            instances_per_thread: 64,
            max_reuse: 20_000,
            max_memory: 256 << 20,
            max_body: 16 << 20,
            timeout: Duration::from_secs(30),
            read_timeout: Duration::from_secs(10),
            idle_timeout: Some(Duration::from_secs(60)),
            shutdown_timeout: Duration::from_secs(15),
            pooling: true,
            epoch: true,
            epoch_paths: Vec::new(),
            static_mode: false,
            assets: Vec::new(),
            assets_cache_control: None,
            module: None,
            tenants: Vec::new(),
            target: None,
            precompile_out: None,
            tls_cert: None,
            tls_key: None,
            tls_reload_interval: None,
            env: Vec::new(),
            compress: false,
            http3: false,
            http3_alt_svc_port: None,
        }
    }
}

impl Options {
    /// Parses configuration from `LEAN_HOST_*` environment variables overlaid
    /// with process CLI arguments.
    ///
    /// # Errors
    ///
    /// Returns an error if any flag or environment variable is malformed or
    /// mutually exclusive.
    pub fn parse() -> Result<Self> {
        let mut options = Self::default();
        let lookup = |key: &str| std::env::var(key).ok();
        options.apply_env_lookup(lookup)?;
        options.apply_args(std::env::args().skip(1).collect(), lookup)?;
        Ok(options)
    }

    /// Parses configuration from explicit CLI arguments (without reading
    /// environment variables).
    ///
    /// # Errors
    ///
    /// Returns an error if any argument is malformed or mutually exclusive.
    pub fn parse_from(args: Vec<String>) -> Result<Self> {
        let mut options = Self::default();
        let lookup = |key: &str| std::env::var(key).ok();
        options.apply_args(args, lookup)?;
        Ok(options)
    }

    /// Parses configuration from explicit `KEY=VALUE` environment entries
    /// overlaid with CLI arguments (without mutating or reading process env),
    /// for embedding inside containerd shims (`containerd-shim-wasm`).
    ///
    /// # Errors
    ///
    /// Returns an error if any environment variable or argument is malformed
    /// or mutually exclusive.
    pub fn parse_from_env_and_args(
        envs: &[String],
        args: Vec<String>,
    ) -> Result<Self> {
        let mut options = Self::default();
        let lookup = |key: &str| {
            envs.iter()
                .rev()
                .find_map(|entry| entry.strip_prefix(key)?.strip_prefix('='))
                .map(str::to_owned)
        };
        options.apply_env_lookup(lookup)?;
        options.apply_args(args, lookup)?;
        Ok(options)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "flat table of LEAN_HOST_* environment variables reads best in one place"
    )]
    fn apply_env_lookup(
        &mut self,
        get: impl Fn(&str) -> Option<String>,
    ) -> Result<()> {
        if let Some(val) = get("LEAN_HOST_ADDR") {
            self.addr = val.parse().context("LEAN_HOST_ADDR")?;
        }
        if let Some(val) = get("LEAN_HOST_ADMIN_ADDR")
            && !val.is_empty()
        {
            self.admin_addr =
                Some(val.parse().context("LEAN_HOST_ADMIN_ADDR")?);
        }
        if let Some(val) = get("LEAN_HOST_LOG_FORMAT")
            && !val.is_empty()
        {
            self.log_format =
                parse_log_format(&val).context("LEAN_HOST_LOG_FORMAT")?;
        }
        if let Some(val) = get("LEAN_HOST_THREADS") {
            self.threads = parse_threads(&val).context("LEAN_HOST_THREADS")?;
        }
        if let Some(val) = get("LEAN_HOST_INSTANCES_PER_THREAD") {
            self.instances_per_thread =
                val.parse().context("LEAN_HOST_INSTANCES_PER_THREAD")?;
        }
        if let Some(val) = get("LEAN_HOST_MAX_REUSE") {
            self.max_reuse = val.parse().context("LEAN_HOST_MAX_REUSE")?;
        }
        if let Some(val) = get("LEAN_HOST_MAX_MEMORY_MIB") {
            self.max_memory =
                val.parse::<usize>().context("LEAN_HOST_MAX_MEMORY_MIB")? << 20;
        }
        if let Some(val) = get("LEAN_HOST_MAX_BODY_MIB") {
            self.max_body =
                val.parse::<usize>().context("LEAN_HOST_MAX_BODY_MIB")? << 20;
        }
        if let Some(val) = get("LEAN_HOST_TIMEOUT_MS") {
            self.timeout = Duration::from_millis(
                val.parse().context("LEAN_HOST_TIMEOUT_MS")?,
            );
        }
        if let Some(val) = get("LEAN_HOST_READ_TIMEOUT_MS") {
            self.read_timeout = Duration::from_millis(
                val.parse().context("LEAN_HOST_READ_TIMEOUT_MS")?,
            );
        }
        if let Some(val) = get("LEAN_HOST_IDLE_TIMEOUT_MS") {
            let ms: u64 = val.parse().context("LEAN_HOST_IDLE_TIMEOUT_MS")?;
            self.idle_timeout = (ms > 0).then(|| Duration::from_millis(ms));
        }
        if let Some(val) = get("LEAN_HOST_SHUTDOWN_TIMEOUT_MS") {
            self.shutdown_timeout = Duration::from_millis(
                val.parse().context("LEAN_HOST_SHUTDOWN_TIMEOUT_MS")?,
            );
        }
        if let Some(val) = get("LEAN_HOST_ASSETS") {
            for item in val.split(',').filter(|s| !s.is_empty()) {
                self.assets.push(item.to_owned());
            }
        }
        if let Some(val) = get("LEAN_HOST_ASSETS_CACHE_CONTROL")
            && !val.is_empty()
        {
            self.assets_cache_control = Some(val);
        }
        if let Some(val) = get("LEAN_HOST_MODULE")
            && !val.is_empty()
        {
            self.module = Some(val);
        }
        if let Some(val) = get("LEAN_HOST_TENANTS") {
            for item in val.split(';').map(str::trim).filter(|s| !s.is_empty())
            {
                self.tenants.push(
                    tenant::parse_tenant_spec(item)
                        .context("LEAN_HOST_TENANTS")?,
                );
            }
        }
        if let Some(val) = get("LEAN_HOST_TARGET")
            && !val.is_empty()
        {
            self.target = Some(val);
        }
        if let Some(val) = get("LEAN_HOST_TLS_CERT")
            && !val.is_empty()
        {
            self.tls_cert = Some(std::path::PathBuf::from(val));
        }
        if let Some(val) = get("LEAN_HOST_TLS_KEY")
            && !val.is_empty()
        {
            self.tls_key = Some(std::path::PathBuf::from(val));
        }
        if let Some(val) = get("LEAN_HOST_TLS_RELOAD_SECS")
            && !val.is_empty()
        {
            let secs: u64 = val.parse().context("LEAN_HOST_TLS_RELOAD_SECS")?;
            self.tls_reload_interval =
                (secs > 0).then(|| Duration::from_secs(secs));
        }
        if let Some(val) = get("LEAN_HOST_ENV") {
            for item in val
                .lines()
                .flat_map(|line| line.split(';'))
                .filter(|s| !s.trim().is_empty())
            {
                let item = item.trim_start();
                let (k, v) = parse_env_pair(item).context("LEAN_HOST_ENV")?;
                upsert_env(&mut self.env, k, v);
            }
        }
        if let Some(val) = get("LEAN_HOST_ENV_PASS") {
            for key in val.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                pass_env_key(&mut self.env, key, &get)
                    .context("LEAN_HOST_ENV_PASS")?;
            }
        }
        if let Some(val) = get("LEAN_HOST_COMPRESS")
            && !val.is_empty()
        {
            self.compress = parse_bool(&val).context("LEAN_HOST_COMPRESS")?;
        }
        if let Some(val) = get("LEAN_HOST_HTTP3")
            && !val.is_empty()
        {
            self.http3 = parse_bool(&val).context("LEAN_HOST_HTTP3")?;
        }
        if let Some(val) = get("LEAN_HOST_HTTP3_ALT_SVC_PORT")
            && !val.is_empty()
        {
            let port: u16 = val
                .parse()
                .context("LEAN_HOST_HTTP3_ALT_SVC_PORT must be 1..=65535")?;
            if port == 0 {
                bail!("LEAN_HOST_HTTP3_ALT_SVC_PORT must be 1..=65535");
            }
            self.http3_alt_svc_port = Some(port);
        }
        Ok(())
    }

    #[expect(
        clippy::too_many_lines,
        reason = "flat table of CLI flags reads best in one place"
    )]
    fn apply_args(
        &mut self,
        args: Vec<String>,
        get_env: impl Fn(&str) -> Option<String>,
    ) -> Result<()> {
        let mut args = args.into_iter();
        let mut module_from_arg = false;
        while let Some(arg) = args.next() {
            let mut value =
                || args.next().with_context(|| format!("{arg} needs a value"));
            match arg.as_str() {
                "--addr" => self.addr = value()?.parse()?,
                "--admin-addr" => self.admin_addr = Some(value()?.parse()?),
                "--log-format" => {
                    self.log_format = parse_log_format(&value()?)?;
                }
                "--threads" => self.threads = parse_threads(&value()?)?,
                "--instances-per-thread" => {
                    self.instances_per_thread = value()?.parse()?;
                }
                "--max-instance-reuse-count" => {
                    self.max_reuse = value()?.parse()?;
                }
                "--max-memory-mib" => {
                    self.max_memory = value()?.parse::<usize>()? << 20;
                }
                "--max-body-mib" => {
                    self.max_body = value()?.parse::<usize>()? << 20;
                }
                "--timeout-ms" => {
                    self.timeout = Duration::from_millis(value()?.parse()?);
                }
                "--read-timeout-ms" => {
                    self.read_timeout =
                        Duration::from_millis(value()?.parse()?);
                }
                "--idle-timeout-ms" => {
                    let ms: u64 = value()?.parse()?;
                    self.idle_timeout =
                        (ms > 0).then(|| Duration::from_millis(ms));
                }
                "--shutdown-timeout-ms" => {
                    self.shutdown_timeout =
                        Duration::from_millis(value()?.parse()?);
                }
                "--no-pooling" => self.pooling = false,
                "--no-epoch" => self.epoch = false,
                "--epoch-path" => {
                    let path = value()?;
                    if !path.starts_with('/') {
                        bail!("--epoch-path {path}: must start with /");
                    }
                    self.epoch_paths.push(path.trim_end_matches('/').into());
                }
                "--static" => self.static_mode = true,
                "--assets" => self.assets.push(value()?),
                "--assets-cache-control" => {
                    self.assets_cache_control = Some(value()?);
                }
                "--target" => {
                    self.target = Some(value()?);
                }
                "--precompile" => {
                    self.precompile_out = Some(value()?);
                }
                "--tenant" => {
                    self.tenants.push(tenant::parse_tenant_spec(&value()?)?);
                }
                "--tls-cert" => {
                    self.tls_cert = Some(std::path::PathBuf::from(value()?));
                }
                "--tls-key" => {
                    self.tls_key = Some(std::path::PathBuf::from(value()?));
                }
                "--tls-reload-secs" => {
                    let secs: u64 = value()?.parse()?;
                    self.tls_reload_interval =
                        (secs > 0).then(|| Duration::from_secs(secs));
                }
                "--env" => {
                    let (k, v) = parse_env_pair(&value()?)?;
                    upsert_env(&mut self.env, k, v);
                }
                "--env-pass" => {
                    let key = value()?;
                    pass_env_key(&mut self.env, key.trim(), &get_env)?;
                }
                "--compress" => self.compress = true,
                "--http3" => self.http3 = true,
                "--http3-alt-svc-port" => {
                    let raw = value()?;
                    let port: u16 = raw
                        .parse()
                        .context("--http3-alt-svc-port must be 1..=65535")?;
                    if port == 0 {
                        bail!("--http3-alt-svc-port must be 1..=65535");
                    }
                    self.http3_alt_svc_port = Some(port);
                }
                path if !module_from_arg && !path.starts_with("--") => {
                    self.module = Some(path.to_owned());
                    module_from_arg = true;
                }
                other => bail!("unexpected argument {other}"),
            }
        }
        self.validate()
    }

    fn validate(&self) -> Result<()> {
        if self.threads == 0 {
            bail!("--threads must be at least 1");
        }
        if !self.epoch && !self.epoch_paths.is_empty() {
            bail!("--no-epoch and --epoch-path exclude each other");
        }
        if self.precompile_out.is_some() && !self.epoch_paths.is_empty() {
            bail!("--precompile cannot be combined with --epoch-path");
        }
        if !self.tenants.is_empty() {
            if self.precompile_out.is_some() {
                bail!("--precompile cannot be combined with --tenant");
            }
            if self.static_mode {
                bail!("--static cannot be combined with --tenant");
            }
            if self.module.is_some() {
                bail!(
                    "single-tenant module path cannot be combined with --tenant"
                );
            }
            let mut seen = HashSet::new();
            for cfg in &self.tenants {
                if !seen.insert(cfg.host.as_str()) {
                    bail!("duplicate tenant host {:?}", cfg.host);
                }
            }
        }
        if self.tls_cert.is_some() != self.tls_key.is_some() {
            bail!(
                "--tls-cert and --tls-key (or LEAN_HOST_TLS_CERT and LEAN_HOST_TLS_KEY) must be set together"
            );
        }
        Ok(())
    }

    /// Whether requests for `target` run on the engine with epoch
    /// interruption.
    fn epoch_for(&self, target: &[u8]) -> bool {
        if self.epoch_paths.is_empty() {
            return self.epoch;
        }
        let end = target
            .iter()
            .position(|b| *b == b'?')
            .unwrap_or(target.len());
        let path = &target[..end];
        self.epoch_paths.iter().any(|prefix| {
            let prefix = prefix.as_bytes();
            path.starts_with(prefix)
                && matches!(path.get(prefix.len()), None | Some(b'/'))
        })
    }
}

fn parse_log_format(raw: &str) -> Result<k8s::LogFormat> {
    if raw.eq_ignore_ascii_case("off") || raw.eq_ignore_ascii_case("none") {
        return Ok(k8s::LogFormat::Off);
    }
    if raw.eq_ignore_ascii_case("json") {
        return Ok(k8s::LogFormat::Json);
    }
    bail!("unsupported log format {raw:?}; expected \"off\" or \"json\"")
}

fn parse_bool(raw: &str) -> Result<bool> {
    if raw.eq_ignore_ascii_case("1")
        || raw.eq_ignore_ascii_case("true")
        || raw.eq_ignore_ascii_case("on")
        || raw.eq_ignore_ascii_case("yes")
    {
        return Ok(true);
    }
    if raw.eq_ignore_ascii_case("0")
        || raw.eq_ignore_ascii_case("false")
        || raw.eq_ignore_ascii_case("off")
        || raw.eq_ignore_ascii_case("no")
    {
        return Ok(false);
    }
    bail!("invalid boolean value {raw:?}; expected true/false or 1/0")
}

fn parse_threads(raw: &str) -> Result<usize> {
    if raw.eq_ignore_ascii_case("auto") {
        return Ok(k8s::detect_threads());
    }
    let parsed: usize = raw.parse()?;
    if parsed == 0 {
        bail!("threads must be at least 1");
    }
    Ok(parsed)
}

fn parse_env_pair(raw: &str) -> Result<(String, String)> {
    let (key, val) = raw.split_once('=').with_context(|| {
        format!("invalid env entry {raw:?}; expected KEY=VALUE")
    })?;
    if key.is_empty() || key.contains('\0') {
        bail!("invalid env key in {raw:?}");
    }
    Ok((key.to_owned(), val.to_owned()))
}

fn upsert_env(env: &mut Vec<(String, String)>, key: String, val: String) {
    if let Some((_, existing)) = env.iter_mut().find(|(k, _)| *k == key) {
        *existing = val;
    } else {
        env.push((key, val));
    }
}

fn pass_env_key(
    env: &mut Vec<(String, String)>,
    key: &str,
    get: &impl Fn(&str) -> Option<String>,
) -> Result<()> {
    if key.is_empty() || key.contains('=') || key.contains('\0') {
        bail!("invalid env key {key:?}");
    }
    if key.starts_with("LEAN_HOST_") {
        bail!("refusing to forward host control variable {key:?} to guest");
    }
    if let Some(val) = get(key) {
        upsert_env(env, key.to_owned(), val);
    }
    Ok(())
}

fn merge_tenant_env(
    global: &[(String, String)],
    overrides: &[(String, String)],
) -> Arc<[(String, String)]> {
    if overrides.is_empty() {
        return Arc::from(global);
    }
    let mut merged = global.to_vec();
    for (k, v) in overrides {
        upsert_env(&mut merged, k.clone(), v.clone());
    }
    Arc::from(merged)
}

struct Guest {
    store: Store<Host>,
    handle: TypedFunc<(u32, u32), ()>,
    mailbox: Option<Mailbox>,
    uses: u64,
}

/// One compiled module and its idle instances.
struct Lane {
    engine: Engine,
    pre: Option<InstancePre<Host>>,
    epoch: bool,
    idle: RefCell<Vec<Guest>>,
}

type CompiledLane = (Engine, Option<InstancePre<Host>>, bool);

/// Compiled blueprint for one tenant, cloned cheaply into each worker thread.
#[derive(Clone)]
struct TenantBlueprint {
    lanes: Vec<CompiledLane>,
    assets: Assets,
    instances_per_thread: usize,
    max_memory: usize,
    env: Arc<[(String, String)]>,
}

impl TenantBlueprint {
    fn into_pool(self) -> TenantPool {
        let stream_limit = (self.instances_per_thread / 2).max(1);
        let lanes = self
            .lanes
            .into_iter()
            .map(|(engine, pre, epoch)| Lane {
                engine,
                pre,
                epoch,
                idle: RefCell::new(Vec::new()),
            })
            .collect();
        TenantPool {
            lanes,
            assets: self.assets,
            slots: Semaphore::new(self.instances_per_thread),
            stream_slots: Semaphore::new(stream_limit),
            max_memory: self.max_memory,
            env: self.env,
        }
    }
}

/// Isolated per-tenant runtime pool on one worker thread.
struct TenantPool {
    lanes: Vec<Lane>,
    assets: Assets,
    slots: Semaphore,
    stream_slots: Semaphore,
    max_memory: usize,
    env: Arc<[(String, String)]>,
}

impl TenantPool {
    fn lane(&self, options: &Options, target: &[u8]) -> &Lane {
        let wanted = options.epoch_for(target);
        self.lanes
            .iter()
            .find(|lane| lane.epoch == wanted)
            .unwrap_or(&self.lanes[0])
    }
}

/// Single-tenant fast path (zero `Host` lookup) or multi-tenant `Host` routing.
#[derive(Clone)]
enum RoutingBlueprint {
    Single(TenantBlueprint),
    Multi(HashMap<String, TenantBlueprint>),
}

impl RoutingBlueprint {
    fn into_routing(self) -> Routing {
        match self {
            Self::Single(bp) => Routing::Single(bp.into_pool()),
            Self::Multi(map) => Routing::Multi(
                map.into_iter()
                    .map(|(host, bp)| (host, bp.into_pool()))
                    .collect(),
            ),
        }
    }
}

enum Routing {
    Single(TenantPool),
    Multi(HashMap<String, TenantPool>),
}

/// One worker thread's guests: one lane, or with `--epoch-path` a lane
/// without epoch checks and one with them.
struct Pool {
    routing: Routing,
    options: Options,
    client: reqwest::Client,
    state: Arc<RuntimeState>,
    access_logger: Option<k8s::AccessLogger>,
    alt_svc: Option<Arc<str>>,
}

struct StreamContext {
    body: RequestBodyStream,
    notify: Arc<Notify>,
}

async fn await_guest_call<F, T>(
    mut call: std::pin::Pin<&mut F>,
    started: tokio::time::Instant,
    timeout: Duration,
    body_wait: Option<&BodyWaitTracker>,
) -> std::result::Result<T, ()>
where
    F: std::future::Future<Output = T>,
{
    let Some(tracker) = body_wait else {
        let remaining = timeout.saturating_sub(started.elapsed());
        return tokio::time::timeout(remaining, call).await.map_err(|_| ());
    };
    loop {
        let exec_elapsed = started.elapsed().saturating_sub(tracker.waited());
        let remaining = timeout.saturating_sub(exec_elapsed);
        if remaining.is_zero() {
            return Err(());
        }
        if let Ok(result) = tokio::time::timeout(remaining, call.as_mut()).await
        {
            return Ok(result);
        }
        if !tracker.is_waiting()
            && started.elapsed().saturating_sub(tracker.waited()) >= timeout
        {
            return Err(());
        }
    }
}

enum H2Reply {
    None,
    StreamTail(Vec<u8>),
    Buffered {
        status: u16,
        headers: Vec<u8>,
        declared_length: Option<u64>,
        body: Vec<u8>,
    },
}

impl Pool {
    fn resolve_tenant(
        &self,
        headers: &[u8],
    ) -> std::result::Result<&TenantPool, (u16, &'static str)> {
        match &self.routing {
            Routing::Single(tenant) => Ok(tenant),
            Routing::Multi(map) => match tenant::extract_host(headers) {
                Ok(host) => map
                    .get(&host)
                    .or_else(|| {
                        let alt = host
                            .strip_suffix('.')
                            .map_or_else(|| format!("{host}."), str::to_owned);
                        map.get(&alt)
                    })
                    .ok_or((404, "unknown tenant")),
                Err(tenant::HostError::Missing) => {
                    Err((400, "missing Host header"))
                }
                Err(tenant::HostError::Duplicate) => {
                    Err((400, "duplicate Host header"))
                }
                Err(tenant::HostError::Invalid) => {
                    Err((400, "invalid Host header"))
                }
            },
        }
    }

    async fn instantiate(
        &self,
        lane: &Lane,
        pre: &InstancePre<Host>,
        max_memory: usize,
        env: &Arc<[(String, String)]>,
    ) -> Result<Guest> {
        let limits = StoreLimitsBuilder::new().memory_size(max_memory).build();
        let mut store = Store::new(
            &lane.engine,
            Host::new(limits, self.client.clone(), Arc::clone(env)),
        );
        store.limiter(|host| &mut host.limits);
        #[cfg(feature = "count-calls")]
        store.call_hook(|mut cx, hook| {
            if matches!(hook, wasmtime::CallHook::CallingHost) {
                cx.data_mut().calls += 1;
            }
            Ok(())
        });
        if lane.epoch {
            store.epoch_deadline_trap();
            store.set_epoch_deadline(u64::MAX / 2);
        }
        let instance = pre.instantiate_async(&mut store).await?;
        let memory = instance
            .get_memory(&mut store, "memory")
            .context("memory export")?;
        let realloc = instance.get_typed_func(&mut store, "cabi_realloc")?;
        let handle = instance.get_typed_func(&mut store, HANDLE)?;
        let mailbox = Mailbox::find(&instance, &mut store, memory).await?;
        let host = store.data_mut();
        host.memory = Some(memory);
        host.realloc = Some(realloc);
        Ok(Guest {
            store,
            handle,
            mailbox,
            uses: 0,
        })
    }

    /// Runs one request and writes its response. Returns the writer when
    /// the connection can be kept open.
    async fn serve(
        &self,
        request: &Request<'_>,
        writer: ConnWriter,
        out: &mut Vec<u8>,
    ) -> Option<ConnWriter> {
        self.serve_with_body(request, None, writer, out).await
    }

    fn finish_observation(
        &self,
        request: &Request<'_>,
        status: u16,
        obs_start: Option<std::time::Instant>,
    ) {
        let Some(started) = obs_start else {
            return;
        };
        let elapsed = started.elapsed();
        self.state.record_status(status);
        self.state.record_duration(elapsed);
        if let Some(logger) = &self.access_logger {
            let traceparent = k8s::extract_traceparent(request.headers);
            let line = k8s::format_json_access_log(
                request.method,
                request.target,
                status,
                elapsed,
                traceparent,
            );
            logger.try_log(line);
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one request's lifecycle: checkout, call, timeout, recycle"
    )]
    async fn serve_with_body(
        &self,
        request: &Request<'_>,
        stream: Option<StreamContext>,
        mut writer: ConnWriter,
        out: &mut Vec<u8>,
    ) -> Option<ConnWriter> {
        let obs_start = (self.state.tracks_metrics()
            || self.options.log_format != k8s::LogFormat::Off)
            .then(std::time::Instant::now);
        self.state.record_request_protocol(writer.protocol());
        out.clear();
        let tenant = match self.resolve_tenant(request.headers) {
            Ok(tenant) => tenant,
            Err((status, msg)) => {
                self.finish_observation(request, status, obs_start);
                if request.method == b"HEAD" {
                    use std::io::Write;
                    out.clear();
                    let _ = write!(
                        out,
                        "HTTP/1.1 {status} {}\r\ncontent-type: text/plain; charset=utf-8\r\ncontent-length: {}\r\n\r\n",
                        imports::reason(status),
                        msg.len()
                    );
                    writer.write_all(out).await.ok()?;
                    return (stream.is_none() && status != 400)
                        .then_some(writer);
                }
                let next = simple(writer, out, status, msg).await;
                return (stream.is_none() && status != 400)
                    .then_some(next)
                    .flatten();
            }
        };
        if !tenant.assets.is_empty()
            && tenant.assets.respond(
                request.method,
                request.target,
                request.headers,
                out,
            )
        {
            let status = parse_reply_status(out).unwrap_or(200);
            self.finish_observation(request, status, obs_start);
            if let Some(alt_svc) = self.alt_svc.as_deref()
                && matches!(writer, ConnWriter::Tls(_) | ConnWriter::H2(_))
            {
                maybe_insert_alt_svc_http1(out, alt_svc);
            }
            writer.write_all(out).await.ok()?;
            return stream.is_none().then_some(writer);
        }
        let lane = tenant.lane(&self.options, request.target);
        let Some(pre) = &lane.pre else {
            out.extend_from_slice(
                b"HTTP/1.1 200 OK\r\ncontent-type: text/plain; charset=utf-8\r\ncontent-length: 13\r\n\r\n",
            );
            if request.method != b"HEAD" {
                out.extend_from_slice(b"Hello, World!");
            }
            self.finish_observation(request, 200, obs_start);
            if let Some(alt_svc) = self.alt_svc.as_deref()
                && matches!(writer, ConnWriter::Tls(_) | ConnWriter::H2(_))
            {
                maybe_insert_alt_svc_http1(out, alt_svc);
            }
            writer.write_all(out).await.ok()?;
            return stream.is_none().then_some(writer);
        };
        let _slot = tenant.slots.acquire().await.ok()?;
        let idle = lane.idle.borrow_mut().pop();
        let mut guest = match idle {
            Some(guest) => guest,
            None => {
                match self
                    .instantiate(lane, pre, tenant.max_memory, &tenant.env)
                    .await
                {
                    Ok(guest) => guest,
                    Err(error) => {
                        eprintln!("instantiation failed: {error:?}");
                        self.finish_observation(request, 503, obs_start);
                        let next =
                            simple(writer, out, 503, "instance unavailable")
                                .await;
                        return stream.is_none().then_some(next).flatten();
                    }
                }
            }
        };
        let is_streaming_req = stream.is_some();
        let started = tokio::time::Instant::now();
        let body_wait = is_streaming_req.then(|| {
            Arc::new(BodyWaitTracker::new(
                started,
                self.options.timeout,
                lane.epoch.then_some(EPOCH_TICK),
            ))
        });
        let host = guest.store.data_mut();
        host.method.clear();
        host.method.extend_from_slice(request.method);
        host.body_read = false;
        let prev_notify = if let Some(ctx) = stream {
            host.body_stream = Some(ctx.body);
            host.body_wait.clone_from(&body_wait);
            Some(std::mem::replace(&mut host.notify, ctx.notify))
        } else {
            host.body_stream = None;
            host.body_wait = None;
            None
        };
        host.responded = false;
        host.status = 500;
        host.streaming = false;
        host.response_headers.clear();
        host.declared_length = None;
        host.response_body.clear();
        host.alt_svc = matches!(writer, ConnWriter::Tls(_) | ConnWriter::H2(_))
            .then(|| self.alt_svc.clone())
            .flatten();
        host.writer = Some(writer);
        host.target_at = None;
        #[cfg(feature = "count-calls")]
        {
            host.calls = 0;
        }
        let inline_body = (!is_streaming_req).then_some(request.body);
        let placed = guest
            .mailbox
            .map(|mailbox| {
                let Some(memory) = guest.store.data().memory else {
                    return mailbox::Placed::default();
                };
                mailbox.put_request(
                    memory.data_mut(&mut guest.store),
                    request.method,
                    request.target,
                    request.headers,
                    inline_body,
                )
            })
            .unwrap_or_default();
        if !placed.direct
            || !placed.headers
            || (!placed.body && !is_streaming_req)
        {
            let host = guest.store.data_mut();
            if !placed.direct {
                host.target.clear();
                host.target.extend_from_slice(request.target);
            }
            if !placed.headers {
                host.headers.clear();
                host.headers.extend_from_slice(request.headers);
            }
            if !placed.body && !is_streaming_req {
                host.body.clear();
                host.body.extend_from_slice(request.body);
            }
        }
        if !placed.direct
            && let Err(error) = preload_target(&mut guest.store).await
        {
            eprintln!("guest trapped: {error:?}");
            self.state.record_5xx();
            let writer = guest.store.data_mut().writer.take()?;
            let next = simple(writer, out, 500, "guest trapped").await;
            return (!is_streaming_req).then_some(next).flatten();
        }
        let ticks = u64::try_from(
            self.options.timeout.as_millis() / EPOCH_TICK.as_millis(),
        )
        .unwrap_or(u64::MAX)
        .max(1);
        if lane.epoch {
            guest.store.set_epoch_deadline(ticks);
        }
        let outcome = {
            let mut call = std::pin::pin!(guest.handle.call_async(
                &mut guest.store,
                (INCOMING_REQUEST, RESPONSE_OUTPARAM),
            ));
            let mut cx =
                std::task::Context::from_waker(std::task::Waker::noop());
            match std::future::Future::poll(call.as_mut(), &mut cx) {
                std::task::Poll::Ready(result) => Ok(result),
                std::task::Poll::Pending => {
                    await_guest_call(
                        call,
                        started,
                        self.options.timeout,
                        body_wait.as_deref(),
                    )
                    .await
                }
            }
        };
        if lane.epoch {
            guest.store.set_epoch_deadline(u64::MAX / 2);
        }
        let mut direct_reply = false;
        let outcome = match (outcome, guest.mailbox) {
            (Ok(Ok(())), Some(mailbox)) => {
                match write_reply(
                    &mut guest.store,
                    mailbox,
                    request.method,
                    out,
                ) {
                    Ok(written) => {
                        direct_reply = written;
                        Ok(Ok(()))
                    }
                    Err(error) => Ok(Err(error)),
                }
            }
            (outcome, _) => outcome,
        };
        let host = guest.store.data_mut();
        let stream_err =
            host.body_stream.as_ref().and_then(RequestBodyStream::error);
        let body_eof = host
            .body_stream
            .as_mut()
            .is_none_or(RequestBodyStream::is_eof);
        host.body_stream = None;
        host.body_wait = None;
        if let Some(prev) = prev_notify {
            host.notify = prev;
        }
        #[cfg(feature = "count-calls")]
        eprintln!(
            "host-calls {} {} {}",
            String::from_utf8_lossy(&host.method),
            String::from_utf8_lossy(request.target),
            host.calls
        );
        let mut writer = host.writer.take()?;
        let failure = match outcome {
            Ok(Ok(())) if direct_reply || host.responded => None,
            Ok(Ok(())) => Some((500, "guest returned no response")),
            // The epoch deadline is the same `timeout`, spent on the CPU.
            Ok(Err(error))
                if error.downcast_ref::<wasmtime::Trap>()
                    == Some(&wasmtime::Trap::Interrupt) =>
            {
                Some((504, "request timed out"))
            }
            Ok(Err(error)) => {
                eprintln!("guest trapped: {error:?}");
                Some((500, "guest trapped"))
            }
            Err(()) => Some((504, "request timed out")),
        };
        let effective_status = if direct_reply {
            parse_reply_status(out).unwrap_or(host.status)
        } else {
            host.status
        };
        if let Some(err) = stream_err
            && !host.streaming
            && (failure.is_some()
                || matches!(effective_status, 400 | 500..=599))
        {
            let status = match err {
                StreamBodyError::TooLarge => 413,
                StreamBodyError::TimedOut => 408,
                StreamBodyError::BadFraming | StreamBodyError::Disconnected => {
                    400
                }
            };
            if failure.is_none() {
                guest.uses += 1;
                if guest.uses < self.options.max_reuse {
                    guest.store.data_mut().table.clear();
                    lane.idle.borrow_mut().push(guest);
                }
            }
            self.finish_observation(request, status, obs_start);
            close_after_simple(
                writer,
                out,
                status,
                imports::reason(status),
                self.options.read_timeout,
            )
            .await;
            return None;
        }
        if let Some((status, message)) = failure {
            self.finish_observation(request, status, obs_start);
            // The instance may be mid-call or corrupt: never reuse it.
            let streaming = host.streaming;
            drop(guest);
            if streaming {
                writer.framed_reset(::h2::Reason::INTERNAL_ERROR);
                return None;
            }
            return simple(writer, out, status, message).await;
        }
        self.finish_observation(request, effective_status, obs_start);
        if self.options.compress {
            let compressed_enc = if direct_reply {
                compress::maybe_compress_http1_buffer(
                    request.method,
                    request.headers,
                    out,
                )
            } else if !host.streaming {
                compress::maybe_compress_parts(
                    request.method,
                    request.headers,
                    host.status,
                    &mut host.response_headers,
                    &mut host.response_body,
                )
            } else {
                None
            };
            if let Some(enc) = compressed_enc {
                self.state.record_compression(enc);
            }
        }
        if let Some(alt_svc) = self.alt_svc.as_deref()
            && matches!(writer, ConnWriter::Tls(_) | ConnWriter::H2(_))
        {
            if direct_reply {
                maybe_insert_alt_svc_http1(out, alt_svc);
            } else if !host.streaming {
                maybe_append_alt_svc_headers(
                    &mut host.response_headers,
                    alt_svc,
                );
            }
        }
        let h2_reply = if !direct_reply && writer.is_framed() {
            if host.streaming {
                H2Reply::StreamTail(std::mem::take(&mut host.response_body))
            } else {
                H2Reply::Buffered {
                    status: host.status,
                    headers: std::mem::take(&mut host.response_headers),
                    declared_length: host.declared_length,
                    body: std::mem::take(&mut host.response_body),
                }
            }
        } else {
            if !direct_reply {
                if host.streaming {
                    // A `HEAD` head was sent without `transfer-encoding`.
                    if host.method != b"HEAD" {
                        write_chunk(out, &host.response_body);
                        out.extend_from_slice(b"0\r\n\r\n");
                    }
                } else {
                    if !body_eof {
                        host.response_headers
                            .extend_from_slice(b"connection: close\r\n");
                    }
                    host.write_head(out, Framing::Length);
                    out.extend_from_slice(&host.response_body);
                }
            }
            H2Reply::None
        };
        guest.uses += 1;
        if guest.uses < self.options.max_reuse {
            guest.store.data_mut().table.clear();
            lane.idle.borrow_mut().push(guest);
        }
        match h2_reply {
            H2Reply::None => {
                writer.write_all(out).await.ok()?;
            }
            H2Reply::StreamTail(tail) => {
                writer
                    .framed_send_chunk(&tail, h2::StreamEnd::Final)
                    .await
                    .ok()?;
            }
            H2Reply::Buffered {
                status,
                headers,
                declared_length,
                body,
            } => {
                writer
                    .framed_send_buffered(
                        status,
                        &headers,
                        declared_length,
                        bytes::Bytes::from(body),
                    )
                    .await
                    .ok()?;
            }
        }
        if !body_eof {
            writer.shutdown(self.options.read_timeout).await;
            return None;
        }
        Some(writer)
    }
}

async fn close_after_simple(
    writer: ConnWriter,
    out: &mut Vec<u8>,
    status: u16,
    message: &str,
    timeout: Duration,
) {
    if let Some(mut writer) = simple(writer, out, status, message).await {
        writer.shutdown(timeout).await;
    }
}

async fn simple(
    mut writer: ConnWriter,
    out: &mut Vec<u8>,
    status: u16,
    message: &str,
) -> Option<ConnWriter> {
    use std::io::Write;
    out.clear();
    let _ = write!(
        out,
        "HTTP/1.1 {status} {}\r\ncontent-type: text/plain; charset=utf-8\r\ncontent-length: {}\r\n\r\n{message}",
        imports::reason(status),
        message.len()
    );
    writer.write_all(out).await.ok()?;
    if status < 500 || status == 503 || status == 504 {
        Some(writer)
    } else {
        writer.shutdown(Duration::from_secs(2)).await;
        None
    }
}

struct Request<'a> {
    method: &'a [u8],
    target: &'a [u8],
    headers: &'a [u8],
    body: &'a [u8],
}

struct StreamHead<'a> {
    method: &'a [u8],
    target: &'a [u8],
    headers: &'a [u8],
    head_len: usize,
    mode: StreamBodyMode,
    expect_continue: bool,
}

enum Parsed<'a> {
    Incomplete,
    Invalid(u16),
    Ready(Request<'a>, usize),
    Stream(StreamHead<'a>),
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

#[derive(Default)]
struct FramingHeaders {
    body_len: Option<usize>,
    has_chunked: bool,
    expect_continue: bool,
}

#[inline]
fn parse_framing_headers(
    headers: &[u8],
) -> std::result::Result<FramingHeaders, u16> {
    let mut framing = FramingHeaders::default();
    let mut has_te = false;
    for line in headers.split(|byte| *byte == b'\n') {
        let Some(&first) = line.first() else {
            continue;
        };
        if !matches!(first | 0x20, b'c' | b't' | b'e') {
            continue;
        }
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let Some(colon) = line.iter().position(|byte| *byte == b':') else {
            continue;
        };
        let name = &line[..colon];
        if name.eq_ignore_ascii_case(b"content-length") {
            let Ok(value) = std::str::from_utf8(&line[colon + 1..]) else {
                return Err(400);
            };
            // Two different lengths could be read two ways; refuse them.
            match value.trim().parse::<usize>() {
                Ok(len) if framing.body_len.is_none_or(|seen| seen == len) => {
                    framing.body_len = Some(len);
                }
                _ => return Err(400),
            }
        } else if name.eq_ignore_ascii_case(b"transfer-encoding") {
            has_te = true;
            let Ok(value) = std::str::from_utf8(&line[colon + 1..]) else {
                return Err(400);
            };
            let tokens: Vec<&str> = value
                .split(',')
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .collect();
            if tokens.len() == 1
                && tokens[0].eq_ignore_ascii_case("chunked")
                && !framing.has_chunked
            {
                framing.has_chunked = true;
            } else {
                return Err(501);
            }
        } else if name.eq_ignore_ascii_case(b"expect") {
            let Ok(value) = std::str::from_utf8(&line[colon + 1..]) else {
                return Err(417);
            };
            if value.trim().eq_ignore_ascii_case("100-continue") {
                framing.expect_continue = true;
            } else {
                return Err(417);
            }
        }
    }
    if has_te && framing.body_len.is_some() {
        return Err(400);
    }
    Ok(framing)
}

fn parse(buf: &[u8], max_body: usize) -> Parsed<'_> {
    let Some(end) = find(buf, b"\r\n\r\n") else {
        return if buf.len() > MAX_HEAD {
            Parsed::Invalid(431)
        } else {
            Parsed::Incomplete
        };
    };
    let head = &buf[..end + 2];
    let Some(line_end) = find(head, b"\r\n") else {
        return Parsed::Invalid(400);
    };
    let mut parts = head[..line_end].splitn(3, |byte| *byte == b' ');
    let (Some(method), Some(target), Some(_version)) =
        (parts.next(), parts.next(), parts.next())
    else {
        return Parsed::Invalid(400);
    };
    let headers = &head[line_end + 2..];
    let framing = match parse_framing_headers(headers) {
        Ok(framing) => framing,
        Err(status) => return Parsed::Invalid(status),
    };
    if framing.has_chunked {
        return Parsed::Stream(StreamHead {
            method,
            target,
            headers,
            head_len: end + 4,
            mode: StreamBodyMode::Chunked,
            expect_continue: framing.expect_continue,
        });
    }
    let body_len = framing.body_len.unwrap_or(0);
    if body_len > max_body {
        return Parsed::Invalid(413);
    }
    if body_len > STREAM_BODY_THRESHOLD
        || (framing.expect_continue && body_len > 0)
    {
        return Parsed::Stream(StreamHead {
            method,
            target,
            headers,
            head_len: end + 4,
            mode: StreamBodyMode::Fixed(body_len),
            expect_continue: framing.expect_continue,
        });
    }
    let total = end + 4 + body_len;
    if buf.len() < total {
        return Parsed::Incomplete;
    }
    let request = Request {
        method,
        target,
        headers,
        body: &buf[end + 4..total],
    };
    Parsed::Ready(request, total)
}

/// One timer per connection, moved only when it is off by more than a
/// tenth of the limit (at most 1 s): a fresh timer per read costs about 3%
/// of single-thread throughput.
struct Deadline {
    sleep: std::pin::Pin<Box<tokio::time::Sleep>>,
    at: tokio::time::Instant,
}

impl Deadline {
    fn new() -> Self {
        let at = tokio::time::Instant::now() + Duration::from_hours(24);
        Self {
            sleep: Box::pin(tokio::time::sleep_until(at)),
            at,
        }
    }

    /// About `limit` from now, give or take the slack.
    fn arm(&mut self, limit: Duration) {
        let now = tokio::time::Instant::now();
        let slack = (limit / 10).min(Duration::from_secs(1));
        let left = self.at.saturating_duration_since(now);
        if left > limit || left + slack < limit {
            self.reset(now + limit);
        }
    }

    /// Exactly `limit` from now.
    fn set(&mut self, limit: Duration) {
        self.reset(tokio::time::Instant::now() + limit);
    }

    fn reset(&mut self, at: tokio::time::Instant) {
        self.at = at;
        self.sleep.as_mut().reset(at);
    }
}

async fn read_next_bytes<R: AsyncRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    deadline: &mut Deadline,
    started: &mut bool,
    pool: &Pool,
) -> Option<std::io::Result<usize>> {
    let armed = if buf.is_empty() {
        *started = false;
        pool.options
            .idle_timeout
            .map(|limit| deadline.arm(limit))
            .is_some()
    } else {
        if !*started {
            *started = true;
            deadline.set(pool.options.read_timeout);
        }
        true
    };
    if buf.is_empty() {
        if armed {
            tokio::select! {
                biased;
                read = reader.read_buf(buf) => Some(read),
                () = &mut deadline.sleep => None,
                () = pool.state.notified_shutdown() => None,
            }
        } else {
            tokio::select! {
                biased;
                read = reader.read_buf(buf) => Some(read),
                () = pool.state.notified_shutdown() => None,
            }
        }
    } else {
        tokio::select! {
            biased;
            read = reader.read_buf(buf) => Some(read),
            () = &mut deadline.sleep => None,
        }
    }
}

fn parse_reply_status(out: &[u8]) -> Option<u16> {
    let rest = out.strip_prefix(b"HTTP/1.1 ")?;
    let digits = rest.get(..3)?;
    std::str::from_utf8(digits).ok()?.parse::<u16>().ok()
}

struct OwnedStreamRequest {
    method: Vec<u8>,
    target: Vec<u8>,
    headers: Vec<u8>,
    initial: Vec<u8>,
    mode: StreamBodyMode,
    expect_continue: bool,
    read_deadline: tokio::time::Instant,
}

impl OwnedStreamRequest {
    fn from_head(
        head: &StreamHead<'_>,
        initial: &[u8],
        read_deadline: tokio::time::Instant,
    ) -> Self {
        Self {
            method: head.method.to_vec(),
            target: head.target.to_vec(),
            headers: head.headers.to_vec(),
            initial: initial.to_vec(),
            mode: head.mode,
            expect_continue: head.expect_continue,
            read_deadline,
        }
    }
}

async fn serve_streaming_request<R: AsyncRead + Unpin + 'static>(
    pool: &Pool,
    reader: R,
    mut writer: ConnWriter,
    req: OwnedStreamRequest,
    out: &mut Vec<u8>,
) -> Option<(R, ConnWriter, Vec<u8>)> {
    let tenant = match pool.resolve_tenant(&req.headers) {
        Ok(tenant) => tenant,
        Err((status, msg)) => {
            pool.state.record_request_protocol(writer.protocol());
            pool.state.record_status(status);
            close_after_simple(
                writer,
                out,
                status,
                msg,
                pool.options.read_timeout,
            )
            .await;
            return None;
        }
    };
    let Ok(_stream_slot) = tenant.stream_slots.try_acquire() else {
        pool.state.record_5xx();
        close_after_simple(
            writer,
            out,
            503,
            "streaming capacity reached",
            pool.options.read_timeout,
        )
        .await;
        return None;
    };
    let _upload_guard = pool.state.track_streaming_upload();
    if req.expect_continue
        && writer
            .write_all(b"HTTP/1.1 100 Continue\r\n\r\n")
            .await
            .is_err()
    {
        return None;
    }
    let (tx, rx) = mpsc::channel(STREAM_CHANNEL_CAPACITY);
    let notify = Arc::new(Notify::new());
    let reader_task = tokio::task::spawn_local(read_stream_body(
        reader,
        req.initial,
        StreamBodyConfig {
            mode: req.mode,
            max_body: pool.options.max_body,
            deadline: req.read_deadline,
            max_trailer_bytes: MAX_HEAD,
        },
        tx,
        Arc::clone(&notify),
    ));
    let view = Request {
        method: &req.method,
        target: &req.target,
        headers: &req.headers,
        body: &[],
    };
    let next_writer = pool
        .serve_with_body(
            &view,
            Some(StreamContext {
                body: RequestBodyStream::new(rx),
                notify,
            }),
            writer,
            out,
        )
        .await;
    let Some(mut next_writer) = next_writer else {
        reader_task.abort();
        return None;
    };
    // `serve_with_body` only returns `Some` after observing body EOF, so the
    // reader task has already dropped `tx` and is finishing immediately.
    let Ok(Some((reader, leftover))) = reader_task.await else {
        next_writer.shutdown(pool.options.read_timeout).await;
        return None;
    };
    Some((reader, next_writer, leftover))
}

async fn read_into_connection_buf<R: AsyncRead + Unpin>(
    reader: &mut R,
    writer: &mut Option<ConnWriter>,
    buf: &mut Vec<u8>,
    out: &mut Vec<u8>,
    deadline: &mut Deadline,
    started: &mut bool,
    pool: &Pool,
) -> bool {
    if buf.capacity() - buf.len() < 4096 {
        buf.reserve(8192);
    }
    let Some(read) =
        read_next_bytes(reader, buf, deadline, started, pool).await
    else {
        if !buf.is_empty()
            && let Some(current) = writer.take()
        {
            *writer = simple(current, out, 408, imports::reason(408)).await;
        }
        return false;
    };
    matches!(read, Ok(n) if n > 0)
}

async fn cleartext_connection(pool: Rc<Pool>, stream: TcpStream) {
    let _ = stream.set_nodelay(true);
    let (reader, writer) = stream.into_split();
    connection(pool, reader, ConnWriter::Tcp(writer)).await;
}

async fn tls_connection(
    pool: Rc<Pool>,
    acceptor: TlsAcceptor,
    stream: TcpStream,
    handshake_permit: tokio::sync::OwnedSemaphorePermit,
    h2_conns: Rc<h2::ConnTracker>,
) {
    let _ = stream.set_nodelay(true);
    let handshake = tokio::select! {
        biased;
        result = tokio::time::timeout(
            pool.options.read_timeout,
            acceptor.accept(stream),
        ) => result,
        () = pool.state.notified_shutdown() => return,
    };
    drop(handshake_permit);
    let Ok(Ok(tls_stream)) = handshake else {
        return;
    };
    if tls_stream.get_ref().1.alpn_protocol() == Some(b"h2".as_slice()) {
        h2::serve_connection(pool, tls_stream, h2_conns).await;
    } else {
        let (reader, writer) = tokio::io::split(tls_stream);
        connection(pool, reader, ConnWriter::Tls(writer)).await;
    }
}

async fn accept_tls_loop(
    listener: tokio::net::TcpListener,
    pool: Rc<Pool>,
    acceptor: TlsAcceptor,
    max_handshakes: usize,
    h2_conns: Rc<h2::ConnTracker>,
) -> Result<()> {
    let slots = Arc::new(Semaphore::new(max_handshakes));
    loop {
        let permit = tokio::select! {
            biased;
            permit = Arc::clone(&slots).acquire_owned() => {
                let Ok(permit) = permit else {
                    break;
                };
                permit
            }
            () = pool.state.notified_shutdown() => break,
        };
        let stream = tokio::select! {
            biased;
            accepted = listener.accept() => accepted?.0,
            () = pool.state.notified_shutdown() => break,
        };
        tokio::task::spawn_local(tls_connection(
            Rc::clone(&pool),
            acceptor.clone(),
            stream,
            permit,
            Rc::clone(&h2_conns),
        ));
    }
    drop(listener);
    Ok(())
}

async fn connection<R: AsyncRead + Unpin + 'static>(
    pool: Rc<Pool>,
    reader: R,
    writer: ConnWriter,
) {
    let shutdown_timeout = pool.options.read_timeout;
    if let Some(mut writer) = connection_loop(pool, reader, writer).await {
        writer.shutdown(shutdown_timeout).await;
    }
}

async fn connection_loop<R: AsyncRead + Unpin + 'static>(
    pool: Rc<Pool>,
    reader: R,
    writer: ConnWriter,
) -> Option<ConnWriter> {
    let (mut reader, mut writer) = (Some(reader), Some(writer));
    let (mut buf, mut out) =
        (Vec::with_capacity(8192), Vec::with_capacity(8192));
    let (mut deadline, mut started, mut active_guard) =
        (Deadline::new(), false, None);
    loop {
        let mut start = 0;
        loop {
            match parse(&buf[start..], pool.options.max_body) {
                Parsed::Incomplete => break,
                Parsed::Invalid(status) => {
                    if let Some(current) = writer.take() {
                        writer = simple(
                            current,
                            &mut out,
                            status,
                            imports::reason(status),
                        )
                        .await;
                    }
                    return writer;
                }
                Parsed::Ready(request, used) => {
                    started = false;
                    active_guard
                        .get_or_insert_with(|| pool.state.track_in_flight());
                    writer = pool.serve(&request, writer?, &mut out).await;
                    writer.as_ref()?;
                    start += used;
                }
                Parsed::Stream(head) => {
                    active_guard
                        .get_or_insert_with(|| pool.state.track_in_flight());
                    let read_deadline = if started {
                        deadline.at
                    } else {
                        tokio::time::Instant::now() + pool.options.read_timeout
                    };
                    started = false;
                    let owned = OwnedStreamRequest::from_head(
                        &head,
                        &buf[start + head.head_len..],
                        read_deadline,
                    );
                    buf.clear();
                    start = 0;
                    let (next_reader, next_writer, leftover) =
                        serve_streaming_request(
                            &pool, reader?, writer?, owned, &mut out,
                        )
                        .await?;
                    (reader, writer, buf) =
                        (Some(next_reader), Some(next_writer), leftover);
                }
            }
        }
        buf.drain(..start);
        if buf.is_empty() {
            drop(active_guard.take());
            if pool.state.is_draining() {
                return writer;
            }
        } else {
            active_guard.get_or_insert_with(|| pool.state.track_in_flight());
        }
        let Some(cur_reader) = reader.as_mut() else {
            return writer;
        };
        if !read_into_connection_buf(
            cur_reader,
            &mut writer,
            &mut buf,
            &mut out,
            &mut deadline,
            &mut started,
            &pool,
        )
        .await
        {
            return writer;
        }
        if !buf.is_empty() {
            active_guard.get_or_insert_with(|| pool.state.track_in_flight());
        }
    }
}

/// Writes a reply the guest left in its mailbox directly into `out`.
fn write_reply(
    store: &mut Store<Host>,
    mailbox: Mailbox,
    method: &[u8],
    out: &mut Vec<u8>,
) -> wasmtime::Result<bool> {
    let Some(memory) = store.data().memory else {
        return Ok(false);
    };
    let data = memory.data_mut(store);
    mailbox.write_reply(data, method, out)
}

async fn preload_target(store: &mut Store<Host>) -> Result<()> {
    let len = imports::guest_len(store.data().target.len())?;
    let (Some(realloc), Some(memory)) =
        (store.data().realloc.clone(), store.data().memory)
    else {
        return Ok(());
    };
    if len == 0 {
        return Ok(());
    }
    let at = realloc.call_async(&mut *store, (0, 0, 1, len)).await?;
    let (data, host) = memory.data_and_store_mut(&mut *store);
    data.get_mut(imports::addr(at)..imports::addr(at) + imports::addr(len))
        .context("guest pointer out of bounds")?
        .copy_from_slice(&host.target);
    host.target_at = Some(at);
    Ok(())
}

fn listener(addr: SocketAddr) -> Result<std::net::TcpListener> {
    let socket = Socket::new(
        Domain::for_address(addr),
        Type::STREAM,
        Some(Protocol::TCP),
    )?;
    socket.set_reuse_address(true)?;
    socket.set_reuse_port(true)?;
    socket.set_nonblocking(true)?;
    socket.bind(&addr.into())?;
    socket.listen(1024)?;
    Ok(socket.into())
}

fn udp_listener(addr: SocketAddr) -> Result<std::net::UdpSocket> {
    let socket = Socket::new(
        Domain::for_address(addr),
        Type::DGRAM,
        Some(Protocol::UDP),
    )?;
    socket.set_reuse_address(true)?;
    socket.set_reuse_port(true)?;
    socket.set_nonblocking(true)?;
    socket.bind(&addr.into())?;
    Ok(socket.into())
}

pub(crate) fn maybe_append_alt_svc_headers(
    headers_raw: &mut Vec<u8>,
    alt_svc: &str,
) {
    for line in headers_raw.split(|&b| b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if let Some(colon) = line.iter().position(|&b| b == b':')
            && line[..colon].trim_ascii().eq_ignore_ascii_case(b"alt-svc")
        {
            return;
        }
    }
    headers_raw.extend_from_slice(b"alt-svc: ");
    headers_raw.extend_from_slice(alt_svc.as_bytes());
    headers_raw.extend_from_slice(b"\r\n");
}

fn maybe_insert_alt_svc_http1(out: &mut Vec<u8>, alt_svc: &str) {
    let Some(head_end) = out.windows(4).position(|w| w == b"\r\n\r\n") else {
        return;
    };
    let head = &out[..head_end];
    if let Some(first_eol) = head.windows(2).position(|w| w == b"\r\n") {
        let headers = &head[first_eol + 2..];
        for line in headers.split(|&b| b == b'\n') {
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            if let Some(colon) = line.iter().position(|&b| b == b':')
                && line[..colon].trim_ascii().eq_ignore_ascii_case(b"alt-svc")
            {
                return;
            }
        }
    }
    let header = format!("\r\nalt-svc: {alt_svc}");
    let insert_at = head_end;
    let tail = out.split_off(insert_at);
    out.extend_from_slice(header.as_bytes());
    out.extend_from_slice(&tail);
}

fn worker(
    routing: RoutingBlueprint,
    options: Options,
    state: Arc<RuntimeState>,
    bound_workers: Arc<AtomicUsize>,
    access_logger: Option<k8s::AccessLogger>,
    tls_acceptor: Option<TlsAcceptor>,
    quic_config: Option<quinn::ServerConfig>,
) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let local = tokio::task::LocalSet::new();
    local.block_on(&runtime, async move {
        let std_tcp = listener(options.addr)?;
        let bound_addr = std_tcp.local_addr()?;
        let listener = tokio::net::TcpListener::from_std(std_tcp)?;
        let (h3_endpoint, alt_svc) = if let Some(quic_cfg) = quic_config {
            let std_udp = udp_listener(bound_addr).with_context(|| {
                format!("failed to bind HTTP/3 UDP listener on {bound_addr}")
            })?;
            let endpoint = quinn::Endpoint::new(
                quinn::EndpointConfig::default(),
                Some(quic_cfg),
                std_udp,
                Arc::new(quinn::TokioRuntime),
            )
            .context("failed to initialize QUIC endpoint")?;
            let advertised_port = options
                .http3_alt_svc_port
                .unwrap_or_else(|| bound_addr.port());
            let alt = Arc::<str>::from(format!(
                "h3=\":{advertised_port}\"; ma=86400"
            ));
            (Some(endpoint), Some(alt))
        } else {
            (None, None)
        };
        if bound_workers.fetch_add(1, Ordering::AcqRel) + 1 == options.threads {
            state.set_ready();
        }
        let client = reqwest::Client::builder()
            .timeout(options.timeout)
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let shutdown_timeout = options.shutdown_timeout;
        let pool = Rc::new(Pool {
            routing: routing.into_routing(),
            options,
            client,
            state: Arc::clone(&state),
            access_logger,
            alt_svc,
        });
        if let Some(acceptor) = tls_acceptor {
            let h2_conns = Rc::new(h2::ConnTracker::new());
            let h3_conns = Rc::new(h2::ConnTracker::new());
            let h3_task = h3_endpoint.as_ref().map(|endpoint| {
                tokio::task::spawn_local(h3::accept_loop(
                    endpoint.clone(),
                    Rc::clone(&pool),
                    Rc::clone(&h3_conns),
                ))
            });
            accept_tls_loop(
                listener,
                Rc::clone(&pool),
                acceptor,
                MAX_CONCURRENT_TLS_HANDSHAKES_PER_WORKER,
                Rc::clone(&h2_conns),
            )
            .await?;
            if let Some(task) = h3_task {
                let _ = task.await;
            }
            let drain_deadline = tokio::time::Instant::now() + shutdown_timeout;
            let _ = pool.state.wait_drained(shutdown_timeout).await;
            h2_conns.wait_closed(drain_deadline).await;
            h3_conns.wait_closed(drain_deadline).await;
            if let Some(endpoint) = h3_endpoint {
                let _ = tokio::time::timeout_at(
                    drain_deadline,
                    endpoint.wait_idle(),
                )
                .await;
            }
        } else {
            loop {
                tokio::select! {
                    biased;
                    accepted = listener.accept() => {
                        let (stream, _) = accepted?;
                        tokio::task::spawn_local(cleartext_connection(
                            Rc::clone(&pool),
                            stream,
                        ));
                    }
                    () = pool.state.notified_shutdown() => break,
                }
            }
            drop(listener);
            let _ = pool.state.wait_drained(shutdown_timeout).await;
        }
        Ok(())
    })
}

#[expect(
    clippy::fn_params_excessive_bools,
    reason = "mirrors `Config::epoch_interruption(bool)`"
)]
fn engine(options: &Options, epoch: bool) -> Result<Engine> {
    let instances_per_thread = if options.tenants.is_empty() {
        options.instances_per_thread
    } else {
        options
            .tenants
            .iter()
            .map(|t| {
                t.instances_per_thread
                    .unwrap_or(options.instances_per_thread)
            })
            .sum::<usize>()
            .max(1)
    };
    let max_memory = if options.tenants.is_empty() {
        options.max_memory
    } else {
        options
            .tenants
            .iter()
            .map(|t| t.max_memory.unwrap_or(options.max_memory))
            .max()
            .unwrap_or(options.max_memory)
    };
    let instances = u32::try_from(
        options
            .threads
            .checked_mul(instances_per_thread)
            .context("too many instances")?,
    )
    .context("too many instances")?;
    let mut config = Config::new();
    if let Some(target) = &options.target {
        config
            .target(target)
            .map_err(anyhow::Error::from)
            .with_context(|| format!("invalid Wasmtime target {target}"))?;
    }
    config.cranelift_opt_level(OptLevel::Speed);
    config.epoch_interruption(epoch);
    if options.pooling {
        let mut pooling = PoolingAllocationConfig::default();
        pooling
            .total_core_instances(instances)
            .total_memories(instances)
            .total_tables(instances)
            // One stack for the request plus one for nested `cabi_realloc`.
            .total_stacks(2 * instances)
            .max_memory_size(max_memory);
        config
            .allocation_strategy(InstanceAllocationStrategy::Pooling(pooling));
    }
    Ok(Engine::new(&config)?)
}

fn load_module_source(
    engine: &Engine,
    source: &ModuleSource,
) -> Result<Module> {
    match source {
        ModuleSource::File(path) => {
            if path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("cwasm"))
            {
                // SAFETY: `.cwasm` artifacts are AOT-compiled native code
                // produced by `lean-wasmtime-host --precompile` with matching
                // Wasmtime version and engine settings; callers must only pass
                // trusted `.cwasm` files.
                let module = unsafe { Module::deserialize_file(engine, path) }
                    .map_err(anyhow::Error::from)
                    .with_context(|| {
                        format!(
                            "failed to load AOT precompiled module {}",
                            path.display()
                        )
                    })?;
                return Ok(module);
            }
            Module::from_file(engine, path)
                .map_err(anyhow::Error::from)
                .with_context(|| {
                    format!("failed to compile Wasm module {}", path.display())
                })
        }
        ModuleSource::Bytes { bytes, precompiled } => {
            if *precompiled {
                // SAFETY: precompiled bytes come from `precompile_bytes` (or
                // containerd's node-local precompiled cache) built with the
                // exact same Wasmtime version and engine configuration.
                let module = unsafe { Module::deserialize(engine, bytes) }
                    .map_err(anyhow::Error::from)
                    .context(
                        "failed to deserialize AOT precompiled module bytes",
                    )?;
                return Ok(module);
            }
            Module::new(engine, bytes)
                .map_err(anyhow::Error::from)
                .context("failed to compile Wasm module bytes")
        }
    }
}

/// Precompiles raw `.wasm` core module bytes ahead-of-time into `.cwasm` bytes
/// using `options`'s Wasmtime engine configuration.
///
/// # Errors
///
/// Returns an error if configuring the engine or compiling `wasm` fails.
pub fn precompile_bytes(options: &Options, wasm: &[u8]) -> Result<Vec<u8>> {
    let eng = engine(options, options.epoch)?;
    eng.precompile_module(wasm)
        .map_err(anyhow::Error::from)
        .context("failed to precompile Wasm module bytes")
}

/// Precompiles a `.wasm` core module ahead-of-time into a `.cwasm` artifact
/// for fast Kubernetes pod cold starts.
///
/// # Errors
///
/// Returns an error if `options.module` is missing, reading or compiling the
/// Wasm file fails, or writing `out_path` fails.
pub fn precompile(options: &Options, out_path: &Path) -> Result<()> {
    let Some(input) = &options.module else {
        bail!("usage: lean-wasmtime-host --precompile <out.cwasm> <core.wasm>");
    };
    let wasm = std::fs::read(input)
        .with_context(|| format!("failed to read {input}"))?;
    let bytes = precompile_bytes(options, &wasm)
        .with_context(|| format!("failed to precompile {input}"))?;
    std::fs::write(out_path, bytes)
        .with_context(|| format!("failed to write {}", out_path.display()))?;
    Ok(())
}

/// Runs the CLI entrypoint (`Options::parse()` followed by [`precompile`] or
/// [`run`]).
///
/// # Errors
///
/// Returns any configuration, compilation, binding, or runtime error.
pub fn run_cli() -> Result<()> {
    let options = Options::parse()?;
    if let Some(out) = &options.precompile_out {
        return precompile(&options, Path::new(out));
    }
    run(options)
}

/// Runs the server with `SIGTERM`/`SIGINT` graceful shutdown and optional
/// `--admin-addr` Kubernetes probe/metrics server.
///
/// # Errors
///
/// Returns any module-loading, asset-loading, or listener-binding error.
pub fn run(options: Options) -> Result<()> {
    let metrics = if options.admin_addr.is_some() {
        k8s::MetricsMode::Enabled
    } else {
        k8s::MetricsMode::Disabled
    };
    let state = RuntimeState::new(options.threads, metrics);
    run_with_state(options, &state)
}

fn spawn_supervisor(
    admin_listener: Option<(SocketAddr, std::net::TcpListener)>,
    signal_state: Arc<RuntimeState>,
    tls_reloader: Option<(Arc<tls::DynamicCertResolver>, Option<Duration>)>,
) -> Result<std::thread::JoinHandle<()>> {
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<()>>(1);
    let handle = std::thread::spawn(move || {
        let rt = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(err) => {
                let _ = ready_tx.send(Err(anyhow::anyhow!(
                    "failed to create supervisor runtime: {err}"
                )));
                return;
            }
        };
        rt.block_on(async move {
            #[cfg(unix)]
            let sighup_handle = if tls_reloader.is_some() {
                match tokio::signal::unix::signal(
                    tokio::signal::unix::SignalKind::hangup(),
                ) {
                    Ok(sig) => Some(sig),
                    Err(err) => {
                        let _ = ready_tx.send(Err(anyhow::anyhow!(
                            "failed to register SIGHUP TLS reload handler: {err}"
                        )));
                        return;
                    }
                }
            } else {
                None
            };
            let _ = ready_tx.send(Ok(()));

            let admin_task = admin_listener.map(|(addr, listener)| {
                let admin_state = Arc::clone(&signal_state);
                tokio::spawn(async move {
                    if let Err(error) =
                        k8s::run_admin_listener(listener, admin_state).await
                    {
                        eprintln!("admin server failed on {addr}: {error:?}");
                    }
                })
            });
            let reload_task = tls_reloader.map(|(reloader, interval)| {
                let reload_state = Arc::clone(&signal_state);
                tokio::spawn(async move {
                    #[cfg(unix)]
                    run_tls_reloader(
                        reloader,
                        interval,
                        reload_state,
                        sighup_handle,
                    )
                    .await;
                    #[cfg(not(unix))]
                    run_tls_reloader(reloader, interval, reload_state).await;
                })
            });
            tokio::select! {
                () = k8s::wait_for_shutdown_signal() => {
                    signal_state.begin_drain();
                    signal_state.notified_finished().await;
                }
                () = signal_state.notified_finished() => {}
            }
            if let Some(task) = reload_task {
                task.abort();
            }
            if let Some(task) = admin_task {
                let _ = task.await;
            }
        });
    });
    ready_rx.recv().map_err(|_| {
        anyhow::anyhow!("supervisor exited before registering signal handlers")
    })??;
    Ok(handle)
}

async fn run_tls_reloader(
    reloader: Arc<tls::DynamicCertResolver>,
    poll_interval: Option<Duration>,
    state: Arc<RuntimeState>,
    #[cfg(unix)] mut sighup: Option<tokio::signal::unix::Signal>,
) {
    let mut ticker = poll_interval.map(|dur| {
        let mut t = tokio::time::interval(dur);
        t.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        t
    });
    if let Some(ref mut t) = ticker {
        // Consume immediate first tick; initial certs were already loaded.
        t.tick().await;
    }
    loop {
        #[cfg(unix)]
        let wait_sighup = async {
            if let Some(ref mut sig) = sighup {
                sig.recv().await
            } else {
                std::future::pending().await
            }
        };
        #[cfg(not(unix))]
        let wait_sighup = std::future::pending::<Option<()>>();

        let wait_tick = async {
            if let Some(ref mut t) = ticker {
                t.tick().await;
            } else {
                std::future::pending::<()>().await;
            }
        };

        tokio::select! {
            () = state.notified_finished() => break,
            Some(()) = wait_sighup => {
                match reloader.reload() {
                    Ok(()) => state.record_tls_reload_ok(),
                    Err(err) => {
                        state.record_tls_reload_error();
                        eprintln!("TLS cert reload (SIGHUP) failed, keeping previous certs: {err:#}");
                    }
                }
            }
            () = wait_tick => {
                if let Some(res) = reloader.reload_if_changed() {
                    match res {
                        Ok(()) => state.record_tls_reload_ok(),
                        Err(err) => {
                            state.record_tls_reload_error();
                            eprintln!("TLS cert auto-reload failed, keeping previous certs: {err:#}");
                        }
                    }
                }
            }
        }
    }
}

/// Runs the server using a caller-supplied [`RuntimeState`], enabling
/// embedding inside containerd shims (`containerd-shim-wasm`) or tests.
///
/// # Errors
///
/// Returns any module-loading, asset-loading, or listener-binding error.
///
/// # Panics
///
/// Panics if a worker thread panics unexpectedly.
pub fn run_with_state(
    options: Options,
    state: &Arc<RuntimeState>,
) -> Result<()> {
    let source = options
        .module
        .as_ref()
        .map(|path| ModuleSource::File(std::path::PathBuf::from(path)));
    run_with_source(options, source.as_ref(), state)
}

#[derive(Clone, Copy)]
enum LaneSource<'a> {
    Static,
    Module(&'a ModuleSource),
    Missing,
}

fn compile_lanes(
    engines: &[(Engine, bool)],
    source: LaneSource<'_>,
) -> Result<Vec<CompiledLane>> {
    let mut lanes = Vec::with_capacity(engines.len());
    for (eng, epoch) in engines {
        let pre = match source {
            LaneSource::Static => None,
            LaneSource::Module(src) => {
                let module = load_module_source(eng, src)?;
                let mut linker = Linker::new(eng);
                imports::link(&mut linker)?;
                linker.define_unknown_imports_as_traps(&module)?;
                Some(linker.instantiate_pre(&module)?)
            }
            LaneSource::Missing => {
                bail!(
                    "usage: lean-wasmtime-host [options] <core.wasm|core.cwasm>"
                )
            }
        };
        lanes.push((eng.clone(), pre, *epoch));
    }
    Ok(lanes)
}

fn build_routing_blueprint(
    options: &Options,
    source: Option<&ModuleSource>,
    engines: &[(Engine, bool)],
) -> Result<RoutingBlueprint> {
    if options.tenants.is_empty() {
        let lane_src = if options.static_mode {
            LaneSource::Static
        } else if let Some(src) = source {
            LaneSource::Module(src)
        } else {
            LaneSource::Missing
        };
        let lanes = compile_lanes(engines, lane_src)?;
        let assets = Assets::load(
            &options.assets,
            options.assets_cache_control.clone(),
        )?;
        return Ok(RoutingBlueprint::Single(TenantBlueprint {
            lanes,
            assets,
            instances_per_thread: options.instances_per_thread,
            max_memory: options.max_memory,
            env: Arc::from(options.env.as_slice()),
        }));
    }
    if source.is_some() {
        bail!("explicit module source cannot be combined with --tenant");
    }
    let mut map = HashMap::with_capacity(options.tenants.len());
    for cfg in &options.tenants {
        let host = tenant::normalize_host(&cfg.host).ok_or_else(|| {
            anyhow::anyhow!("invalid tenant host {:?}", cfg.host)
        })?;
        if map.contains_key(&host) {
            bail!("duplicate tenant host {host:?}");
        }
        let file_src = (cfg.module != "static")
            .then(|| ModuleSource::File(cfg.module.as_str().into()));
        let lane_src = match &file_src {
            Some(src) => LaneSource::Module(src),
            None => LaneSource::Static,
        };
        let lanes = compile_lanes(engines, lane_src)
            .with_context(|| format!("tenant {host:?}"))?;
        let assets =
            Assets::load(&cfg.assets, options.assets_cache_control.clone())
                .with_context(|| format!("tenant {host:?} assets"))?;
        let instances_per_thread = cfg
            .instances_per_thread
            .unwrap_or(options.instances_per_thread);
        let max_memory = cfg.max_memory.unwrap_or(options.max_memory);
        if instances_per_thread == 0 {
            bail!("tenant {host:?} instances_per_thread must be at least 1");
        }
        if max_memory == 0 {
            bail!("tenant {host:?} max_memory must be at least 1");
        }
        let env = merge_tenant_env(&options.env, &cfg.env);
        map.insert(
            host,
            TenantBlueprint {
                lanes,
                assets,
                instances_per_thread,
                max_memory,
                env,
            },
        );
    }
    Ok(RoutingBlueprint::Multi(map))
}

/// Runs the server using an explicit [`ModuleSource`] (file path or in-memory
/// `.wasm`/`.cwasm` bytes) and a caller-supplied [`RuntimeState`].
///
/// # Errors
///
/// Returns any module-loading, asset-loading, or listener-binding error.
///
/// # Panics
///
/// Panics if a worker thread panics unexpectedly.
pub fn run_with_source(
    options: Options,
    source: Option<&ModuleSource>,
    state: &Arc<RuntimeState>,
) -> Result<()> {
    let epochs: &[bool] = if !options.epoch_paths.is_empty() {
        &[false, true]
    } else if options.epoch {
        &[true]
    } else {
        &[false]
    };
    let mut engines = Vec::new();
    for &epoch in epochs {
        engines.push((engine(&options, epoch)?, epoch));
    }
    let (tls_acceptor, quic_config, tls_reloader) = load_tls_bundle(&options)?;
    let routing = build_routing_blueprint(&options, source, &engines)?;
    let admin_listener = match options.admin_addr {
        Some(addr) => {
            let listener = std::net::TcpListener::bind(addr)
                .with_context(|| format!("failed to bind admin {addr}"))?;
            listener.set_nonblocking(true)?;
            Some((addr, listener))
        }
        None => None,
    };
    for (eng, epoch) in &engines {
        if *epoch {
            let ticker = eng.clone();
            let ticker_state = Arc::clone(state);
            std::thread::spawn(move || {
                while !ticker_state.is_finished() {
                    std::thread::sleep(EPOCH_TICK);
                    ticker.increment_epoch();
                }
            });
        }
    }
    let bound_workers = Arc::new(AtomicUsize::new(0));
    let supervisor =
        spawn_supervisor(admin_listener, Arc::clone(state), tls_reloader)?;
    let access_logger = (options.log_format == k8s::LogFormat::Json)
        .then(|| k8s::AccessLogger::spawn_stderr(Arc::clone(state)));

    let options = Arc::new(options);
    let workers: Vec<_> = (0..options.threads)
        .map(|_| {
            let (
                routing,
                options,
                state,
                bound_workers,
                access_logger,
                tls_acceptor,
                quic_config,
            ) = (
                routing.clone(),
                (*options).clone(),
                Arc::clone(state),
                Arc::clone(&bound_workers),
                access_logger.clone(),
                tls_acceptor.clone(),
                quic_config.clone(),
            );
            std::thread::spawn(move || {
                let result = worker(
                    routing,
                    options,
                    Arc::clone(&state),
                    bound_workers,
                    access_logger,
                    tls_acceptor,
                    quic_config,
                );
                if result.is_err() {
                    state.begin_drain();
                }
                result
            })
        })
        .collect();
    let mut first_err = None;
    for worker in workers {
        if let Err(err) = worker.join().expect("worker thread")
            && first_err.is_none()
        {
            first_err = Some(err);
        }
    }
    state.mark_finished();
    let _ = supervisor.join();
    if let Some(err) = first_err {
        return Err(err);
    }
    Ok(())
}

type TlsReloaderConfig = (Arc<tls::DynamicCertResolver>, Option<Duration>);

type LoadedTls = (
    Option<TlsAcceptor>,
    Option<quinn::ServerConfig>,
    Option<TlsReloaderConfig>,
);

fn load_tls_bundle(options: &Options) -> Result<LoadedTls> {
    let tenant_certs: Vec<(String, std::path::PathBuf, std::path::PathBuf)> =
        options
            .tenants
            .iter()
            .filter_map(|t| {
                Some((t.host.clone(), t.tls_cert.clone()?, t.tls_key.clone()?))
            })
            .collect();
    let tls_bundle = tls::from_config(
        options.tls_cert.as_deref(),
        options.tls_key.as_deref(),
        &tenant_certs,
    )?;
    if options.http3 && tls_bundle.is_none() {
        bail!(
            "--http3 requires TLS (--tls-cert/--tls-key or per-tenant tls-cert/tls-key)"
        );
    }
    Ok(match tls_bundle {
        Some(bundle) => {
            let quic = if options.http3 {
                Some(bundle.build_quic_server_config(
                    options.threads,
                    options.read_timeout,
                )?)
            } else {
                None
            };
            (
                Some(bundle.acceptor),
                quic,
                Some((bundle.reloader, options.tls_reload_interval)),
            )
        }
        None => (None, None, None),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(raw: &[u8]) -> Option<u16> {
        match parse(raw, 1024) {
            Parsed::Invalid(status) => Some(status),
            Parsed::Incomplete | Parsed::Ready(..) | Parsed::Stream(_) => None,
        }
    }

    #[test]
    fn epoch_paths_match_whole_segments() {
        let mut options =
            Options::parse_from(Vec::new()).expect("empty args should parse");
        assert!(options.epoch_for(b"/anything"));
        options.epoch_paths = vec!["/api".into()];
        assert!(options.epoch_for(b"/api"));
        assert!(options.epoch_for(b"/api/add?x=1"));
        assert!(options.epoch_for(b"/api?x=1"));
        assert!(!options.epoch_for(b"/apiary"));
        assert!(!options.epoch_for(b"/"));
    }

    #[test]
    fn parses_k8s_cli_flags() {
        let options = Options::parse_from(vec![
            "--addr".into(),
            "0.0.0.0:8080".into(),
            "--admin-addr".into(),
            "0.0.0.0:9090".into(),
            "--threads".into(),
            "auto".into(),
            "--shutdown-timeout-ms".into(),
            "5000".into(),
            "--precompile".into(),
            "/tmp/out.cwasm".into(),
            "app.wasm".into(),
        ])
        .expect("k8s flags should parse");
        assert_eq!(options.addr, "0.0.0.0:8080".parse().expect("valid addr"));
        assert_eq!(
            options.admin_addr,
            Some("0.0.0.0:9090".parse().expect("valid admin addr"))
        );
        assert!(options.threads >= 1, "auto threads must be >= 1");
        assert_eq!(options.shutdown_timeout, Duration::from_secs(5));
        assert_eq!(options.precompile_out.as_deref(), Some("/tmp/out.cwasm"));
        assert_eq!(options.module.as_deref(), Some("app.wasm"));
    }

    #[test]
    fn cli_module_overrides_env_default() {
        let mut options = Options {
            module: Some("/app/app.cwasm".into()),
            ..Options::default()
        };
        options
            .apply_args(
                vec![
                    "--target".into(),
                    "x86_64-unknown-linux-gnu".into(),
                    "/tmp/override.wasm".into(),
                ],
                |_| None,
            )
            .expect("positional module should override env default");
        assert_eq!(options.module.as_deref(), Some("/tmp/override.wasm"));
        assert_eq!(options.target.as_deref(), Some("x86_64-unknown-linux-gnu"));

        let err = options
            .apply_args(vec!["first.wasm".into(), "second.wasm".into()], |_| {
                None
            })
            .expect_err("two positional modules must fail");
        assert!(
            err.to_string().contains("second.wasm"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn occupied_admin_port_fails_startup_immediately() {
        let occupied = std::net::TcpListener::bind("127.0.0.1:0")
            .expect("bind ephemeral port");
        let addr = occupied.local_addr().expect("local_addr");
        let options = Options {
            addr: "127.0.0.1:0".parse().expect("valid addr"),
            admin_addr: Some(addr),
            threads: 1,
            static_mode: true,
            ..Options::default()
        };
        let state = RuntimeState::new(1, k8s::MetricsMode::Enabled);
        let err = run_with_state(options, &state)
            .expect_err("occupied admin port must fail startup");
        assert!(
            err.to_string().contains("failed to bind admin"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn split_post_body_completes_during_drain() {
        use std::io::{Read, Write};
        let probe = std::net::TcpListener::bind("127.0.0.1:0")
            .expect("reserve free port");
        let addr = probe.local_addr().expect("local_addr");
        drop(probe);

        let options = Options {
            addr,
            threads: 1,
            static_mode: true,
            shutdown_timeout: Duration::from_secs(5),
            ..Options::default()
        };
        let state = RuntimeState::new(1, k8s::MetricsMode::Enabled);
        let server_state = Arc::clone(&state);
        let handle =
            std::thread::spawn(move || run_with_state(options, &server_state));

        let mut stream = loop {
            if state.is_ready()
                && let Ok(conn) = std::net::TcpStream::connect(addr)
            {
                break conn;
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .expect("read timeout");

        // Send headers + first half of a POST body, then trigger drain before
        // the remaining body bytes arrive.
        stream
            .write_all(b"POST /upload HTTP/1.1\r\ncontent-length: 6\r\n\r\nabc")
            .expect("write first half");
        stream.flush().expect("flush");
        std::thread::sleep(Duration::from_millis(30));

        state.begin_drain();
        std::thread::sleep(Duration::from_millis(30));

        stream.write_all(b"def").expect("write second half");
        stream.flush().expect("flush");

        let mut reply = [0u8; 256];
        let n = stream.read(&mut reply).expect("read response");
        let text = std::str::from_utf8(&reply[..n]).expect("utf8 reply");
        assert!(
            text.starts_with("HTTP/1.1 200 OK"),
            "split POST should finish cleanly during drain, got: {text:?}"
        );
        drop(stream);

        handle
            .join()
            .expect("server thread")
            .expect("clean drain exit");
    }

    #[test]
    fn parses_env_and_args_without_process_env() {
        let envs = vec![
            "LEAN_HOST_ADDR=0.0.0.0:8080".to_owned(),
            "LEAN_HOST_ADMIN_ADDR=0.0.0.0:9090".to_owned(),
            "LEAN_HOST_LOG_FORMAT=json".to_owned(),
            "LEAN_HOST_THREADS=2".to_owned(),
            "LEAN_HOST_ASSETS=/pkg=/site/pkg".to_owned(),
        ];
        let options = Options::parse_from_env_and_args(
            &envs,
            vec!["--threads".into(), "3".into(), "/core.wasm".into()],
        )
        .expect("env + args should parse");
        assert_eq!(options.addr.port(), 8080);
        assert_eq!(options.admin_addr.map(|a| a.port()), Some(9090));
        assert_eq!(options.log_format, k8s::LogFormat::Json);
        assert_eq!(options.threads, 3, "CLI args should override env");
        assert_eq!(options.assets, vec!["/pkg=/site/pkg"]);
        assert_eq!(options.module.as_deref(), Some("/core.wasm"));
    }

    #[test]
    fn parses_multi_tenant_cli_and_env() {
        let envs = vec![
            "LEAN_HOST_TENANTS=a.local=/a.wasm,max-memory-mib=64;b.local=/b.wasm,instances=8"
                .to_owned(),
        ];
        let options = Options::parse_from_env_and_args(&envs, Vec::new())
            .expect("multi-tenant env should parse");
        assert_eq!(options.tenants.len(), 2);
        assert_eq!(options.tenants[0].host, "a.local");
        assert_eq!(options.tenants[0].max_memory, Some(64 << 20));
        assert_eq!(options.tenants[1].host, "b.local");
        assert_eq!(options.tenants[1].instances_per_thread, Some(8));

        let dup = Options::parse_from(vec![
            "--tenant".into(),
            "dup.local=/a.wasm".into(),
            "--tenant".into(),
            "DUP.LOCAL:8080=/b.wasm".into(),
        ]);
        assert!(dup.is_err(), "duplicate tenant host should fail");

        let mixed = Options::parse_from(vec![
            "--tenant".into(),
            "a.local=/a.wasm".into(),
            "/single.wasm".into(),
        ]);
        assert!(
            mixed.is_err(),
            "mixing --tenant and single module should fail"
        );
    }

    #[test]
    fn multi_tenant_routes_by_host_with_isolated_assets_and_strict_host_validation()
     {
        use std::io::{Read, Write};

        let dir_a = std::env::temp_dir()
            .join(format!("lean-host-tenant-a-{}", std::process::id()));
        let dir_b = std::env::temp_dir()
            .join(format!("lean-host-tenant-b-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
        std::fs::create_dir_all(&dir_a).expect("dir a");
        std::fs::create_dir_all(&dir_b).expect("dir b");
        std::fs::write(dir_a.join("who.txt"), b"tenant-a").expect("file a");
        std::fs::write(dir_b.join("who.txt"), b"tenant-b").expect("file b");

        let probe = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = probe.local_addr().expect("addr");
        drop(probe);

        let options = Options {
            addr,
            threads: 1,
            pooling: false,
            epoch: false,
            tenants: vec![
                TenantConfig {
                    host: "app-a.local".into(),
                    module: "static".into(),
                    assets: vec![format!("/pkg={}", dir_a.display())],
                    max_memory: Some(64 << 20),
                    instances_per_thread: Some(4),
                    env: Vec::new(),
                    tls_cert: None,
                    tls_key: None,
                },
                TenantConfig {
                    host: "app-b.local".into(),
                    module: "static".into(),
                    assets: vec![format!("/pkg={}", dir_b.display())],
                    max_memory: Some(128 << 20),
                    instances_per_thread: Some(4),
                    env: Vec::new(),
                    tls_cert: None,
                    tls_key: None,
                },
                TenantConfig {
                    host: "[0:0:0:0:0:0:0:1]".into(),
                    module: "static".into(),
                    assets: Vec::new(),
                    max_memory: Some(64 << 20),
                    instances_per_thread: Some(2),
                    env: Vec::new(),
                    tls_cert: None,
                    tls_key: None,
                },
            ],
            ..Options::default()
        };
        let state = RuntimeState::new(1, k8s::MetricsMode::Enabled);
        let server_state = Arc::clone(&state);
        let handle =
            std::thread::spawn(move || run_with_state(options, &server_state));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !state.is_ready() {
            assert!(std::time::Instant::now() < deadline, "server not ready");
            std::thread::sleep(Duration::from_millis(10));
        }

        let send = |raw: &[u8]| -> String {
            let mut s = std::net::TcpStream::connect(addr).expect("connect");
            s.set_read_timeout(Some(Duration::from_secs(2)))
                .expect("timeout");
            s.write_all(raw).expect("write");
            let mut buf = [0u8; 1024];
            let n = s.read(&mut buf).expect("read");
            String::from_utf8_lossy(&buf[..n]).into_owned()
        };

        let resp_a =
            send(b"GET /pkg/who.txt HTTP/1.1\r\nHost: app-a.local\r\n\r\n");
        assert!(
            resp_a.starts_with("HTTP/1.1 200 OK")
                && resp_a.ends_with("tenant-a"),
            "{resp_a}"
        );

        let resp_b = send(
            b"GET /pkg/who.txt HTTP/1.1\r\nHost: APP-B.LOCAL:8080\r\n\r\n",
        );
        assert!(
            resp_b.starts_with("HTTP/1.1 200 OK")
                && resp_b.ends_with("tenant-b"),
            "{resp_b}"
        );

        let unknown =
            send(b"GET /pkg/who.txt HTTP/1.1\r\nHost: unknown.local\r\n\r\n");
        assert!(unknown.starts_with("HTTP/1.1 404 Not Found"), "{unknown}");

        let missing = send(b"GET /pkg/who.txt HTTP/1.1\r\n\r\n");
        assert!(missing.starts_with("HTTP/1.1 400 Bad Request"), "{missing}");

        let dup = send(
            b"GET /pkg/who.txt HTTP/1.1\r\nHost: app-a.local\r\nHost: app-b.local\r\n\r\n",
        );
        assert!(dup.starts_with("HTTP/1.1 400 Bad Request"), "{dup}");

        assert_ipv6_and_head_keep_alive(addr);

        state.begin_drain();
        handle.join().expect("server thread").expect("clean exit");
        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
    }

    fn assert_ipv6_and_head_keep_alive(addr: SocketAddr) {
        use std::io::{Read, Write};

        let mut ka = std::net::TcpStream::connect(addr).expect("connect ka");
        ka.set_read_timeout(Some(Duration::from_secs(2)))
            .expect("timeout");
        ka.write_all(b"HEAD / HTTP/1.1\r\nHost: [::1]:8080\r\n\r\n")
            .expect("write head");
        let mut buf = [0u8; 1024];
        let n1 = ka.read(&mut buf).expect("read head");
        let head_resp = String::from_utf8_lossy(&buf[..n1]);
        assert!(
            head_resp.starts_with("HTTP/1.1 200 OK")
                && head_resp.contains("content-length: 13\r\n")
                && head_resp.ends_with("\r\n\r\n"),
            "HEAD static tenant must omit body: {head_resp:?}"
        );
        ka.write_all(b"GET / HTTP/1.1\r\nHost: [::1]:8080\r\n\r\n")
            .expect("write get");
        let n2 = ka.read(&mut buf).expect("read get");
        let get_resp = String::from_utf8_lossy(&buf[..n2]);
        assert!(
            get_resp.starts_with("HTTP/1.1 200 OK")
                && get_resp.ends_with("Hello, World!"),
            "GET after HEAD on same connection must start cleanly: {get_resp:?}"
        );
    }

    #[test]
    fn precompile_bytes_round_trips_through_module_source() {
        let minimal_wasm = [0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
        let options = Options::default();
        let cwasm = precompile_bytes(&options, &minimal_wasm)
            .expect("minimal wasm should precompile");
        assert!(
            cwasm.starts_with(b"\x7fELF"),
            "precompiled output on Linux should be ELF"
        );
        let eng = engine(&options, options.epoch).expect("engine");
        let source = ModuleSource::Bytes {
            bytes: cwasm,
            precompiled: true,
        };
        let _module = load_module_source(&eng, &source)
            .expect("precompiled bytes should deserialize");
    }

    #[test]
    fn rejects_precompile_with_epoch_path() {
        let err = Options::parse_from(vec![
            "--epoch-path".into(),
            "/api".into(),
            "--precompile".into(),
            "out.cwasm".into(),
            "in.wasm".into(),
        ])
        .expect_err("precompile + epoch-path must fail");
        assert!(
            err.to_string().contains("--precompile"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn parses_a_request_with_a_body() {
        let raw = b"POST /a HTTP/1.1\r\ncontent-length: 2\r\n\r\nhiGET";
        let Parsed::Ready(request, used) = parse(raw, 1024) else {
            panic!("not ready");
        };
        assert_eq!(
            (request.method, request.target),
            (&b"POST"[..], &b"/a"[..])
        );
        assert_eq!((request.body, used), (&b"hi"[..], raw.len() - 3));
    }

    #[test]
    fn refuses_ambiguous_or_oversized_requests() {
        let twice = b"POST / HTTP/1.1\r\ncontent-length: 1\r\ncontent-length: 2\r\n\r\n";
        assert_eq!(status(twice), Some(400));
        let same = b"POST / HTTP/1.1\r\ncontent-length: 1\r\ncontent-length: 1\r\n\r\nx";
        assert_eq!(status(same), None);
        assert_eq!(
            status(b"POST / HTTP/1.1\r\ncontent-length: x\r\n\r\n"),
            Some(400)
        );
        assert_eq!(
            status(b"POST / HTTP/1.1\r\ncontent-length: 2000\r\n\r\n"),
            Some(413)
        );
        assert_eq!(
            status(
                b"POST / HTTP/1.1\r\ncontent-length: 5\r\ntransfer-encoding: chunked\r\n\r\n"
            ),
            Some(400)
        );
        assert_eq!(
            status(b"POST / HTTP/1.1\r\ntransfer-encoding: gzip\r\n\r\n"),
            Some(501)
        );
        assert_eq!(
            status(b"POST / HTTP/1.1\r\nexpect: unknown\r\n\r\n"),
            Some(417)
        );
        assert!(matches!(
            parse(
                b"POST / HTTP/1.1\r\ntransfer-encoding: chunked\r\n\r\n",
                1024
            ),
            Parsed::Stream(StreamHead {
                mode: StreamBodyMode::Chunked,
                ..
            })
        ));
        assert!(matches!(
            parse(
                b"POST / HTTP/1.1\r\ncontent-length: 70000\r\n\r\n",
                1024 * 1024
            ),
            Parsed::Stream(StreamHead {
                mode: StreamBodyMode::Fixed(70000),
                ..
            })
        ));
        assert_eq!(status(b"GARBAGE\r\n\r\n"), Some(400));
        assert_eq!(status(&vec![b'a'; MAX_HEAD + 1]), Some(431));
        assert_eq!(
            parse_reply_status(b"HTTP/1.1 400 Bad Request\r\n"),
            Some(400)
        );
        assert_eq!(parse_reply_status(b"HTTP/1.1 200 OK\r\n"), Some(200));
        assert_eq!(parse_reply_status(b"garbage"), None);
    }

    #[tokio::test]
    async fn body_wait_excludes_upload_time_but_keeps_exec_timeout() {
        let started = tokio::time::Instant::now();
        let timeout = Duration::from_millis(60);
        let tracker = BodyWaitTracker::new(started, timeout, Some(EPOCH_TICK));

        // Waiting on request-body data does not expire the execution timeout.
        let body_wait_fut = async {
            let _guard = tracker.enter();
            tokio::time::sleep(Duration::from_millis(120)).await;
            42u32
        };
        let mut pinned = std::pin::pin!(body_wait_fut);
        let result =
            await_guest_call(pinned.as_mut(), started, timeout, Some(&tracker))
                .await;
        assert_eq!(result, Ok(42));
        assert!(tracker.waited() >= Duration::from_millis(100));

        // A guest that never waits on the body still times out at `timeout`.
        let started2 = tokio::time::Instant::now();
        let tracker2 =
            BodyWaitTracker::new(started2, timeout, Some(EPOCH_TICK));
        let non_body_fut = tokio::time::sleep(Duration::from_millis(250));
        let mut pinned2 = std::pin::pin!(non_body_fut);
        let result2 = await_guest_call(
            pinned2.as_mut(),
            started2,
            timeout,
            Some(&tracker2),
        )
        .await;
        assert!(result2.is_err());
        assert!(started2.elapsed() < Duration::from_millis(200));
    }

    #[test]
    fn parses_tls_cli_and_env_and_rejects_half_configured() {
        let cli = Options::parse_from(vec![
            "--tls-cert".into(),
            "/etc/tls/cert.pem".into(),
            "--tls-key".into(),
            "/etc/tls/key.pem".into(),
            "--static".into(),
        ])
        .expect("valid tls cli");
        assert_eq!(
            cli.tls_cert.as_deref(),
            Some(Path::new("/etc/tls/cert.pem"))
        );
        assert_eq!(cli.tls_key.as_deref(), Some(Path::new("/etc/tls/key.pem")));

        let env = Options::parse_from_env_and_args(
            &[
                "LEAN_HOST_TLS_CERT=/run/secrets/tls.crt".into(),
                "LEAN_HOST_TLS_KEY=/run/secrets/tls.key".into(),
            ],
            vec!["--static".into()],
        )
        .expect("valid tls env");
        assert_eq!(
            env.tls_cert.as_deref(),
            Some(Path::new("/run/secrets/tls.crt"))
        );
        assert_eq!(
            env.tls_key.as_deref(),
            Some(Path::new("/run/secrets/tls.key"))
        );

        let err = Options::parse_from(vec![
            "--tls-cert".into(),
            "/etc/tls/cert.pem".into(),
            "--static".into(),
        ])
        .expect_err("cert without key must fail");
        assert!(err.to_string().contains("--tls-cert"), "got: {err}");

        let err = Options::parse_from_env_and_args(
            &["LEAN_HOST_TLS_KEY=/run/secrets/tls.key".into()],
            vec!["--static".into()],
        )
        .expect_err("key without cert must fail");
        assert!(err.to_string().contains("--tls-key"), "got: {err}");
    }

    fn tls_test_connector(
        cert_path: &Path,
        alpn: &[&[u8]],
    ) -> tokio_rustls::TlsConnector {
        use rustls_pki_types::CertificateDer;
        use rustls_pki_types::pem::PemObject;

        let mut roots = rustls::RootCertStore::empty();
        for der in
            CertificateDer::pem_file_iter(cert_path).expect("read test cert")
        {
            roots.add(der.expect("parse cert")).expect("add root");
        }
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut client_cfg =
            rustls::ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .expect("protocol versions")
                .with_root_certificates(roots)
                .with_no_client_auth();
        client_cfg.alpn_protocols =
            alpn.iter().map(|proto| proto.to_vec()).collect();
        tokio_rustls::TlsConnector::from(Arc::new(client_cfg))
    }

    async fn tls_roundtrip(
        stream: &mut tokio_rustls::client::TlsStream<TcpStream>,
        req: &[u8],
    ) -> String {
        use tokio::io::AsyncWriteExt;
        stream.write_all(req).await.expect("write tls req");
        stream.flush().await.expect("flush tls req");
        let mut buf = vec![0u8; 1024];
        let n = stream.read(&mut buf).await.expect("read tls resp");
        String::from_utf8(buf[..n].to_vec()).expect("utf8")
    }

    fn reserve_loopback_port() -> SocketAddr {
        let probe = std::net::TcpListener::bind("127.0.0.1:0")
            .expect("reserve loopback port");
        probe.local_addr().expect("local_addr")
    }

    #[tokio::test]
    async fn tls_serves_http11_keep_alive_head_chunked_and_cleartext_admin() {
        use rustls_pki_types::ServerName;
        use tokio::io::AsyncWriteExt;

        let cert = tls::tests::generate_ephemeral_cert("integration");
        let addr = reserve_loopback_port();
        let admin_addr = reserve_loopback_port();

        let options = Options {
            addr,
            admin_addr: Some(admin_addr),
            threads: 1,
            static_mode: true,
            read_timeout: Duration::from_millis(250),
            shutdown_timeout: Duration::from_secs(5),
            tls_cert: Some(cert.cert_path.clone()),
            tls_key: Some(cert.key_path.clone()),
            ..Options::default()
        };
        let state = RuntimeState::new(1, k8s::MetricsMode::Enabled);
        let server_state = Arc::clone(&state);
        let handle =
            std::thread::spawn(move || run_with_state(options, &server_state));
        while !state.is_ready() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        // 1. Stalled TCP connection that never starts a TLS handshake must
        //    time out cleanly without wedging the worker.
        let _stalled = TcpStream::connect(addr).await.expect("stalled connect");

        // 2. Plaintext HTTP sent to the TLS listener must not get HTTP/1.1.
        let mut plain = TcpStream::connect(addr).await.expect("plain connect");
        plain
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .expect("write plain");
        let mut raw = [0u8; 64];
        if let Ok(Ok(n)) =
            tokio::time::timeout(Duration::from_secs(1), plain.read(&mut raw))
                .await
        {
            assert!(!raw[..n].starts_with(b"HTTP/1.1"));
        }
        drop(plain);

        // 3. Valid TLS connection: verify ALPN http/1.1, GET, keep-alive HEAD,
        //    fixed POST, and chunked POST on the same connection.
        let connector = tls_test_connector(&cert.cert_path, &[b"http/1.1"]);
        let tcp = TcpStream::connect(addr).await.expect("tls tcp connect");
        let mut tls_stream = connector
            .connect(ServerName::try_from("localhost").expect("sni"), tcp)
            .await
            .expect("tls handshake");
        assert_eq!(
            tls_stream.get_ref().1.alpn_protocol(),
            Some(&b"http/1.1"[..]),
            "Phase 1 must negotiate http/1.1 ALPN"
        );

        let resp = tls_roundtrip(
            &mut tls_stream,
            b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert!(
            resp.starts_with("HTTP/1.1 200 OK")
                && resp.ends_with("Hello, World!")
        );

        let resp = tls_roundtrip(
            &mut tls_stream,
            b"HEAD / HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert!(
            resp.starts_with("HTTP/1.1 200 OK") && resp.ends_with("\r\n\r\n")
        );

        let resp = tls_roundtrip(
            &mut tls_stream,
            b"POST /echo HTTP/1.1\r\nHost: localhost\r\nContent-Length: 5\r\n\r\nhello",
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 200 OK"));

        let resp = tls_roundtrip(
            &mut tls_stream,
            b"POST /chunked HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n",
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 200 OK"));

        // 4. Admin listener stays cleartext HTTP/1.1.
        let mut admin =
            TcpStream::connect(admin_addr).await.expect("admin connect");
        admin
            .write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .expect("write admin");
        let mut buf = [0u8; 256];
        let n = admin.read(&mut buf).await.expect("read admin");
        assert!(buf[..n].starts_with(b"HTTP/1.1 200 OK"));

        // 5. Graceful drain exits cleanly even with an idle TLS connection open.
        state.begin_drain();
        drop(tls_stream);
        handle
            .join()
            .expect("server thread")
            .expect("clean TLS drain exit");
    }

    #[tokio::test]
    async fn tls_idle_expiry_sends_clean_close_notify() {
        use rustls_pki_types::ServerName;
        use tokio::io::AsyncWriteExt;

        let cert = tls::tests::generate_ephemeral_cert("close-notify");
        let addr = reserve_loopback_port();
        let options = Options {
            addr,
            threads: 1,
            static_mode: true,
            idle_timeout: Some(Duration::from_millis(80)),
            shutdown_timeout: Duration::from_secs(5),
            tls_cert: Some(cert.cert_path.clone()),
            tls_key: Some(cert.key_path.clone()),
            ..Options::default()
        };
        let state = RuntimeState::new(1, k8s::MetricsMode::Enabled);
        let server_state = Arc::clone(&state);
        let handle =
            std::thread::spawn(move || run_with_state(options, &server_state));
        while !state.is_ready() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        let connector = tls_test_connector(&cert.cert_path, &[b"http/1.1"]);
        let tcp = TcpStream::connect(addr).await.expect("tls tcp connect");
        let mut tls_stream = connector
            .connect(ServerName::try_from("localhost").expect("sni"), tcp)
            .await
            .expect("tls handshake");
        tls_stream
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .expect("write GET");
        tls_stream.flush().await.expect("flush GET");

        // Read until server-initiated idle close; rustls returns Ok(0) only
        // when the server sends a TLS close_notify alert (otherwise UnexpectedEof).
        let mut body = Vec::new();
        tokio::time::timeout(
            Duration::from_secs(2),
            tls_stream.read_to_end(&mut body),
        )
        .await
        .expect("idle close should not hang")
        .expect("clean TLS close_notify EOF");
        let text = String::from_utf8(body).expect("utf8");
        assert!(
            text.starts_with("HTTP/1.1 200 OK")
                && text.ends_with("Hello, World!")
        );

        state.begin_drain();
        handle
            .join()
            .expect("server thread")
            .expect("clean TLS drain exit");
    }

    #[tokio::test]
    async fn tls_queued_connection_completes_after_handshake_saturation() {
        use rustls_pki_types::ServerName;

        let cert = tls::tests::generate_ephemeral_cert("saturation");
        let acceptor = tls::load_acceptor(&cert.cert_path, &cert.key_path)
            .expect("load test acceptor");
        let addr = reserve_loopback_port();
        let listener = tokio::net::TcpListener::from_std(
            listener(addr).expect("bind listener"),
        )
        .expect("tokio listener");
        let state = RuntimeState::new(1, k8s::MetricsMode::Disabled);
        let options = Options {
            addr,
            threads: 1,
            static_mode: true,
            read_timeout: Duration::from_secs(2),
            ..Options::default()
        };
        let pool = Rc::new(Pool {
            routing: Routing::Single(TenantPool {
                lanes: vec![Lane {
                    engine: Engine::default(),
                    pre: None,
                    epoch: false,
                    idle: RefCell::new(Vec::new()),
                }],
                assets: Assets::default(),
                slots: Semaphore::new(1),
                stream_slots: Semaphore::new(1),
                max_memory: 0,
                env: Arc::from([]),
            }),
            options,
            client: reqwest::Client::new(),
            state: Arc::clone(&state),
            access_logger: None,
            alt_svc: None,
        });

        let local = tokio::task::LocalSet::new();
        local
            .run_until(async move {
                let server = tokio::task::spawn_local(accept_tls_loop(
                    listener,
                    Rc::clone(&pool),
                    acceptor,
                    1,
                    Rc::new(h2::ConnTracker::new()),
                ));

                // Occupy the single TLS handshake slot with a stalled TCP peer.
                let stalled =
                    TcpStream::connect(addr).await.expect("stalled connect");
                tokio::time::sleep(Duration::from_millis(25)).await;

                // Start a second HTTPS client while saturated; it must wait in
                // the kernel listen backlog rather than being accepted & dropped.
                let connector =
                    tls_test_connector(&cert.cert_path, &[b"http/1.1"]);
                let queued = tokio::spawn(async move {
                    let tcp =
                        TcpStream::connect(addr).await.expect("queued connect");
                    let mut tls_stream = connector
                        .connect(
                            ServerName::try_from("localhost").expect("sni"),
                            tcp,
                        )
                        .await
                        .expect("queued TLS handshake should succeed");
                    tls_roundtrip(
                        &mut tls_stream,
                        b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n",
                    )
                    .await
                });
                tokio::time::sleep(Duration::from_millis(25)).await;

                // Free the handshake slot; the queued client must complete.
                drop(stalled);
                let response =
                    tokio::time::timeout(Duration::from_secs(2), queued)
                        .await
                        .expect("queued client should not hang")
                        .expect("queued task join");
                assert!(
                    response.starts_with("HTTP/1.1 200 OK")
                        && response.ends_with("Hello, World!"),
                    "unexpected response: {response}"
                );

                state.begin_drain();
                tokio::time::timeout(Duration::from_secs(2), server)
                    .await
                    .expect("accept loop should exit on shutdown")
                    .expect("server join")
                    .expect("accept loop ok");
            })
            .await;
    }

    async fn read_h2_response(mut recv: ::h2::RecvStream) -> Vec<u8> {
        let mut out = Vec::new();
        while let Some(chunk) = recv.data().await {
            let chunk = chunk.expect("h2 data chunk");
            let len = chunk.len();
            out.extend_from_slice(&chunk);
            if len > 0 {
                let _ = recv.flow_control().release_capacity(len);
            }
        }
        out
    }

    #[tokio::test]
    async fn tls_h2_multiplexed_get_head_errors_and_graceful_drain() {
        use rustls_pki_types::ServerName;

        let cert = tls::tests::generate_ephemeral_cert("h2-mux");
        let addr = reserve_loopback_port();
        let options = Options {
            addr,
            threads: 1,
            static_mode: true,
            max_body: 64,
            shutdown_timeout: Duration::from_secs(5),
            tls_cert: Some(cert.cert_path.clone()),
            tls_key: Some(cert.key_path.clone()),
            ..Options::default()
        };
        let state = RuntimeState::new(1, k8s::MetricsMode::Enabled);
        let server_state = Arc::clone(&state);
        let handle =
            std::thread::spawn(move || run_with_state(options, &server_state));
        while !state.is_ready() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        let connector =
            tls_test_connector(&cert.cert_path, &[b"h2", b"http/1.1"]);
        let tcp = TcpStream::connect(addr).await.expect("h2 tcp connect");
        let tls_stream = connector
            .connect(ServerName::try_from("localhost").expect("sni"), tcp)
            .await
            .expect("h2 tls handshake");
        assert_eq!(
            tls_stream.get_ref().1.alpn_protocol(),
            Some(b"h2".as_slice()),
            "must negotiate h2 ALPN when client offers h2"
        );

        let (mut client, h2_conn) = ::h2::client::handshake(tls_stream)
            .await
            .expect("h2 client handshake");
        let conn_task = tokio::spawn(async move {
            let _ = h2_conn.await;
        });

        let get_req = http::Request::builder()
            .method(http::Method::GET)
            .uri("https://localhost/")
            .body(())
            .expect("get req");
        let head_req = http::Request::builder()
            .method(http::Method::HEAD)
            .uri("https://localhost/")
            .body(())
            .expect("head req");
        let (get_resp, _) = client.send_request(get_req, true).expect("get");
        let (head_resp, _) = client.send_request(head_req, true).expect("head");

        let (get_reply, head_reply) = tokio::join!(get_resp, head_resp);
        let get_reply = get_reply.expect("get response");
        assert_eq!(get_reply.status(), http::StatusCode::OK);
        assert!(!get_reply.headers().contains_key(http::header::CONNECTION));
        assert!(
            !get_reply
                .headers()
                .contains_key(http::header::TRANSFER_ENCODING)
        );
        let get_body = read_h2_response(get_reply.into_body()).await;
        assert_eq!(get_body, b"Hello, World!");

        let head_reply = head_reply.expect("head response");
        assert_eq!(head_reply.status(), http::StatusCode::OK);
        assert_eq!(
            head_reply.headers().get(http::header::CONTENT_LENGTH),
            Some(&http::HeaderValue::from_static("13"))
        );
        let head_body = read_h2_response(head_reply.into_body()).await;
        assert_eq!(head_body, b"");

        // Oversized content-length returns 413 cleanly over H2.
        let big_req = http::Request::builder()
            .method(http::Method::POST)
            .uri("https://localhost/upload")
            .header(http::header::CONTENT_LENGTH, "1024")
            .body(())
            .expect("big req");
        let (big_resp, _big_send) =
            client.send_request(big_req, false).expect("big");
        let big_reply = big_resp.await.expect("413 response");
        assert_eq!(big_reply.status(), http::StatusCode::PAYLOAD_TOO_LARGE);

        // Mismatched :authority and host returns 400 per RFC 9113.
        let bad_host = http::Request::builder()
            .method(http::Method::GET)
            .uri("https://localhost/")
            .header(http::header::HOST, "other.example")
            .body(())
            .expect("bad host req");
        let (bad_resp, _) = client.send_request(bad_host, true).expect("bad");
        let bad_res = bad_resp.await.expect("400 response");
        assert_eq!(bad_res.status(), http::StatusCode::BAD_REQUEST);

        state.begin_drain();
        drop(client);
        let _ = tokio::time::timeout(Duration::from_secs(2), conn_task).await;
        handle
            .join()
            .expect("server thread")
            .expect("clean H2 drain exit");
    }

    #[tokio::test]
    async fn tls_h2_multi_tenant_routes_via_authority() {
        use rustls_pki_types::ServerName;

        let dir = std::env::temp_dir()
            .join(format!("lean-host-h2-tenant-{}", std::process::id()));
        let alpha_dir = dir.join("alpha");
        let beta_dir = dir.join("beta");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&alpha_dir).expect("alpha dir");
        std::fs::create_dir_all(&beta_dir).expect("beta dir");
        std::fs::write(alpha_dir.join("hello.txt"), b"from-alpha")
            .expect("alpha file");
        std::fs::write(beta_dir.join("hello.txt"), b"from-beta")
            .expect("beta file");

        let cert = tls::tests::generate_ephemeral_cert("h2-tenant");
        let addr = reserve_loopback_port();
        let options = Options {
            addr,
            threads: 1,
            static_mode: false,
            tenants: vec![
                TenantConfig {
                    host: "alpha.example".into(),
                    module: "static".into(),
                    assets: vec![format!("/pkg={}", alpha_dir.display())],
                    instances_per_thread: None,
                    max_memory: None,
                    env: Vec::new(),
                    tls_cert: None,
                    tls_key: None,
                },
                TenantConfig {
                    host: "beta.example".into(),
                    module: "static".into(),
                    assets: vec![format!("/pkg={}", beta_dir.display())],
                    instances_per_thread: None,
                    max_memory: None,
                    env: Vec::new(),
                    tls_cert: None,
                    tls_key: None,
                },
            ],
            shutdown_timeout: Duration::from_secs(5),
            tls_cert: Some(cert.cert_path.clone()),
            tls_key: Some(cert.key_path.clone()),
            ..Options::default()
        };
        let state = RuntimeState::new(1, k8s::MetricsMode::Disabled);
        let server_state = Arc::clone(&state);
        let handle =
            std::thread::spawn(move || run_with_state(options, &server_state));
        while !state.is_ready() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        let connector = tls_test_connector(&cert.cert_path, &[b"h2"]);
        let tcp = TcpStream::connect(addr).await.expect("h2 tenant connect");
        let tls_stream = connector
            .connect(ServerName::try_from("localhost").expect("sni"), tcp)
            .await
            .expect("h2 tenant handshake");
        let (mut client, h2_conn) = ::h2::client::handshake(tls_stream)
            .await
            .expect("h2 client handshake");
        let conn_task = tokio::spawn(async move {
            let _ = h2_conn.await;
        });

        for (authority, expected_status, expected_body) in [
            (
                "alpha.example",
                http::StatusCode::OK,
                b"from-alpha".as_slice(),
            ),
            (
                "beta.example",
                http::StatusCode::OK,
                b"from-beta".as_slice(),
            ),
            (
                "unknown.example",
                http::StatusCode::NOT_FOUND,
                b"unknown tenant".as_slice(),
            ),
        ] {
            let req = http::Request::builder()
                .method(http::Method::GET)
                .uri(format!("https://{authority}/pkg/hello.txt"))
                .body(())
                .expect("tenant req");
            let (resp, _) = client.send_request(req, true).expect("send");
            let res = resp.await.expect("resp");
            assert_eq!(res.status(), expected_status, "authority={authority}");
            let body = read_h2_response(res.into_body()).await;
            assert_eq!(body, expected_body, "authority={authority}");
        }

        state.begin_drain();
        drop(client);
        let _ = tokio::time::timeout(Duration::from_secs(2), conn_task).await;
        handle
            .join()
            .expect("server thread")
            .expect("clean tenant drain");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn tls_h2_idle_expiry_closes_cleanly() {
        use rustls_pki_types::ServerName;

        let cert = tls::tests::generate_ephemeral_cert("h2-idle");
        let addr = reserve_loopback_port();
        let options = Options {
            addr,
            threads: 1,
            static_mode: true,
            idle_timeout: Some(Duration::from_millis(80)),
            shutdown_timeout: Duration::from_secs(5),
            tls_cert: Some(cert.cert_path.clone()),
            tls_key: Some(cert.key_path.clone()),
            ..Options::default()
        };
        let state = RuntimeState::new(1, k8s::MetricsMode::Disabled);
        let server_state = Arc::clone(&state);
        let handle =
            std::thread::spawn(move || run_with_state(options, &server_state));
        while !state.is_ready() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        let connector = tls_test_connector(&cert.cert_path, &[b"h2"]);
        let tcp = TcpStream::connect(addr).await.expect("h2 idle connect");
        let tls_stream = connector
            .connect(ServerName::try_from("localhost").expect("sni"), tcp)
            .await
            .expect("h2 idle handshake");
        let (mut client, h2_conn) = ::h2::client::handshake(tls_stream)
            .await
            .expect("h2 client handshake");
        let conn_task = tokio::spawn(h2_conn);

        let req = http::Request::builder()
            .method(http::Method::GET)
            .uri("https://localhost/")
            .body(())
            .expect("req");
        let (resp, _) = client.send_request(req, true).expect("send");
        let res = resp.await.expect("resp");
        assert_eq!(res.status(), http::StatusCode::OK);
        assert_eq!(read_h2_response(res.into_body()).await, b"Hello, World!");

        // Dropping client handle lets h2_conn observe server-initiated GOAWAY
        // once the 80 ms idle timeout expires.
        drop(client);
        let closed = tokio::time::timeout(Duration::from_secs(2), conn_task)
            .await
            .expect("H2 idle close should not hang")
            .expect("h2 conn join");
        assert!(
            closed.is_ok(),
            "expected clean H2 GOAWAY close, got {closed:?}"
        );

        state.begin_drain();
        handle
            .join()
            .expect("server thread")
            .expect("clean H2 idle drain");
    }

    #[tokio::test]
    async fn tls_h2_expect_continue_and_small_post_succeeds() {
        use rustls_pki_types::ServerName;

        let cert = tls::tests::generate_ephemeral_cert("h2-continue");
        let addr = reserve_loopback_port();
        let options = Options {
            addr,
            threads: 1,
            static_mode: true,
            read_timeout: Duration::from_secs(2),
            shutdown_timeout: Duration::from_secs(5),
            tls_cert: Some(cert.cert_path.clone()),
            tls_key: Some(cert.key_path.clone()),
            ..Options::default()
        };
        let state = RuntimeState::new(1, k8s::MetricsMode::Disabled);
        let server_state = Arc::clone(&state);
        let handle =
            std::thread::spawn(move || run_with_state(options, &server_state));
        while !state.is_ready() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        let connector = tls_test_connector(&cert.cert_path, &[b"h2"]);
        let tcp = TcpStream::connect(addr).await.expect("h2 continue connect");
        let tls_stream = connector
            .connect(ServerName::try_from("localhost").expect("sni"), tcp)
            .await
            .expect("h2 continue handshake");
        let (mut client, h2_conn) = ::h2::client::handshake(tls_stream)
            .await
            .expect("h2 client handshake");
        let conn_task = tokio::spawn(h2_conn);

        // Small fixed-length POST with Expect: 100-continue must buffer
        // without consuming a streaming slot and complete cleanly.
        let req = http::Request::builder()
            .method(http::Method::POST)
            .uri("https://localhost/")
            .header(http::header::CONTENT_LENGTH, "5")
            .header(http::header::EXPECT, "100-continue")
            .body(())
            .expect("continue req");
        let (resp, mut send_body) =
            client.send_request(req, false).expect("send continue req");
        send_body
            .send_data(bytes::Bytes::from_static(b"hello"), true)
            .expect("send body");
        let reply = resp.await.expect("continue reply");
        assert_eq!(reply.status(), http::StatusCode::OK);
        assert_eq!(read_h2_response(reply.into_body()).await, b"Hello, World!");

        // Drain while the H2 connection is open; server sends GOAWAY and
        // worker waits for H2 connection close before exiting.
        state.begin_drain();
        let closed = tokio::time::timeout(Duration::from_secs(2), conn_task)
            .await
            .expect("H2 drain close should not hang")
            .expect("h2 conn join");
        drop(client);
        assert!(closed.is_ok(), "expected clean H2 drain, got {closed:?}");
        handle
            .join()
            .expect("server thread")
            .expect("clean H2 drain exit");
    }

    #[test]
    fn parses_env_compress_and_rejects_host_control_env_pass() {
        let envs = vec![
            "LEAN_HOST_ENV=APP_ENV=prod;DATABASE_URL=https://db.example"
                .to_owned(),
            "LEAN_HOST_ENV_PASS=API_KEY".to_owned(),
            "API_KEY=secret-123".to_owned(),
            "UNLISTED_SECRET=must-not-leak".to_owned(),
            "LEAN_HOST_COMPRESS=true".to_owned(),
        ];
        let options = Options::parse_from_env_and_args(
            &envs,
            vec![
                "--env".into(),
                "APP_ENV=staging".into(),
                "--env".into(),
                "EXTRA=ok".into(),
                "--static".into(),
            ],
        )
        .expect("valid env + compress options");
        assert!(options.compress);
        assert_eq!(
            options.env,
            vec![
                ("APP_ENV".to_owned(), "staging".to_owned()),
                ("DATABASE_URL".to_owned(), "https://db.example".to_owned()),
                ("API_KEY".to_owned(), "secret-123".to_owned()),
                ("EXTRA".to_owned(), "ok".to_owned()),
            ]
        );
        assert!(
            !options.env.iter().any(|(k, _)| k == "UNLISTED_SECRET"),
            "host env vars not in allowlist must never leak"
        );

        let err = Options::parse_from_env_and_args(
            &["LEAN_HOST_THREADS=2".to_owned()],
            vec!["--env-pass".into(), "LEAN_HOST_THREADS".into()],
        )
        .expect_err("passing LEAN_HOST_* control var to guest must fail");
        assert!(err.to_string().contains("LEAN_HOST_THREADS"));

        let tenant = tenant::parse_tenant_spec(
            "app.local=app.wasm,env=TENANT_ID=alpha,env=APP_ENV=tenant-a",
        )
        .expect("tenant env");
        let merged = merge_tenant_env(&options.env, &tenant.env);
        assert!(merged.contains(&("TENANT_ID".to_owned(), "alpha".to_owned())));
        assert!(
            merged.contains(&("APP_ENV".to_owned(), "tenant-a".to_owned()))
        );
        assert!(
            merged.contains(&("API_KEY".to_owned(), "secret-123".to_owned()))
        );
    }

    fn first_cert_der(path: &std::path::Path) -> Vec<u8> {
        use rustls_pki_types::pem::PemObject;
        rustls_pki_types::CertificateDer::pem_file_iter(path)
            .expect("read cert")
            .next()
            .expect("one cert")
            .expect("parse cert")
            .as_ref()
            .to_vec()
    }

    fn peer_cert_for_sni(addr: SocketAddr, sni: &str) -> Vec<u8> {
        use rustls_pki_types::pem::PemObject;
        let output = std::process::Command::new("openssl")
            .args([
                "s_client",
                "-connect",
                &addr.to_string(),
                "-servername",
                sni,
            ])
            .stdin(std::process::Stdio::null())
            .output()
            .expect("run openssl s_client");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let start = stdout
            .find("-----BEGIN CERTIFICATE-----")
            .expect("cert begin in s_client output");
        let end = stdout
            .find("-----END CERTIFICATE-----")
            .expect("cert end in s_client output")
            + "-----END CERTIFICATE-----".len();
        rustls_pki_types::CertificateDer::from_pem_slice(
            stdout[start..end].as_bytes(),
        )
        .expect("parse presented cert")
        .as_ref()
        .to_vec()
    }

    fn https_get_with_sni(addr: SocketAddr, sni: &str) -> String {
        let resolve = format!("{sni}:{}:127.0.0.1", addr.port());
        let url = format!("https://{sni}:{}/", addr.port());
        let out = std::process::Command::new("curl")
            .args([
                "-sSk",
                "--http1.1",
                "-i",
                "--max-time",
                "5",
                "--resolve",
                &resolve,
                &url,
            ])
            .output()
            .expect("invoke curl for HTTPS SNI request");
        assert!(
            out.status.success(),
            "curl failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    #[test]
    fn tls_sni_selects_per_tenant_cert_and_auto_reloads_on_rotation() {
        let default_cert = tls::tests::generate_ephemeral_cert("live-default");
        let alpha_v1 = tls::tests::generate_ephemeral_cert_for_host(
            "live-alpha-v1",
            "alpha.example",
        );
        let alpha_v2 = tls::tests::generate_ephemeral_cert_for_host(
            "live-alpha-v2",
            "alpha.example",
        );
        let beta_cert = tls::tests::generate_ephemeral_cert_for_host(
            "live-beta",
            "beta.example",
        );

        let probe =
            std::net::TcpListener::bind("127.0.0.1:0").expect("bind probe");
        let addr = probe.local_addr().expect("probe addr");
        drop(probe);

        let options = Options {
            addr,
            threads: 1,
            static_mode: false,
            tenants: vec![
                TenantConfig {
                    host: "alpha.example.".into(),
                    module: "static".into(),
                    assets: Vec::new(),
                    instances_per_thread: None,
                    max_memory: None,
                    env: Vec::new(),
                    tls_cert: Some(alpha_v1.cert_path.clone()),
                    tls_key: Some(alpha_v1.key_path.clone()),
                },
                TenantConfig {
                    host: "beta.example".into(),
                    module: "static".into(),
                    assets: Vec::new(),
                    instances_per_thread: None,
                    max_memory: None,
                    env: Vec::new(),
                    tls_cert: Some(beta_cert.cert_path.clone()),
                    tls_key: Some(beta_cert.key_path.clone()),
                },
            ],
            shutdown_timeout: Duration::from_secs(5),
            tls_cert: Some(default_cert.cert_path.clone()),
            tls_key: Some(default_cert.key_path.clone()),
            tls_reload_interval: Some(Duration::from_millis(100)),
            ..Options::default()
        };
        let state = RuntimeState::new(1, k8s::MetricsMode::Enabled);
        let server_state = Arc::clone(&state);
        let handle =
            std::thread::spawn(move || run_with_state(options, &server_state));

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !state.is_ready() {
            assert!(
                std::time::Instant::now() < deadline,
                "TLS SNI server did not become ready"
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        let alpha_v1_der = first_cert_der(&alpha_v1.cert_path);
        let alpha_v2_der = first_cert_der(&alpha_v2.cert_path);
        let beta_der = first_cert_der(&beta_cert.cert_path);

        assert_eq!(peer_cert_for_sni(addr, "alpha.example"), alpha_v1_der);
        assert_eq!(peer_cert_for_sni(addr, "beta.example"), beta_der);

        // Verify HTTPS HTTP/1.1 request to dotless `alpha.example` routes to
        // the `alpha.example.` tenant (200 OK, not 404 unknown tenant).
        let resp_str = https_get_with_sni(addr, "alpha.example");
        assert!(
            resp_str.starts_with("HTTP/1.1 200 OK\r\n"),
            "expected 200 OK for alpha.example over TLS, got: {resp_str:?}"
        );

        // Rotate alpha's cert+key on disk and wait for the 100ms auto-reloader.
        std::fs::copy(&alpha_v2.cert_path, &alpha_v1.cert_path)
            .expect("rotate alpha cert");
        std::fs::copy(&alpha_v2.key_path, &alpha_v1.key_path)
            .expect("rotate alpha key");
        let reload_deadline =
            std::time::Instant::now() + Duration::from_secs(3);
        while !state
            .render_prometheus()
            .contains("lean_host_tls_cert_reloads_total{result=\"ok\"} 1")
        {
            assert!(
                std::time::Instant::now() < reload_deadline,
                "auto-reload did not observe rotated cert: {}",
                state.render_prometheus()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(peer_cert_for_sni(addr, "alpha.example"), alpha_v2_der);
        assert_eq!(peer_cert_for_sni(addr, "beta.example"), beta_der);

        state.begin_drain();
        handle
            .join()
            .expect("server thread")
            .expect("clean TLS SNI exit");
    }

    #[test]
    fn http3_cli_and_env_parsing_and_tls_requirement() {
        let env_opts = Options::parse_from_env_and_args(
            &[
                "LEAN_HOST_HTTP3=true".to_owned(),
                "LEAN_HOST_HTTP3_ALT_SVC_PORT=443".to_owned(),
            ],
            vec!["--static".to_owned()],
        )
        .expect("parse LEAN_HOST_HTTP3");
        assert!(env_opts.http3);
        assert_eq!(env_opts.http3_alt_svc_port, Some(443));

        let cli_opts = Options::parse_from(vec![
            "--static".to_owned(),
            "--http3".to_owned(),
            "--http3-alt-svc-port".to_owned(),
            "8443".to_owned(),
        ])
        .expect("parse --http3");
        assert!(cli_opts.http3);
        assert_eq!(cli_opts.http3_alt_svc_port, Some(8443));

        assert!(
            Options::parse_from(vec![
                "--static".to_owned(),
                "--http3-alt-svc-port".to_owned(),
                "0".to_owned(),
            ])
            .is_err(),
            "port 0 must be rejected"
        );

        let Err(err) = load_tls_bundle(&cli_opts) else {
            panic!("--http3 without TLS must fail");
        };
        assert!(
            err.to_string().contains("--http3 requires TLS"),
            "unexpected error: {err}"
        );
    }

    async fn h3_connect(
        addr: SocketAddr,
        server_name: &str,
        cert_path: &Path,
    ) -> (
        quinn::Endpoint,
        ::h3::client::SendRequest<h3_quinn::OpenStreams, bytes::Bytes>,
    ) {
        use rustls_pki_types::pem::PemObject;
        let mut roots = rustls::RootCertStore::empty();
        for cert in rustls_pki_types::CertificateDer::pem_file_iter(cert_path)
            .expect("read cert")
        {
            roots.add(cert.expect("parse cert")).expect("add root cert");
        }
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut tls = rustls::ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .expect("tls 1.3")
            .with_root_certificates(roots)
            .with_no_client_auth();
        tls.alpn_protocols = vec![b"h3".to_vec()];
        let quic_crypto =
            quinn::crypto::rustls::QuicClientConfig::try_from(tls)
                .expect("quic client crypto");
        let client_cfg = quinn::ClientConfig::new(Arc::new(quic_crypto));
        let mut endpoint =
            quinn::Endpoint::client("127.0.0.1:0".parse().expect("loopback"))
                .expect("client udp endpoint");
        endpoint.set_default_client_config(client_cfg);
        let conn = endpoint
            .connect(addr, server_name)
            .expect("start quic connect")
            .await
            .expect("quic handshake");
        let (mut driver, send_req) =
            ::h3::client::new(h3_quinn::Connection::new(conn))
                .await
                .expect("h3 client");
        tokio::spawn(async move {
            let _ = std::future::poll_fn(|cx| driver.poll_close(cx)).await;
        });
        (endpoint, send_req)
    }

    async fn h3_request(
        send_req: &mut ::h3::client::SendRequest<
            h3_quinn::OpenStreams,
            bytes::Bytes,
        >,
        method: http::Method,
        uri: &str,
        body: Option<&[u8]>,
    ) -> (http::StatusCode, http::HeaderMap, Vec<u8>) {
        use bytes::Buf;
        let mut builder = http::Request::builder().method(method).uri(uri);
        if let Some(payload) = body {
            builder = builder.header(
                http::header::CONTENT_LENGTH,
                payload.len().to_string(),
            );
        }
        let req = builder.body(()).expect("build h3 request");
        let mut stream =
            send_req.send_request(req).await.expect("send h3 request");
        if let Some(payload) = body {
            stream
                .send_data(bytes::Bytes::copy_from_slice(payload))
                .await
                .expect("send h3 body");
        }
        stream.finish().await.expect("finish h3 request");
        let resp = stream.recv_response().await.expect("recv h3 response");
        let status = resp.status();
        let headers = resp.headers().clone();
        let mut out = Vec::new();
        while let Some(mut chunk) =
            stream.recv_data().await.expect("recv h3 data")
        {
            let bytes = chunk.copy_to_bytes(chunk.remaining());
            out.extend_from_slice(&bytes);
        }
        (status, headers, out)
    }

    async fn assert_h3_roundtrips(
        addr: SocketAddr,
        server_name: &str,
        cert_path: &Path,
    ) {
        let (_ep, mut client) = h3_connect(addr, server_name, cert_path).await;

        let (status, headers, body) = h3_request(
            &mut client,
            http::Method::GET,
            &format!("https://{server_name}/"),
            None,
        )
        .await;
        assert_eq!(status, http::StatusCode::OK);
        assert_eq!(body, b"Hello, World!");
        assert!(
            !headers.contains_key("alt-svc"),
            "HTTP/3 responses must not advertise Alt-Svc"
        );

        let (status, headers, body) = h3_request(
            &mut client,
            http::Method::HEAD,
            &format!("https://{server_name}/"),
            None,
        )
        .await;
        assert_eq!(status, http::StatusCode::OK);
        assert_eq!(body, b"");
        assert_eq!(
            headers
                .get(http::header::CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok()),
            Some("13")
        );

        let (status, _headers, body) = h3_request(
            &mut client,
            http::Method::POST,
            &format!("https://{server_name}/submit"),
            Some(b"hello-h3"),
        )
        .await;
        assert_eq!(status, http::StatusCode::OK);
        assert_eq!(body, b"Hello, World!");

        let mut c1 = client.clone();
        let mut c2 = client.clone();
        let u1 = format!("https://{server_name}/one");
        let u2 = format!("https://{server_name}/two");
        let (r1, r2) = tokio::join!(
            h3_request(&mut c1, http::Method::GET, &u1, None),
            h3_request(&mut c2, http::Method::GET, &u2, None),
        );
        assert_eq!(r1.0, http::StatusCode::OK);
        assert_eq!(r2.0, http::StatusCode::OK);
    }

    #[test]
    fn http3_serves_multiplexed_get_head_post_alt_svc_sni_and_drains() {
        let cert = tls::tests::generate_ephemeral_cert("h3-default");
        let tenant_cert = tls::tests::generate_ephemeral_cert_for_host(
            "h3-alpha",
            "alpha.example",
        );
        let probe =
            std::net::TcpListener::bind("127.0.0.1:0").expect("bind probe");
        let addr = probe.local_addr().expect("probe addr");
        drop(probe);
        let options = Options {
            addr,
            threads: 1,
            static_mode: true,
            http3: true,
            tenants: vec![TenantConfig {
                host: "alpha.example".into(),
                module: "static".into(),
                assets: Vec::new(),
                instances_per_thread: None,
                max_memory: None,
                env: Vec::new(),
                tls_cert: Some(tenant_cert.cert_path.clone()),
                tls_key: Some(tenant_cert.key_path.clone()),
            }],
            shutdown_timeout: Duration::from_secs(5),
            tls_cert: Some(cert.cert_path.clone()),
            tls_key: Some(cert.key_path.clone()),
            ..Options::default()
        };
        let state = RuntimeState::new(1, k8s::MetricsMode::Enabled);
        let server_state = Arc::clone(&state);
        let handle =
            std::thread::spawn(move || run_with_state(options, &server_state));

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !state.is_ready() {
            assert!(
                std::time::Instant::now() < deadline,
                "HTTP/3 server did not become ready"
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        // TCP HTTPS response advertises Alt-Svc for HTTP/3 on the same port.
        let tcp_resp = https_get_with_sni(addr, "alpha.example");
        let expected_alt =
            format!("alt-svc: h3=\":{}\"; ma=86400", addr.port());
        assert!(
            tcp_resp.starts_with("HTTP/1.1 200 OK\r\n")
                && tcp_resp.to_ascii_lowercase().contains(&expected_alt),
            "expected 200 OK with {expected_alt:?} on TCP HTTPS, got: {tcp_resp:?}"
        );

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio test rt");
        rt.block_on(assert_h3_roundtrips(
            addr,
            "alpha.example",
            &tenant_cert.cert_path,
        ));

        let metrics = state.render_prometheus();
        assert!(
            metrics.contains(
                "lean_host_requests_by_protocol_total{protocol=\"h3\"} 5"
            ),
            "expected 5 h3 requests in metrics, got:\n{metrics}"
        );

        state.begin_drain();
        handle
            .join()
            .expect("server thread")
            .expect("clean HTTP/3 exit");
    }

    #[test]
    fn http3_expect_continue_and_absolute_read_deadline() {
        let cert = tls::tests::generate_ephemeral_cert("h3-continue");
        let probe = std::net::TcpListener::bind("127.0.0.1:0")
            .expect("bind probe port");
        let addr = probe.local_addr().expect("probe addr");
        drop(probe);

        let options = Options {
            addr,
            threads: 1,
            static_mode: true,
            http3: true,
            read_timeout: Duration::from_millis(300),
            shutdown_timeout: Duration::from_secs(2),
            tls_cert: Some(cert.cert_path.clone()),
            tls_key: Some(cert.key_path.clone()),
            ..Options::default()
        };
        let state = RuntimeState::new(1, k8s::MetricsMode::Enabled);
        let server_state = Arc::clone(&state);
        let handle =
            std::thread::spawn(move || run_with_state(options, &server_state));

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !state.is_ready() {
            assert!(
                std::time::Instant::now() < deadline,
                "HTTP/3 server did not become ready"
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio test rt");
        rt.block_on(async {
            let (_ep, mut send_req) =
                h3_connect(addr, "localhost", &cert.cert_path).await;

            // 1. Expect: 100-continue — wait for 100 Continue before sending body.
            let req = http::Request::builder()
                .method(http::Method::POST)
                .uri("https://localhost/upload")
                .header(http::header::EXPECT, "100-continue")
                .header(http::header::CONTENT_LENGTH, "5")
                .body(())
                .expect("build expect-continue req");
            let mut stream = send_req
                .send_request(req)
                .await
                .expect("send expect-continue headers");
            // Wait for interim 100 Continue response before writing body.
            let interim = tokio::time::timeout(
                Duration::from_millis(250),
                stream.recv_response(),
            )
            .await
            .expect("timed out waiting for 100 Continue")
            .expect("recv 100 Continue");
            assert_eq!(interim.status(), http::StatusCode::CONTINUE);
            stream
                .send_data(bytes::Bytes::from_static(b"hello"))
                .await
                .expect("send body after 100 Continue");
            stream.finish().await.expect("finish body");
            let final_resp = stream
                .recv_response()
                .await
                .expect("recv final 200 after 100 Continue");
            assert_eq!(final_resp.status(), http::StatusCode::OK);

            // 2. Absolute upload read deadline — slow chunks spaced past
            //    read_timeout (300 ms) must return 408 rather than renewing.
            let slow_req = http::Request::builder()
                .method(http::Method::POST)
                .uri("https://localhost/slow")
                .header(http::header::CONTENT_LENGTH, "10")
                .body(())
                .expect("build slow req");
            let mut slow_stream = send_req
                .send_request(slow_req)
                .await
                .expect("send slow req");
            for _ in 0..4 {
                if slow_stream
                    .send_data(bytes::Bytes::from_static(b"ab"))
                    .await
                    .is_err()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(120)).await;
            }
            let slow_resp = slow_stream
                .recv_response()
                .await
                .expect("recv 408 on slow upload");
            assert_eq!(slow_resp.status(), http::StatusCode::REQUEST_TIMEOUT);
        });

        state.begin_drain();
        handle
            .join()
            .expect("server thread")
            .expect("clean HTTP/3 exit");
    }
}
