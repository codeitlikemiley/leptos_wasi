# Custom host

`lean-wasmtime-host` (in [`host/`](../host)) serves apps built with this
adapter on the Wasmtime 50 library, with its own HTTP/1.1 server.

- It calls the guest's `wasi:http/incoming-handler#handle` export on the
  core module directly, and implements the `wasi:http`, `wasi:io`,
  `wasi:clocks` and `wasi:random` imports the adapter uses as plain host
  functions.
- Each worker thread runs a current-thread tokio runtime with its own
  `SO_REUSEPORT` listener and its own pool of guest instances.
- The guest stays sandboxed: Wasmtime bounds-checks its memory and turns
  faults into traps.

It runs only modules whose imports match this adapter. It is not a
general-purpose WASI host.

## Run

```sh
cargo build --release --manifest-path host/Cargo.toml
wasm-tools component unbundle app.wasm --module-dir core -o core/shell.wasm
host/target/release/lean-wasmtime-host --threads 4 \
  --addr 127.0.0.1:8080 core/unbundled-module0.wasm
```

## Options

| Option | Default | Meaning |
|---|---|---|
| `--addr` (`LEAN_HOST_ADDR`) | `127.0.0.1:8080` | Listen address (HTTP/1.1, or HTTPS/1.1 when TLS is configured) |
| `--admin-addr` (`LEAN_HOST_ADMIN_ADDR`) | none | Optional Kubernetes admin listener (`/healthz`, `/livez`, `/readyz`, `/metrics`) and per-request metrics (always cleartext HTTP/1.1) |
| `--tls-cert` (`LEAN_HOST_TLS_CERT`) | none | Optional PEM-encoded TLS certificate chain (must be paired with `--tls-key`) |
| `--tls-key` (`LEAN_HOST_TLS_KEY`) | none | Optional PEM-encoded TLS private key (must be paired with `--tls-cert`) |
| `--http3` (`LEAN_HOST_HTTP3`) | `false` | Optional HTTP/3 (QUIC) over UDP alongside TCP TLS; advertises `Alt-Svc` on TCP HTTPS |
| `--log-format` (`LEAN_HOST_LOG_FORMAT`) | `off` | `json` writes bounded non-blocking structured access logs to `stderr` |
| `--threads` (`LEAN_HOST_THREADS`) | 4 | Worker threads (`auto` detects Linux cgroup v2/v1 CPU quota) |
| `--instances-per-thread` (`LEAN_HOST_INSTANCES_PER_THREAD`) | 64 | Concurrent guest instances per worker |
| `--max-instance-reuse-count` (`LEAN_HOST_MAX_REUSE`) | 20000 | Requests per instance before it is replaced |
| `--max-memory-mib` (`LEAN_HOST_MAX_MEMORY_MIB`) | 256 | Linear memory limit per instance |
| `--max-body-mib` (`LEAN_HOST_MAX_BODY_MIB`) | 16 | Request body limit (413 above it) |
| `--timeout-ms` (`LEAN_HOST_TIMEOUT_MS`) | 30000 | Wall-clock limit per request (504) |
| `--read-timeout-ms` (`LEAN_HOST_READ_TIMEOUT_MS`) | 10000 | A started request must arrive in full within this (408, then close) |
| `--idle-timeout-ms` (`LEAN_HOST_IDLE_TIMEOUT_MS`) | 60000 | Close a keep-alive connection idle this long; 0 keeps it open |
| `--shutdown-timeout-ms` (`LEAN_HOST_SHUTDOWN_TIMEOUT_MS`) | 15000 | Graceful drain deadline on `SIGTERM`/`SIGINT` |
| `--assets /prefix=dir` (`LEAN_HOST_ASSETS`) | none | Repeatable; serve files under `prefix` from `dir` before the guest runs |
| `--assets-cache-control` (`LEAN_HOST_ASSETS_CACHE_CONTROL`) | none | `Cache-Control` value for `--assets` files |
| positional `core.wasm` / `core.cwasm` (`LEAN_HOST_MODULE`) | none | Single-tenant module path |
| `--tenant <host>=<module>[,options]` (`LEAN_HOST_TENANTS`, `;`-separated) | none | Repeatable; route a validated `Host` to an isolated tenant pool. Options: `assets=<prefix>=<dir>`, `max-memory-mib=<N>`, `instances=<N>` |
| `--epoch-path /prefix` | none | Repeatable; epoch interruption only for paths under this prefix |
| `--no-epoch` | off | No epoch interruption: faster SSR, but CPU loops can't be stopped |
| `--no-pooling` | off | On-demand allocation instead of the pooling allocator |
| `--precompile <out.cwasm>` | none | Compile `<core.wasm>` ahead-of-time to `.cwasm` and exit |
| `--target <triple>` (`LEAN_HOST_TARGET`) | host | Portable target triple for `--precompile` (e.g. `x86_64-unknown-linux-gnu`) |
| `--static` | off | Answer with a constant and load no wasm (host-only ceiling) |

## Kubernetes & AOT `.cwasm`

`lean-wasmtime-host` is Kubernetes-ready out of the box, and exposes
`host/src/lib.rs` as the embeddable library used by `containerd-shim-lean-v1`:

- **AOT `.cwasm` precompilation**: `--precompile` compiles `core.wasm` at image
  build time (`--target` selects a portable baseline ISA), and `.cwasm` files
  are auto-detected at startup via `Module::deserialize_file`. Cold start drops
  from **356.0 ms → 2.9 ms** (`/readyz`, **124×**) and **359.7 ms → 4.5 ms**
  (first HTTP 200, **80×**).
- **Probes & Prometheus metrics**: `--admin-addr` serves `/healthz` & `/livez`,
  `/readyz` (200 only after all workers bind; 503 immediately on drain), and
  `/metrics` (`lean_host_ready`, `lean_host_draining`,
  `lean_host_in_flight_requests`, `lean_host_streaming_uploads_active`,
  `lean_host_requests_total`, `lean_host_responses_4xx_total`,
  `lean_host_responses_5xx_total`, `lean_host_access_logs_dropped_total`,
  `lean_host_worker_threads`, and `lean_host_request_duration_seconds`) with
  bounded global + per-IP concurrency so metrics callers cannot starve kubelet
  probes. `--log-format json` emits structured access logs to `stderr`,
  including the incoming W3C `traceparent` header when present.
- **Graceful shutdown & cgroup sizing**: `SIGTERM`/`SIGINT` flips `/readyz` to
  503, drains in-flight requests (including partially received bodies) up to
  `--shutdown-timeout-ms`, and exits `0`. `--threads auto` sizes workers from
  cgroup v2 `cpu.max` / v1 `cpu.cfs_quota_us` and `cpuset.cpus`.

See [`deploy/k8s/README.md`](../deploy/k8s/README.md) for the distroless OCI
`Dockerfile` and Kubernetes / HPA / KEDA manifests.

## Requests

- HTTP/1.1 with keep-alive. Fixed-length request bodies up to 64 KiB are
  buffered on the fast path; `Transfer-Encoding: chunked` and larger bodies
  stream on demand while `--max-body-mib` and `--read-timeout-ms` remain
  enforced mid-stream.
- Request heads over 64 KiB get 431 and conflicting `Content-Length` 400.
- If the guest polls after writing part of its body, the response switches
  to `transfer-encoding: chunked` and the written part is sent before
  waiting. Streamed `HEAD` responses keep the connection open.

## TLS & HTTP/2

- TLS is opt-in and disabled by default: cleartext connections run directly on
  TCP with no TLS state, handshake future, or trait-object dispatch.
- Setting both `--tls-cert` and `--tls-key` (or `LEAN_HOST_TLS_CERT` and
  `LEAN_HOST_TLS_KEY`) switches `--addr` to exclusive HTTPS (ALPN `h2` with
  automatic `http/1.1` fallback, powered by `rustls` + `ring` and `h2`).
  Half-configured flags, unreadable/malformed PEM files, or mismatched key
  pairs fail fast at startup.
- HTTP/2 connections enforce per-connection stream concurrency (`128`), header
  list size, flow-control windows (`1 MiB` stream / `2 MiB` connection),
  request-body limits (`--max-body`), `:authority` → `Host` multi-tenant
  routing, streaming SSR/SSE responses, and graceful `GOAWAY` drain.
- TLS handshakes run inside per-connection tasks bounded by `--read-timeout-ms`
  and a per-worker concurrency limit (queuing bursts in the kernel backlog) and
  respect graceful `SIGTERM` drain, so stalled clients cannot wedge accept
  loops.
- `--admin-addr` always remains cleartext HTTP/1.1 so kubelet probes and
  Prometheus scrapes require no TLS configuration.
- Behind a cluster Ingress/Gateway or reverse proxy that already terminates
  TLS, keeping `--addr` cleartext avoids double encryption; enable direct TLS
  for standalone bare-metal/container deployments or end-to-end pod TLS.

## Instances

- Idle instances are reused per worker up to `--max-instance-reuse-count`.
- With the pooling allocator (the default), memories, tables and fiber
  stacks come from a pool sized for `threads × instances-per-thread`.
- An instance that traps, times out, runs out of memory or returns no
  response is dropped. The client gets 500 or 504 and the next request gets
  a fresh instance.
- If the module exports `lean:mailbox`, the method and target are written
  into it before `handle` runs, and a response that was ready without
  waiting is read back from it, so a buffered request makes no host calls.
  Streamed or waiting responses, request headers and bodies still use the
  `wasi:http` imports. Without the export, or for a target over 4096 bytes,
  the target is copied into guest memory before `handle` instead of through
  a nested `cabi_realloc` call inside the import.

## Multi-tenant routing

`--tenant` is repeatable, and `LEAN_HOST_TENANTS` separates entries with
semicolons:

```sh
lean-wasmtime-host \
  --tenant 'app-a.example.com=/srv/a/app.cwasm,assets=/pkg=/srv/a/pkg,max-memory-mib=128,instances=32' \
  --tenant 'app-b.example.com=/srv/b/app.cwasm,assets=/pkg=/srv/b/pkg'
```

Each tenant is compiled and pooled independently, including its instance and
streaming slots, memory limit, and asset mounts. `max-memory-mib` and
`instances` override the global defaults for that tenant. Hosts are normalized
(lowercase, valid port stripped, IPv6 canonicalized). Requests with a missing,
duplicate, or invalid `Host` header receive 400; an unknown host receives 404.
`--tenant` cannot be combined with a positional module, `--precompile`, or
`--static`.

## Timeouts and epoch interruption

The wall-clock timeout fires only when the guest yields. A guest stuck in a
CPU loop is stopped by epoch interruption: Cranelift adds a deadline check at
every function entry and loop header, and the host advances the epoch on a
timer.

These checks cost about 13% on uncached SSR, so there are three settings:

| Setting | CPU loops stopped | Uncached SSR |
|---|---|---|
| Default | Everywhere | Baseline |
| `--epoch-path /api` | Only under `/api` | +13% elsewhere |
| `--no-epoch` | Never | +13% to +16% |

With `--epoch-path`, other paths run on a second engine compiled without the
checks.

## Async imports and outbound HTTP

- `monotonic-clock.subscribe-duration`, `poll`, `outgoing-handler.handle`
  and the incoming-response body stream are async. While a guest waits, its
  worker keeps serving other connections with other instances.
- Outbound requests use reqwest with rustls and the webpki roots. Bad
  certificates come back as `TLS-certificate-error` and unknown hosts as
  `destination-not-found`.
- Outbound requests are GET-style only (no request body or headers), and
  the whole response is buffered before the guest sees it.

## Static assets

`--assets /pkg=target/site/pkg` serves `GET` and `HEAD` under `/pkg`
without calling the guest. The directory is read into memory at startup;
symlinks that lead outside it are skipped, and symlink loops are walked once.
Request paths get the adapter's checks (encoded traversal, backslashes,
control characters, dot segments), and responses carry `Content-Type`,
`Content-Length` and `nosniff`.

A base file can have `.br` and/or `.gz` siblings (`app.js`, `app.js.br`,
`app.js.gz`). The base URL negotiates `Accept-Encoding` quality values,
prefers Brotli over gzip over identity on ties, and returns
`Vary: accept-encoding`, encoding-specific strong ETags, correct `HEAD`
headers, `304` for matching `If-None-Match`, or `406` when no available
variant is acceptable. Paired sibling URLs are not exposed directly.

On the comparison app it serves `counter.js` at 297,796 req/s
on 4 CPUs, against 50,456 for embedded assets under `wasmtime serve`.

## Runtime imports and production primitives

The host answers the WASI and optional host-accelerated imports stateful
production apps need while keeping stateless request paths zero-overhead:

- **`wasi:random` (per-instance OS-seeded ChaCha20 CSPRNG):**
  `get-random-u64`, `get-random-bytes` (up to 64 MiB per call, written
  directly into cached guest linear memory without an intermediate host
  `Vec`), `wasi:random/insecure`, and `wasi:random/insecure-seed` are backed
  by a lazily initialized per-instance ChaCha20 CSPRNG seeded from
  `getrandom(2)` and reseeded every 1 MiB. Guests generating session IDs,
  CSRF tokens, UUIDs, or IVs pay zero per-call syscalls.
- **Host-accelerated cryptography (`lean:crypto/v1`):** Optional host imports
  backed by native `ring` / AES-NI / SHA-NI for `sha256`, `hmac-sha256`,
  constant-time `hmac-sha256-verify`, `aes-256-gcm-seal`/`open`, and
  `aes-256-cbc-encrypt`/`decrypt` (PKCS#7, compatible with Laravel
  `EncryptCookies` + HMAC-SHA256). Enable the root crate's `crypto` feature
  for portable pure-Rust fallback (Spin, Workers, WASIX, `wasmtime serve`) or
  `host-crypto` on `wasm32` to dispatch to `lean:crypto/v1` (build core
  modules directly with `RUSTFLAGS="-C link-arg=--skip-wit-component"` on
  `wasm32-wasip2`).
- **TLS SNI and zero-downtime certificate hot-reload:** In addition to a
  default certificate (`--tls-cert` / `--tls-key`), multi-tenant specs accept
  per-tenant `tls-cert=<path>,tls-key=<path>` pairs selected by normalized
  TLS SNI hostname. Send `SIGHUP` (Unix) or configure `--tls-reload-secs` /
  `LEAN_HOST_TLS_RELOAD_SECS` to atomically reload certificates from disk
  (for cert-manager / Let's Encrypt Secret rotations) without dropping active
  connections; invalid or mismatched files are rejected while keeping the last
  known-good certificates active. Prometheus `/metrics` exports
  `lean_host_requests_by_protocol_total{protocol="http1|https1|h2|h3"}`,
  `lean_host_compressed_responses_total{encoding="br|gzip"}`,
  `lean_host_tls_cert_reloads_total{result="ok|error"}`, and
  `lean_host_tls_cert_reload_timestamp_seconds`.
- **HTTP/3 (QUIC) over UDP (`--http3` / `LEAN_HOST_HTTP3`):** Opt-in alongside
  TLS (rejected cleanly if TLS is not configured). Each worker binds a
  `SO_REUSEPORT` UDP socket on `--addr` using `quinn` + `h3` (`rustls` TLS 1.3,
  ALPN `h3`), sharing the exact same `DynamicCertResolver` so per-tenant SNI and
  `SIGHUP`/polling certificate hot-reload apply atomically across HTTP/1.1,
  HTTP/2, and HTTP/3. TCP HTTPS responses automatically advertise
  `alt-svc: h3=":<port>"; ma=86400` (unless the guest already set `alt-svc`;
  override the advertised external port with `--http3-alt-svc-port <PORT>` /
  `LEAN_HOST_HTTP3_ALT_SVC_PORT` when a Kubernetes Service or load balancer
  maps external UDP 443 to a different pod port).
  When `--threads > 1`, QUIC advertises `disable_active_migration` (RFC 9000) so
  NAT-rebinding clients reconnect cleanly instead of landing on another worker's
  `SO_REUSEPORT` socket.
- **Guest environment variables (`wasi:cli/environment`):** Isolated by
  default (`get-environment` returns 0 vars so host process secrets never
  leak). Pass variables explicitly via repeatable `--env KEY=VALUE`,
  `--env-pass KEY` (refuses `LEAN_HOST_*` control variables), `LEAN_HOST_ENV`,
  `LEAN_HOST_ENV_PASS`, or per-tenant `env=KEY=VALUE` overrides inside
  `--tenant`.
- **Complete outbound HTTP (`wasi:http/outgoing-handler`):** Supports
  `GET`/`HEAD`/`POST`/`PUT`/`DELETE`/`CONNECT`/`OPTIONS`/`TRACE`/`PATCH`
  methods, full `fields` operations (`entries`, `get`, `has`, `set`,
  `append`, `delete`, `clone`), request bodies (up to 16 MiB),
  `request-options` timeouts (`first-byte-timeout` and `between-bytes-timeout`;
  default 30 s, capped at 120 s; `connect-timeout` returns WASI unsupported on
  the shared client), response body caps (32 MiB), and preserved response
  headers. Automatic HTTP redirects are disabled (`Policy::none()`, matching
  standard WASI HTTP hosts) so 3xx responses return their status and `Location`
  header directly to the guest without forwarding custom headers across origins.
- **Opt-in dynamic response compression (`--compress` / `LEAN_HOST_COMPRESS`):**
  Off by default. When enabled, negotiates `Accept-Encoding` (`br` preferred
  over `gzip` on ties, respecting `q=0`) on buffered HTTP/1.1 and HTTP/2
  responses >= 1 KiB with compressible `Content-Type`s (`text/*`, JSON, JS,
  XML, SVG, Wasm). Skips `HEAD`, `204`/`206`/`304`, already-encoded responses,
  and incompressible payloads; adds `Vary: accept-encoding` on eligible
  responses (including identity variants), emits `Content-Encoding`, updates
  `Content-Length`, and weakens strong `ETag`s.
- **State and databases:** `wasi:sockets` is intentionally not exposed. Use
  outbound HTTP against HTTP-native databases/caches (Turso/libSQL HTTP,
  Neon serverless HTTP, PostgREST, Upstash Redis/QStash, or an internal
  connection-pooled sidecar API) with credentials passed via `--env` /
  `--env-pass`.
- **`wasi:filesystem/preopens`**, clocks, and stderr: preopens reports no
  directories so Leptos' `HydrationScripts` manifest lookup fails with
  `ENOENT` instead of trapping.

## Limits

- Only modules built with this adapter. Unknown imports trap when called.
- Cleartext mode speaks HTTP/1.1 only (h2c is not supported); HTTP/2 is
  enabled automatically when TLS is configured via `--tls-cert` / `--tls-key`.
- The core module is not portable: it runs only on this host. Keep the
  component for `wasmtime serve`, Spin or other hosts.
