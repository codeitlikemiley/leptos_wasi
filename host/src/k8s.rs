//! Kubernetes lifecycle, health/readiness probes, Prometheus metrics, and
//! cgroup-aware thread sizing for `lean-wasmtime-host`.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, Semaphore};

const MAX_ADMIN_CONNECTIONS: usize = 64;
const MAX_ADMIN_CONNECTIONS_PER_IP: usize = 8;
const ADMIN_IO_TIMEOUT: Duration = Duration::from_secs(2);

const HISTOGRAM_BOUNDS_US: [u64; 12] = [
    500, 1_000, 2_500, 5_000, 10_000, 25_000, 50_000, 100_000, 250_000,
    500_000, 1_000_000, 5_000_000,
];
const HISTOGRAM_LABELS: [&str; 12] = [
    "0.0005", "0.001", "0.0025", "0.005", "0.01", "0.025", "0.05", "0.1",
    "0.25", "0.5", "1", "5",
];

/// Format for optional per-request access logs written to `stderr`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum LogFormat {
    /// Disable access logging (zero overhead on the request path).
    #[default]
    Off,
    /// Emit one structured JSON line per completed request (including
    /// `traceparent` when present on the request).
    Json,
}

/// Whether Prometheus counters (`requests_total`, `responses_5xx_total`) are
/// tracked per request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum MetricsMode {
    /// Skip request/error counter updates (zero atomic overhead on benchmarks).
    Disabled,
    /// Record request and 5xx counters for `/metrics`.
    Enabled,
}

/// Transport protocol label for Prometheus protocol counters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RequestProtocol {
    Http1,
    Https1,
    H2,
    H3,
}

/// Shared runtime health, graceful-shutdown state, and Prometheus metrics.
#[derive(Debug)]
pub struct RuntimeState {
    ready: AtomicBool,
    draining: AtomicBool,
    finished: AtomicBool,
    in_flight: AtomicUsize,
    streaming_uploads_active: AtomicUsize,
    requests_total: AtomicU64,
    requests_http1: AtomicU64,
    requests_https1: AtomicU64,
    requests_h2: AtomicU64,
    requests_h3: AtomicU64,
    compressed_br: AtomicU64,
    compressed_gzip: AtomicU64,
    tls_reloads_ok: AtomicU64,
    tls_reloads_err: AtomicU64,
    tls_last_reload_ts: AtomicU64,
    responses_4xx: AtomicU64,
    responses_5xx: AtomicU64,
    access_logs_dropped: AtomicU64,
    duration_buckets: [AtomicU64; 13],
    duration_sum_us: AtomicU64,
    duration_count: AtomicU64,
    worker_threads: usize,
    track_metrics: bool,
    shutdown: Notify,
    drained: Notify,
    finished_notify: Notify,
}

impl RuntimeState {
    /// Creates a new runtime state with `ready = false` until workers bind.
    pub fn new(worker_threads: usize, metrics: MetricsMode) -> Arc<Self> {
        Arc::new(Self {
            ready: AtomicBool::new(false),
            draining: AtomicBool::new(false),
            finished: AtomicBool::new(false),
            in_flight: AtomicUsize::new(0),
            streaming_uploads_active: AtomicUsize::new(0),
            requests_total: AtomicU64::new(0),
            requests_http1: AtomicU64::new(0),
            requests_https1: AtomicU64::new(0),
            requests_h2: AtomicU64::new(0),
            requests_h3: AtomicU64::new(0),
            compressed_br: AtomicU64::new(0),
            compressed_gzip: AtomicU64::new(0),
            tls_reloads_ok: AtomicU64::new(0),
            tls_reloads_err: AtomicU64::new(0),
            tls_last_reload_ts: AtomicU64::new(0),
            responses_4xx: AtomicU64::new(0),
            responses_5xx: AtomicU64::new(0),
            access_logs_dropped: AtomicU64::new(0),
            duration_buckets: std::array::from_fn(|_| AtomicU64::new(0)),
            duration_sum_us: AtomicU64::new(0),
            duration_count: AtomicU64::new(0),
            worker_threads,
            track_metrics: metrics == MetricsMode::Enabled,
            shutdown: Notify::new(),
            drained: Notify::new(),
            finished_notify: Notify::new(),
        })
    }

    /// Returns whether per-request Prometheus metrics are enabled.
    pub(crate) fn tracks_metrics(&self) -> bool {
        self.track_metrics
    }

    /// Marks the server ready to receive Kubernetes traffic (`/readyz` = 200).
    pub fn set_ready(&self) {
        self.ready.store(true, Ordering::Release);
    }

    /// Returns whether the server is ready and not draining.
    pub fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
            && !self.draining.load(Ordering::Acquire)
    }

    /// Returns whether graceful shutdown has started.
    pub fn is_draining(&self) -> bool {
        self.draining.load(Ordering::Acquire)
    }

    /// Returns whether all worker threads have finished shutting down.
    pub fn is_finished(&self) -> bool {
        self.finished.load(Ordering::Acquire)
    }

    /// Marks all workers finished, allowing epoch tickers and the admin server
    /// to exit cleanly after graceful drain completes.
    pub fn mark_finished(&self) {
        if !self.finished.swap(true, Ordering::AcqRel) {
            self.finished_notify.notify_waiters();
        }
    }

    /// Waits until all workers have finished shutting down.
    pub async fn notified_finished(&self) {
        let notified = self.finished_notify.notified();
        if self.is_finished() {
            return;
        }
        notified.await;
    }

    /// Initiates graceful shutdown: flips `/readyz` to 503 and wakes workers.
    pub fn begin_drain(&self) {
        if !self.draining.swap(true, Ordering::AcqRel) {
            self.shutdown.notify_waiters();
            if self.in_flight.load(Ordering::Acquire) == 0 {
                self.drained.notify_waiters();
            }
        }
    }

    /// Waits until graceful shutdown is requested.
    pub async fn notified_shutdown(&self) {
        let notified = self.shutdown.notified();
        if self.is_draining() {
            return;
        }
        notified.await;
    }

    /// Waits until all in-flight requests finish or `timeout` elapses.
    ///
    /// Returns the number of requests still in flight (`0` on clean drain).
    pub async fn wait_drained(&self, timeout: Duration) -> usize {
        let _ = tokio::time::timeout(timeout, async {
            loop {
                let notified = self.drained.notified();
                if self.in_flight.load(Ordering::Acquire) == 0 {
                    return;
                }
                notified.await;
            }
        })
        .await;
        self.in_flight.load(Ordering::Acquire)
    }

    /// Tracks one active request (from first received bytes through response
    /// completion); decrements `in_flight` on drop.
    pub(crate) fn track_in_flight(self: &Arc<Self>) -> InFlightGuard {
        self.in_flight.fetch_add(1, Ordering::Relaxed);
        InFlightGuard {
            state: Arc::clone(self),
        }
    }

    /// Tracks one active streaming upload; decrements on drop.
    pub(crate) fn track_streaming_upload(
        self: &Arc<Self>,
    ) -> Option<StreamingUploadGuard> {
        if !self.track_metrics {
            return None;
        }
        self.streaming_uploads_active
            .fetch_add(1, Ordering::Relaxed);
        Some(StreamingUploadGuard {
            state: Arc::clone(self),
        })
    }

    /// Records one dispatched HTTP request with its transport protocol when
    /// Prometheus metrics are enabled.
    pub(crate) fn record_request_protocol(&self, protocol: RequestProtocol) {
        if !self.track_metrics {
            return;
        }
        self.requests_total.fetch_add(1, Ordering::Relaxed);
        match protocol {
            RequestProtocol::Http1 => {
                self.requests_http1.fetch_add(1, Ordering::Relaxed);
            }
            RequestProtocol::Https1 => {
                self.requests_https1.fetch_add(1, Ordering::Relaxed);
            }
            RequestProtocol::H2 => {
                self.requests_h2.fetch_add(1, Ordering::Relaxed);
            }
            RequestProtocol::H3 => {
                self.requests_h3.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Records one dynamically compressed response (`br` or `gzip`) when
    /// Prometheus metrics are enabled.
    pub(crate) fn record_compression(
        &self,
        encoding: crate::compress::Encoding,
    ) {
        if !self.track_metrics {
            return;
        }
        match encoding {
            crate::compress::Encoding::Brotli => {
                self.compressed_br.fetch_add(1, Ordering::Relaxed);
            }
            crate::compress::Encoding::Gzip => {
                self.compressed_gzip.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Records a successful TLS certificate reload and updates the last reload
    /// Unix timestamp.
    pub(crate) fn record_tls_reload_ok(&self) {
        self.tls_reloads_ok.fetch_add(1, Ordering::Relaxed);
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        self.tls_last_reload_ts.store(ts, Ordering::Relaxed);
    }

    /// Records a failed TLS certificate reload attempt.
    pub(crate) fn record_tls_reload_error(&self) {
        self.tls_reloads_err.fetch_add(1, Ordering::Relaxed);
    }

    /// Records a 4xx or 5xx response status when Prometheus metrics are enabled.
    pub(crate) fn record_status(&self, status: u16) {
        if !self.track_metrics {
            return;
        }
        match status {
            400..=499 => {
                self.responses_4xx.fetch_add(1, Ordering::Relaxed);
            }
            500..=599 => {
                self.responses_5xx.fetch_add(1, Ordering::Relaxed);
            }
            _ => {}
        }
    }

    /// Records a 5xx response when Prometheus metrics are enabled.
    pub(crate) fn record_5xx(&self) {
        if self.track_metrics {
            self.responses_5xx.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Records one completed request duration into the lock-free histogram.
    pub(crate) fn record_duration(&self, elapsed: Duration) {
        if !self.track_metrics {
            return;
        }
        let us = u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX);
        let idx = HISTOGRAM_BOUNDS_US
            .iter()
            .position(|&bound| us <= bound)
            .unwrap_or(HISTOGRAM_BOUNDS_US.len());
        self.duration_buckets[idx].fetch_add(1, Ordering::Relaxed);
        self.duration_sum_us.fetch_add(us, Ordering::Relaxed);
        self.duration_count.fetch_add(1, Ordering::Relaxed);
    }

    /// Records a dropped access-log line (when the bounded log queue is full).
    pub(crate) fn record_access_log_dropped(&self) {
        self.access_logs_dropped.fetch_add(1, Ordering::Relaxed);
    }

    /// Formats metrics in Prometheus text exposition format (version 0.0.4).
    pub fn render_prometheus(&self) -> String {
        let ready = u8::from(self.is_ready());
        let draining = u8::from(self.is_draining());
        let in_flight = self.in_flight.load(Ordering::Relaxed);
        let streaming_uploads =
            self.streaming_uploads_active.load(Ordering::Relaxed);
        let requests = self.requests_total.load(Ordering::Relaxed);
        let plain_h1 = self.requests_http1.load(Ordering::Relaxed);
        let tls_h1 = self.requests_https1.load(Ordering::Relaxed);
        let tls_h2 = self.requests_h2.load(Ordering::Relaxed);
        let tls_h3 = self.requests_h3.load(Ordering::Relaxed);
        let comp_br = self.compressed_br.load(Ordering::Relaxed);
        let comp_gzip = self.compressed_gzip.load(Ordering::Relaxed);
        let tls_ok = self.tls_reloads_ok.load(Ordering::Relaxed);
        let tls_err = self.tls_reloads_err.load(Ordering::Relaxed);
        let tls_ts = self.tls_last_reload_ts.load(Ordering::Relaxed);
        let errors_4xx = self.responses_4xx.load(Ordering::Relaxed);
        let errors_5xx = self.responses_5xx.load(Ordering::Relaxed);
        let logs_dropped = self.access_logs_dropped.load(Ordering::Relaxed);
        let mut out = String::with_capacity(2048);
        let _ = writeln!(
            out,
            "# HELP lean_host_ready Whether the host is ready to serve traffic (1 = ready, 0 = not ready).\n\
             # TYPE lean_host_ready gauge\n\
             lean_host_ready {ready}\n\
             # HELP lean_host_draining Whether graceful shutdown drain is active (1 = draining, 0 = normal).\n\
             # TYPE lean_host_draining gauge\n\
             lean_host_draining {draining}\n\
             # HELP lean_host_in_flight_requests Number of HTTP requests currently in flight.\n\
             # TYPE lean_host_in_flight_requests gauge\n\
             lean_host_in_flight_requests {in_flight}\n\
             # HELP lean_host_streaming_uploads_active Number of chunked or large streaming request uploads currently active.\n\
             # TYPE lean_host_streaming_uploads_active gauge\n\
             lean_host_streaming_uploads_active {streaming_uploads}\n\
             # HELP lean_host_requests_total Total HTTP requests handled since startup.\n\
             # TYPE lean_host_requests_total counter\n\
             lean_host_requests_total {requests}\n\
             # HELP lean_host_requests_by_protocol_total Total HTTP requests handled by transport protocol.\n\
             # TYPE lean_host_requests_by_protocol_total counter\n\
             lean_host_requests_by_protocol_total{{protocol=\"http1\"}} {plain_h1}\n\
             lean_host_requests_by_protocol_total{{protocol=\"https1\"}} {tls_h1}\n\
             lean_host_requests_by_protocol_total{{protocol=\"h2\"}} {tls_h2}\n\
             lean_host_requests_by_protocol_total{{protocol=\"h3\"}} {tls_h3}\n\
             # HELP lean_host_compressed_responses_total Total responses dynamically compressed by encoding.\n\
             # TYPE lean_host_compressed_responses_total counter\n\
             lean_host_compressed_responses_total{{encoding=\"br\"}} {comp_br}\n\
             lean_host_compressed_responses_total{{encoding=\"gzip\"}} {comp_gzip}\n\
             # HELP lean_host_tls_cert_reloads_total Total TLS certificate hot-reload attempts by result.\n\
             # TYPE lean_host_tls_cert_reloads_total counter\n\
             lean_host_tls_cert_reloads_total{{result=\"ok\"}} {tls_ok}\n\
             lean_host_tls_cert_reloads_total{{result=\"error\"}} {tls_err}\n\
             # HELP lean_host_tls_cert_reload_timestamp_seconds Unix timestamp of the last successful TLS certificate reload.\n\
             # TYPE lean_host_tls_cert_reload_timestamp_seconds gauge\n\
             lean_host_tls_cert_reload_timestamp_seconds {tls_ts}\n\
             # HELP lean_host_responses_4xx_total Total 4xx responses returned by the host.\n\
             # TYPE lean_host_responses_4xx_total counter\n\
             lean_host_responses_4xx_total {errors_4xx}\n\
             # HELP lean_host_responses_5xx_total Total 5xx responses returned by the host.\n\
             # TYPE lean_host_responses_5xx_total counter\n\
             lean_host_responses_5xx_total {errors_5xx}\n\
             # HELP lean_host_access_logs_dropped_total Total access log lines dropped due to a full log queue.\n\
             # TYPE lean_host_access_logs_dropped_total counter\n\
             lean_host_access_logs_dropped_total {logs_dropped}\n\
             # HELP lean_host_worker_threads Number of SO_REUSEPORT worker threads.\n\
             # TYPE lean_host_worker_threads gauge\n\
             lean_host_worker_threads {}\n\
             # HELP lean_host_request_duration_seconds HTTP request duration in seconds.\n\
             # TYPE lean_host_request_duration_seconds histogram",
            self.worker_threads
        );
        let mut cumulative = 0u64;
        for (idx, label) in HISTOGRAM_LABELS.iter().enumerate() {
            cumulative += self.duration_buckets[idx].load(Ordering::Relaxed);
            let _ = writeln!(
                out,
                "lean_host_request_duration_seconds_bucket{{le=\"{label}\"}} {cumulative}"
            );
        }
        cumulative += self.duration_buckets[HISTOGRAM_LABELS.len()]
            .load(Ordering::Relaxed);
        let count = self.duration_count.load(Ordering::Relaxed).max(cumulative);
        let sum_us = self.duration_sum_us.load(Ordering::Relaxed);
        let whole_s = sum_us / 1_000_000;
        let frac_us = sum_us % 1_000_000;
        let _ = writeln!(
            out,
            "lean_host_request_duration_seconds_bucket{{le=\"+Inf\"}} {count}\n\
             lean_host_request_duration_seconds_sum {whole_s}.{frac_us:06}\n\
             lean_host_request_duration_seconds_count {count}"
        );
        out
    }
}

pub(crate) struct StreamingUploadGuard {
    state: Arc<RuntimeState>,
}

impl Drop for StreamingUploadGuard {
    fn drop(&mut self) {
        self.state
            .streaming_uploads_active
            .fetch_sub(1, Ordering::Relaxed);
    }
}

const ACCESS_LOG_QUEUE_CAPACITY: usize = 4096;

/// Non-blocking bounded-queue JSON access logger that writes lines to
/// `stderr` on a dedicated background thread and ignores write errors so HTTP
/// workers never block or abort on a slow/full `stderr` pipe.
#[derive(Clone, Debug)]
pub(crate) struct AccessLogger {
    tx: std::sync::mpsc::SyncSender<String>,
    state: Arc<RuntimeState>,
}

impl AccessLogger {
    /// Spawns a background writer thread draining up to
    /// [`ACCESS_LOG_QUEUE_CAPACITY`] queued log lines to `stderr`.
    pub(crate) fn spawn_stderr(state: Arc<RuntimeState>) -> Self {
        Self::spawn_with_writer(state, ACCESS_LOG_QUEUE_CAPACITY, || {
            std::io::stderr()
        })
    }

    fn spawn_with_writer<W, F>(
        state: Arc<RuntimeState>,
        capacity: usize,
        make_writer: F,
    ) -> Self
    where
        W: std::io::Write + Send + 'static,
        F: FnOnce() -> W + Send + 'static,
    {
        let (tx, rx) = std::sync::mpsc::sync_channel::<String>(capacity);
        let _ = std::thread::Builder::new()
            .name("lean-access-log".into())
            .spawn(move || {
                let mut writer = make_writer();
                for line in rx {
                    let _ =
                        std::io::Write::write_all(&mut writer, line.as_bytes());
                    let _ = std::io::Write::write_all(&mut writer, b"\n");
                }
            });
        Self { tx, state }
    }

    /// Enqueues `line` without blocking; drops and counts the line if the
    /// bounded queue is full or the background thread has exited.
    pub(crate) fn try_log(&self, line: String) {
        if self.tx.try_send(line).is_err() {
            self.state.record_access_log_dropped();
        }
    }
}

/// Extracts the W3C `traceparent` header value from raw HTTP/1.1 headers.
pub(crate) fn extract_traceparent(headers: &[u8]) -> Option<&str> {
    headers.split(|b| *b == b'\n').find_map(|line| {
        let line = std::str::from_utf8(line).ok()?;
        let (key, value) = line.split_once(':')?;
        key.trim()
            .eq_ignore_ascii_case("traceparent")
            .then(|| value.trim())
            .filter(|v| !v.is_empty())
    })
}

/// Formats one structured JSON access-log line (no trailing newline).
pub(crate) fn format_json_access_log(
    method: &[u8],
    target: &[u8],
    status: u16,
    elapsed: Duration,
    traceparent: Option<&str>,
) -> String {
    let us = u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX);
    let whole_ms = us / 1_000;
    let frac_ms = us % 1_000;
    let mut out = String::with_capacity(160);
    out.push_str("{\"method\":\"");
    push_json_escaped(&mut out, &String::from_utf8_lossy(method));
    out.push_str("\",\"target\":\"");
    push_json_escaped(&mut out, &String::from_utf8_lossy(target));
    let _ = write!(
        out,
        "\",\"status\":{status},\"duration_ms\":{whole_ms}.{frac_ms:03}"
    );
    if let Some(tp) = traceparent {
        out.push_str(",\"traceparent\":\"");
        push_json_escaped(&mut out, tp);
        out.push('"');
    }
    out.push('}');
    out
}

fn push_json_escaped(out: &mut String, input: &str) {
    for ch in input.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                let _ = write!(out, "\\u{:04x}", u32::from(c));
            }
            c => out.push(c),
        }
    }
}

pub(crate) struct InFlightGuard {
    state: Arc<RuntimeState>,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        let prev = self.state.in_flight.fetch_sub(1, Ordering::AcqRel);
        if prev == 1 && self.state.is_draining() {
            self.state.drained.notify_waiters();
        }
    }
}

/// Detects the effective CPU thread count, honoring Linux cgroup v2/v1 CPU
/// quotas when running inside a container, falling back to
/// [`std::thread::available_parallelism`].
pub fn detect_threads() -> usize {
    if let Some(quota) = read_cgroup_v2_cpus().or_else(read_cgroup_v1_cpus) {
        let capped = match read_cpuset_cpus() {
            Some(cpuset) => quota.min(cpuset),
            None => quota,
        };
        return capped.max(1);
    }
    std::thread::available_parallelism()
        .map_or(1, std::num::NonZeroUsize::get)
        .max(1)
}

fn read_cpuset_cpus() -> Option<usize> {
    let content =
        std::fs::read_to_string("/sys/fs/cgroup/cpuset.cpus.effective")
            .or_else(|_| {
                std::fs::read_to_string("/sys/fs/cgroup/cpuset/cpuset.cpus")
            })
            .ok()?;
    parse_cpuset_list(&content)
}

/// Parses a Linux cpuset list (e.g. `"0-3"`, `"0,2,4-5"`) into a CPU count.
pub(crate) fn parse_cpuset_list(content: &str) -> Option<usize> {
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut total = 0usize;
    for part in trimmed.split(',') {
        let part = part.trim();
        if let Some((start, end)) = part.split_once('-') {
            let start: usize = start.parse().ok()?;
            let end: usize = end.parse().ok()?;
            if end < start {
                return None;
            }
            total = total.checked_add(end - start + 1)?;
        } else {
            let _: usize = part.parse().ok()?;
            total = total.checked_add(1)?;
        }
    }
    (total > 0).then_some(total)
}

fn read_cgroup_v2_cpus() -> Option<usize> {
    let content = std::fs::read_to_string("/sys/fs/cgroup/cpu.max").ok()?;
    parse_cgroup_v2_cpu_max(&content)
}

fn read_cgroup_v1_cpus() -> Option<usize> {
    let quota =
        std::fs::read_to_string("/sys/fs/cgroup/cpu/cpu.cfs_quota_us").ok()?;
    let period =
        std::fs::read_to_string("/sys/fs/cgroup/cpu/cpu.cfs_period_us").ok()?;
    parse_cgroup_v1_quota(&quota, &period)
}

/// Parses Linux cgroup v2 `cpu.max` (`"<quota> <period>"` or `"max <period>"`).
pub(crate) fn parse_cgroup_v2_cpu_max(content: &str) -> Option<usize> {
    let mut parts = content.split_whitespace();
    let quota = parts.next()?;
    if quota == "max" {
        return None;
    }
    let quota: u64 = quota.parse().ok()?;
    let period: u64 = parts.next()?.parse().ok()?;
    if quota == 0 || period == 0 {
        return None;
    }
    let cpus = quota.div_ceil(period);
    usize::try_from(cpus).ok().map(|n| n.max(1))
}

/// Parses Linux cgroup v1 `cpu.cfs_quota_us` and `cpu.cfs_period_us`.
pub(crate) fn parse_cgroup_v1_quota(
    quota_str: &str,
    period_str: &str,
) -> Option<usize> {
    let quota: i64 = quota_str.trim().parse().ok()?;
    let period: i64 = period_str.trim().parse().ok()?;
    if quota <= 0 || period <= 0 {
        return None;
    }
    let quota = u64::try_from(quota).ok()?;
    let period = u64::try_from(period).ok()?;
    let cpus = quota.div_ceil(period);
    usize::try_from(cpus).ok().map(|n| n.max(1))
}

/// Waits for `SIGTERM` (on Unix) or `SIGINT` (`Ctrl+C`).
pub async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        let mut sigterm = match tokio::signal::unix::signal(
            tokio::signal::unix::SignalKind::terminate(),
        ) {
            Ok(signal) => Some(signal),
            Err(error) => {
                eprintln!("failed to install SIGTERM handler: {error}");
                None
            }
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            () = async {
                if let Some(signal) = sigterm.as_mut() {
                    signal.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// Runs the lightweight Kubernetes admin server (`/healthz`, `/readyz`,
/// `/metrics`) on `addr` until all workers finish shutting down.
///
/// # Errors
///
/// Returns an error if binding `addr` or accepting a TCP connection fails.
pub async fn run_admin(
    addr: SocketAddr,
    state: Arc<RuntimeState>,
) -> Result<()> {
    let listener = TcpListener::bind(addr).await?;
    serve_admin_listener(listener, state).await
}

/// Serves the Kubernetes admin endpoints on an already-bound non-blocking
/// [`std::net::TcpListener`] with bounded concurrency.
///
/// # Errors
///
/// Returns an error if converting the listener or accepting a connection fails.
pub async fn run_admin_listener(
    std_listener: std::net::TcpListener,
    state: Arc<RuntimeState>,
) -> Result<()> {
    let listener = TcpListener::from_std(std_listener)?;
    serve_admin_listener(listener, state).await
}

struct PeerSlots {
    counts: Mutex<HashMap<IpAddr, usize>>,
}

struct PeerSlotGuard {
    slots: Arc<PeerSlots>,
    ip: IpAddr,
}

impl PeerSlots {
    fn new() -> Self {
        Self {
            counts: Mutex::new(HashMap::new()),
        }
    }

    fn try_acquire(self: &Arc<Self>, ip: IpAddr) -> Option<PeerSlotGuard> {
        let mut counts = self
            .counts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = counts.entry(ip).or_insert(0);
        if *entry >= MAX_ADMIN_CONNECTIONS_PER_IP {
            return None;
        }
        *entry += 1;
        Some(PeerSlotGuard {
            slots: Arc::clone(self),
            ip,
        })
    }
}

impl Drop for PeerSlotGuard {
    fn drop(&mut self) {
        let mut counts = self
            .slots
            .counts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(count) = counts.get_mut(&self.ip) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                counts.remove(&self.ip);
            }
        }
    }
}

async fn serve_admin_listener(
    listener: TcpListener,
    state: Arc<RuntimeState>,
) -> Result<()> {
    let slots = Arc::new(Semaphore::new(MAX_ADMIN_CONNECTIONS));
    let per_ip = Arc::new(PeerSlots::new());
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let (stream, peer) = accepted?;
                // Cap concurrency both globally and per peer IP so a metrics
                // scraper or slow caller on one IP cannot exhaust all admin
                // slots and starve kubelet probes from the node IP.
                let Some(peer_guard) = per_ip.try_acquire(peer.ip()) else {
                    drop(stream);
                    continue;
                };
                let Ok(permit) = Arc::clone(&slots).try_acquire_owned() else {
                    drop(peer_guard);
                    drop(stream);
                    continue;
                };
                let state = Arc::clone(&state);
                tokio::spawn(async move {
                    let _permit = permit;
                    let _peer_guard = peer_guard;
                    let _ = handle_admin_connection(stream, &state).await;
                });
            }
            () = state.notified_finished() => break,
        }
    }
    Ok(())
}

async fn handle_admin_connection(
    mut stream: TcpStream,
    state: &RuntimeState,
) -> Result<()> {
    let mut buf = [0u8; 2048];
    let n =
        tokio::time::timeout(ADMIN_IO_TIMEOUT, stream.read(&mut buf)).await??;
    if n == 0 {
        return Ok(());
    }
    let line = buf[..n]
        .split(|&b| b == b'\r' || b == b'\n')
        .next()
        .unwrap_or(&[]);
    let mut parts = line.split(|&b| b == b' ');
    let method = parts.next().unwrap_or(&[]);
    let target = parts.next().unwrap_or(&[]);
    let path = target.split(|&b| b == b'?').next().unwrap_or(target);

    let body_mode = if method == b"HEAD" {
        AdminBody::HeadOnly
    } else {
        AdminBody::Include
    };
    if method != b"GET" && method != b"HEAD" {
        write_admin_response(
            &mut stream,
            body_mode,
            405,
            "Method Not Allowed",
            "text/plain; charset=utf-8",
            "method not allowed\n",
        )
        .await?;
        return Ok(());
    }

    match path {
        b"/healthz" | b"/livez" => {
            write_admin_response(
                &mut stream,
                body_mode,
                200,
                "OK",
                "text/plain; charset=utf-8",
                "ok\n",
            )
            .await?;
        }
        b"/readyz" => {
            if state.is_ready() {
                write_admin_response(
                    &mut stream,
                    body_mode,
                    200,
                    "OK",
                    "text/plain; charset=utf-8",
                    "ready\n",
                )
                .await?;
            } else {
                write_admin_response(
                    &mut stream,
                    body_mode,
                    503,
                    "Service Unavailable",
                    "text/plain; charset=utf-8",
                    "not ready\n",
                )
                .await?;
            }
        }
        b"/metrics" => {
            let body = state.render_prometheus();
            write_admin_response(
                &mut stream,
                body_mode,
                200,
                "OK",
                "text/plain; version=0.0.4; charset=utf-8",
                &body,
            )
            .await?;
        }
        _ => {
            write_admin_response(
                &mut stream,
                body_mode,
                404,
                "Not Found",
                "text/plain; charset=utf-8",
                "not found\n",
            )
            .await?;
        }
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AdminBody {
    Include,
    HeadOnly,
}

async fn write_admin_response(
    stream: &mut TcpStream,
    body_mode: AdminBody,
    status: u16,
    reason: &str,
    content_type: &str,
    body: &str,
) -> Result<()> {
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         content-type: {content_type}\r\n\
         content-length: {}\r\n\
         connection: close\r\n\r\n",
        body.len()
    );
    tokio::time::timeout(ADMIN_IO_TIMEOUT, async {
        stream.write_all(head.as_bytes()).await?;
        if body_mode == AdminBody::Include {
            stream.write_all(body.as_bytes()).await?;
        }
        Ok::<(), std::io::Error>(())
    })
    .await??;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cgroup_v2_cpu_max() {
        assert_eq!(parse_cgroup_v2_cpu_max("max 100000\n"), None);
        assert_eq!(parse_cgroup_v2_cpu_max("200000 100000\n"), Some(2));
        assert_eq!(parse_cgroup_v2_cpu_max("50000 100000\n"), Some(1));
        assert_eq!(parse_cgroup_v2_cpu_max("250000 100000\n"), Some(3));
        assert_eq!(parse_cgroup_v2_cpu_max("0 100000\n"), None);
    }

    #[test]
    fn parses_cgroup_v1_quota() {
        assert_eq!(parse_cgroup_v1_quota("-1\n", "100000\n"), None);
        assert_eq!(parse_cgroup_v1_quota("200000\n", "100000\n"), Some(2));
        assert_eq!(parse_cgroup_v1_quota("50000\n", "100000\n"), Some(1));
        assert_eq!(parse_cgroup_v1_quota("150000\n", "100000\n"), Some(2));
    }

    #[test]
    fn parses_cpuset_lists() {
        assert_eq!(parse_cpuset_list("0-3\n"), Some(4));
        assert_eq!(parse_cpuset_list("0,2,4-5\n"), Some(4));
        assert_eq!(parse_cpuset_list("0\n"), Some(1));
        assert_eq!(parse_cpuset_list(""), None);
    }

    #[test]
    fn runtime_state_transitions_and_metrics() {
        let state = RuntimeState::new(4, MetricsMode::Enabled);
        assert!(!state.is_ready(), "starts not ready");
        state.set_ready();
        assert!(state.is_ready(), "ready after set_ready");

        let guard = state.track_in_flight();
        let upload_guard = state.track_streaming_upload();
        state.record_request_protocol(RequestProtocol::H2);
        state.record_compression(crate::compress::Encoding::Brotli);
        state.record_tls_reload_ok();
        state.record_tls_reload_error();
        state.record_status(404);
        state.record_5xx();
        state.record_duration(Duration::from_micros(750));
        state.record_duration(Duration::from_millis(12));
        let text = state.render_prometheus();
        assert!(
            text.contains(
                "lean_host_requests_by_protocol_total{protocol=\"h2\"} 1"
            ),
            "missing h2 protocol counter: {text}"
        );
        assert!(
            text.contains(
                "lean_host_compressed_responses_total{encoding=\"br\"} 1"
            ),
            "missing br compression counter: {text}"
        );
        assert!(
            text.contains("lean_host_tls_cert_reloads_total{result=\"ok\"} 1")
                && text.contains(
                    "lean_host_tls_cert_reloads_total{result=\"error\"} 1"
                ),
            "missing tls reload counters: {text}"
        );
        assert!(
            text.contains("lean_host_ready 1"),
            "missing ready gauge: {text}"
        );
        assert!(
            text.contains("lean_host_in_flight_requests 1"),
            "missing in_flight gauge: {text}"
        );
        assert!(
            text.contains("lean_host_streaming_uploads_active 1"),
            "missing streaming_uploads_active gauge: {text}"
        );
        assert!(
            text.contains("lean_host_requests_total 1"),
            "missing requests_total counter: {text}"
        );
        assert!(
            text.contains("lean_host_responses_4xx_total 1"),
            "missing 4xx counter: {text}"
        );
        assert!(
            text.contains("lean_host_responses_5xx_total 1"),
            "missing 5xx counter: {text}"
        );
        assert!(
            text.contains(
                "lean_host_request_duration_seconds_bucket{le=\"0.001\"} 1"
            ),
            "missing 1ms bucket: {text}"
        );
        assert!(
            text.contains(
                "lean_host_request_duration_seconds_bucket{le=\"0.025\"} 2"
            ),
            "missing 25ms cumulative bucket: {text}"
        );
        assert!(
            text.contains("lean_host_request_duration_seconds_count 2"),
            "missing histogram count: {text}"
        );
        assert!(
            text.contains("lean_host_request_duration_seconds_sum 0.012750"),
            "missing histogram sum: {text}"
        );

        state.begin_drain();
        assert!(!state.is_ready(), "not ready once draining");
        assert!(state.is_draining(), "draining flag set");
        drop(upload_guard);
        drop(guard);
        let after = state.render_prometheus();
        assert!(
            after.contains("lean_host_in_flight_requests 0"),
            "in_flight should return to 0 after guard drop"
        );
        assert!(
            after.contains("lean_host_streaming_uploads_active 0"),
            "streaming_uploads_active should return to 0 after guard drop"
        );
    }

    #[test]
    fn json_access_log_escapes_and_includes_traceparent() {
        let headers = b"Host: example.com\r\nTraceparent: 00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01\r\n";
        let tp = extract_traceparent(headers);
        assert_eq!(
            tp,
            Some("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01")
        );
        let line = format_json_access_log(
            b"POST",
            b"/api/upload?q=\"a\\b\"",
            201,
            Duration::from_micros(1_250),
            tp,
        );
        assert_eq!(
            line,
            "{\"method\":\"POST\",\"target\":\"/api/upload?q=\\\"a\\\\b\\\"\",\"status\":201,\"duration_ms\":1.250,\"traceparent\":\"00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01\"}"
        );
        let no_tp = format_json_access_log(
            b"GET",
            b"/",
            200,
            Duration::from_micros(500),
            None,
        );
        assert!(!no_tp.contains("traceparent"), "{no_tp}");
    }

    #[test]
    fn access_logger_drops_when_full_and_survives_write_errors() {
        struct FailingWriter;
        impl std::io::Write for FailingWriter {
            fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "disk full / broken pipe",
                ))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        // Write errors on the background thread must never panic or abort.
        let state = RuntimeState::new(1, MetricsMode::Enabled);
        let logger =
            AccessLogger::spawn_with_writer(Arc::clone(&state), 8, || {
                FailingWriter
            });
        for i in 0..4 {
            logger.try_log(format!("{{\"i\":{i}}}"));
        }
        drop(logger);

        // Full bounded queue drops cleanly without blocking and increments the metric.
        let state2 = RuntimeState::new(1, MetricsMode::Enabled);
        let (tx, _rx) = std::sync::mpsc::sync_channel::<String>(1);
        let full_logger = AccessLogger {
            tx,
            state: Arc::clone(&state2),
        };
        full_logger.try_log("{\"a\":1}".into());
        full_logger.try_log("{\"a\":2}".into());
        assert!(
            state2
                .render_prometheus()
                .contains("lean_host_access_logs_dropped_total 1"),
            "expected 1 dropped log line: {}",
            state2.render_prometheus()
        );
    }

    #[tokio::test]
    async fn wait_drained_returns_immediately_when_idle() {
        let state = RuntimeState::new(1, MetricsMode::Disabled);
        state.begin_drain();
        assert_eq!(state.wait_drained(Duration::from_secs(1)).await, 0);
    }

    #[test]
    fn peer_slots_isolate_peers_and_release_on_drop() {
        let slots = Arc::new(PeerSlots::new());
        let scraper: IpAddr = "10.0.0.10".parse().expect("valid ip");
        let kubelet: IpAddr = "10.0.0.1".parse().expect("valid ip");

        let mut scraper_guards = Vec::new();
        for _ in 0..MAX_ADMIN_CONNECTIONS_PER_IP {
            scraper_guards.push(
                slots
                    .try_acquire(scraper)
                    .expect("scraper slot within per-IP limit"),
            );
        }
        assert!(
            slots.try_acquire(scraper).is_none(),
            "scraper should be capped at MAX_ADMIN_CONNECTIONS_PER_IP"
        );
        // Kubelet from another IP still gets probe slots.
        let kubelet_guard = slots
            .try_acquire(kubelet)
            .expect("kubelet probe IP must not be starved by scraper IP");
        drop(kubelet_guard);

        // Dropping a scraper guard frees its slot.
        scraper_guards.pop();
        assert!(
            slots.try_acquire(scraper).is_some(),
            "slot should be reusable after drop"
        );
    }
}
