# leptos_wasi ultra

Leptos on WebAssembly servers — **faster than native Axum and ntex** on SSR pages, with sandboxed memory limits, timeouts, and multi-runtime deployment across **Kubernetes**, **Wasmtime**, **Spin 4.x / SpinKube (WASIp3)**, **WASIX / Wasmer Edge**, and **Cloudflare Workers**.

Two parts:

- **The adapter** (`leptos-wasi-lean`, this crate): runs a Leptos app on
  `wasi:http` Preview 2 (`default = ["wasi"]`, 9 host calls/req or 0 on the
  custom host), **WASI Preview 3** (`wasip3` feature for Spin 4.x / SpinKube),
  **WASIX / Wasmer Edge** (`wasix` feature, direct POSIX TCP HTTP/1.1 server),
  or **Cloudflare Workers** (`workers` feature, direct Web API fast path).
- **The custom host** (`host/`): a Kubernetes-ready Wasmtime server built for
  this adapter. It calls the app's handler directly over a shared memory
  mailbox, precompiles to AOT `.cwasm` (**2.9 ms** `/readyz`, **4.5 ms** first
  HTTP 200), and keeps the guest sandboxed with memory limits, timeouts,
  instance recycling, cgroup-aware worker sizing, Prometheus `/metrics`, and
  graceful `SIGTERM` drain.

## Performance

The same Leptos counter app (SSR page with a lazy `#[island]`, `/about` page,
`islands-router` navigation, `get_count` / `increment_count` POST server
functions, JSON `hello` endpoint, and split browser assets), measured on an
8-CPU x86-64 Linux VM (`oha`, 100% HTTP 200).

### 4 CPUs (64 connections) — beating native Axum and ntex

Median of 3 rotated rounds (`benchmarks/compare/bench.py`), req/s (p99):

| Endpoint | **Lean (custom host / K8s)** | Axum (native) | ntex (native) | **WASIX (`wasmer 7.6.0 --llvm`)** | Lean (`wasmtime serve`) | Orig `leptos_wasi` (`wasmtime serve`) |
|---|---:|---:|---:|---:|---:|---:|
| Counter page (`GET /`) | **61,584** (1.69 ms) | 31,735 (3.73 ms) | 31,617 (3.61 ms) | **28,563** (31.6 ms) | 35,620 (3.48 ms) | 22,104 (5.58 ms) |
| About page (`GET /about`) | **108,760** (0.98 ms) | 49,402 (2.37 ms) | 45,588 (2.65 ms) | **56,355** (13.6 ms) | 51,120 (2.46 ms) | 25,951 (4.97 ms) |
| Islands-router nav | **107,127** (1.01 ms) | 48,086 (2.43 ms) | 45,709 (2.36 ms) | **56,367** (13.7 ms) | 46,575 (2.83 ms) | 24,801 (5.24 ms) |
| `POST /api/get_count` | **275,087** (0.47 ms) | 220,238 (0.56 ms) | 268,515 (0.44 ms) | **108,678** (1.05 ms) | 66,541 (1.96 ms) | 51,842 (2.51 ms) |
| `POST /api/increment_count` | **232,445** (0.51 ms) | 216,761 (0.60 ms) | 250,951 (0.49 ms) | **104,180** (1.10 ms) | 57,494 (2.26 ms) | 44,059 (3.00 ms) |
| `GET /api/hello` (JSON) | **356,857** (1.25 ms) | 235,802 (0.57 ms) | 274,552 (0.43 ms) | **113,078** (1.09 ms) | 95,943 (1.36 ms) | 59,889 (2.25 ms) |
| Static `counter.js` | **296,339** (3.18 ms) | 27,624 (4.03 ms) | 35,428 (5.28 ms) | **110,322** (1.07 ms) | 49,065 (2.35 ms) | 22,112 (5.61 ms) |

- **SSR pages:** **1.94×–2.23× faster than Axum** and **1.95×–2.39× faster than ntex**.
- **Server functions & JSON:** faster than Axum on **all 7/7 endpoints**; after the lazy SSR `Url` and `POST` fast-path work ([PR #66](https://github.com/codeitlikemiley/leptos_wasi/pull/66)), head-to-head 4-CPU `bench.py` against ntex wins **7/7 endpoints** (`increment_count` **233,781** vs 217,349; `get_count` **281,354** vs 249,175).
- **WASIX (`wasmer 7.6.0 --llvm`):** single-process WASIX with a per-thread sharded `talc` allocator and reusable worker pool ([PR #72](https://github.com/codeitlikemiley/leptos_wasi/pull/72)) beats native Axum and ntex on `/about`, `islands-router` navigation, and static assets, and outperforms `wasmtime serve` on **6/7 endpoints**.
- **Stock `wasmtime serve`:** beats original `leptos_wasi` on **7/7 endpoints** (1.61×–1.97× on pages) and beats Axum and ntex on the counter and about pages.

### 1 CPU (16 connections) — all deployment targets

Same app across native servers, Wasmtime, Kubernetes AOT `.cwasm`, WASIX (`wasmer 7.6.0`), Cloudflare
Workers (`workerd`), and Spin 4.3 (`WASIp3` vs `WASIp2`), req/s:

| Endpoint | **Lean (custom host / K8s AOT)** | Axum (native) | ntex (native) | **WASIX (`wasmer 7.6.0 --llvm`)** | Lean (`wasmtime serve`) | Cloudflare (`workerd`) | Spin 4.3 (`WASIp3`) | Spin 4.3 (`WASIp2`) | Orig `leptos_wasi` (`wasmtime serve`) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| Counter page (`GET /`) | **14,449** (AOT: **15,768**) | 8,520 | 8,067 | **8,270** | 8,982 | 6,172 | 4,933 | 1,004 | 5,549 |
| About page (`GET /about`) | **26,489** (AOT: **26,869**) | 13,372 | 11,411 | **12,572** | 11,532 | 8,678 | 5,702 | 1,068 | 6,878 |
| Islands-router nav | **26,888** | 12,960 | 10,713 | **12,754** | 11,410 | 8,396 | 5,514 | 919 | 6,435 |
| `POST /api/get_count` | **67,062** (AOT: **77,189**) | 68,979 | 68,208 | **28,908** | 14,757 | 11,487 | 6,299 | 1,166 | 12,989 |
| `POST /api/increment_count` | **59,515** (AOT: **63,499**) | 61,518 | 60,743 | **26,527** | 12,894 | 7,957 | 5,767 | 1,149 | 11,235 |
| `GET /api/hello` (JSON) | **90,189** (AOT: **90,346**) | 71,344 | 70,153 | **31,546** | 23,249 | 13,609 | 8,002 | 1,255 | 15,301 |
| Static `counter.js` | **79,680** (AOT: **78,392**) | 15,825 | 10,940 | **31,047** | 13,345 | 11,625 | 7,856 | 389 | 5,688 |

### Kubernetes cold start, containerd shim, & container footprint

Precompiling `core.wasm` → `.cwasm` during `docker build` (`deploy/k8s/Dockerfile`, `gcr.io/distroless/cc-debian12:nonroot`, **65 MB** uncompressed including AOT module and static assets):

| Metric | JIT `.wasm` | AOT `.cwasm` | Speedup |
|---|---:|---:|---:|
| `/readyz` 200 | 356.0 ms | **2.9 ms** | **124×** |
| First HTTP 200 | 359.7 ms | **4.5 ms** | **80×** |

Running the same app as an **820.9 KiB compressed / 3.52 MB uncompressed** `FROM scratch` Wasm OCI image (`deploy/k8s/shim/Dockerfile.wasm`) inside live `containerd 2.4.2` via `containerd-shim-lean-v1` (`--runtime io.containerd.lean.v1`, `oha`, 100% HTTP 200):

| Endpoint | `containerd-shim-lean-v1` (4 CPUs, `-c 64`) | `containerd-shim-lean-v1` (1 CPU, `-c 16`) |
|---|---:|---:|
| Counter page (`GET /`) | **58,750 req/s** | **14,987 req/s** |
| About page (`GET /about`) | **106,712 req/s** | **26,203 req/s** |
| Islands-router nav | **100,869 req/s** | **27,355 req/s** |
| `POST /api/get_count` | **278,982 req/s** | **67,688 req/s** |
| `POST /api/increment_count` | **261,884 req/s** | **62,646 req/s** |
| `GET /api/hello` (JSON) | **323,563 req/s** | **77,523 req/s** |
| Static `counter.js` | **270,145 req/s** | **65,174 req/s** |

Beats native Axum and ntex on **7/7 endpoints** inside a live `containerd` sandbox, and runs **3.0×–10.9× faster than Spin 4.3 WASIp3** and **2.4×–7.9× faster than Cloudflare Workers** on 1 CPU.

Full methodology, latency, memory, transport (H1/H2/HTTP/3 localhost & WAN),
crypto, and per-optimization breakdowns are in
[docs/benchmarks.md](docs/benchmarks.md) (with topic pages under
[docs/benchmarks/](docs/benchmarks/)) and
[docs/optimizations.md](docs/optimizations.md). A browser recording of the
comparison app is on
[PR #57](https://github.com/codeitlikemiley/leptos_wasi/pull/57#issuecomment-7400155872).

## Deployment targets

| Target | Cargo feature | Guide / Example |
|---|---|---|
| **Custom Wasmtime host & Kubernetes** (AOT `.cwasm`, probes, Prometheus, HPA/KEDA) | `wasi` (default) | [deploy/k8s/README.md](deploy/k8s/README.md), [docs/custom-host.md](docs/custom-host.md) |
| **Kubernetes `RuntimeClass: lean` shim** (`containerd-shim-lean-v1`, **3.52 MB** `FROM scratch` Wasm OCI) | `wasi` (default) | [deploy/k8s/shim/README.md](deploy/k8s/shim/README.md) |
| **Standard `wasi:http` Preview 2** (`wasmtime serve`, Spin) | `wasi` (default) | [docs/getting-started.md](docs/getting-started.md) |
| **Spin 4.x / SpinKube (WASIp3)** (`wasi:http/handler@0.3.2`, 4.9×–20.2× over WASIp2) | `wasip3` | [benchmarks/compare/spin-p3](benchmarks/compare/spin-p3) |
| **Cloudflare Workers** (`wasm32-unknown-unknown`, direct Web API, Durable Objects) | `workers` | [examples/cf-counter](examples/cf-counter), [benchmarks/compare/workers](benchmarks/compare/workers) |
| **WASIX / Wasmer Edge** (`wasm32-wasmer-wasi`, direct TCP HTTP/1.1 + sharded `talc` allocator, **28.6k–113.1k req/s** on 4 CPUs) | `wasix` | [benchmarks/compare/wasix](benchmarks/compare/wasix) |

## Custom host operations

### Direct TLS (HTTP/2 and HTTP/1.1)

TLS is disabled by default so the cleartext HTTP/1.1 fast path has zero
overhead. Pass `--tls-cert` and `--tls-key` (or `LEAN_HOST_TLS_CERT` and
`LEAN_HOST_TLS_KEY`) to terminate TLS directly on `--addr` using `rustls`
(ALPN `h2` with automatic `http/1.1` fallback), while `--admin-addr` stays
cleartext HTTP/1.1 for probes and Prometheus scrapes:

```sh
lean-wasmtime-host --addr 0.0.0.0:8443 --admin-addr 127.0.0.1:9090 \
  --tls-cert /etc/tls/tls.crt --tls-key /etc/tls/tls.key \
  app.cwasm
```

### Multi-tenant host routing

`lean-wasmtime-host` can serve multiple isolated apps in one process. Repeat
`--tenant` once per hostname, or use semicolon-separated `LEAN_HOST_TENANTS`:

```sh
lean-wasmtime-host --addr 0.0.0.0:8080 \
  --tenant 'app-a.example.com=/tenants/a/app.cwasm,assets=/pkg=/tenants/a/pkg,max-memory-mib=128,instances=32' \
  --tenant 'app-b.example.com=/tenants/b/app.cwasm,assets=/pkg=/tenants/b/pkg'

# Equivalent environment-variable form:
LEAN_HOST_TENANTS='app-a.example.com=/tenants/a/app.cwasm,assets=/pkg=/tenants/a/pkg,max-memory-mib=128,instances=32;app-b.example.com=/tenants/b/app.cwasm,assets=/pkg=/tenants/b/pkg'
```

Tenant syntax is
`<host>=<module>[,assets=<prefix>=<dir>][,max-memory-mib=<N>][,instances=<N>]`.
Each tenant gets its own Wasm instance pool, streaming slots, memory limit,
and asset mounts. `max-memory-mib` and `instances` override the global
`--max-memory-mib` and `--instances-per-thread` defaults for that tenant.
Hostnames are normalized (lowercase, valid port stripped, IPv6 canonicalized);
requests must carry exactly one valid `Host` header. Missing, duplicate, or
invalid hosts return `400`, and an unknown host returns `404`. `--tenant`
cannot be combined with a positional module, `--precompile`, or `--static`.

### Precompressed static assets

Static assets support optional Brotli and gzip siblings for embedded adapter
assets and for the custom host's native `--assets` mounts (including per-tenant
asset mounts). When Cloudflare Workers assets use `Assets::embedded`, the same
negotiation applies there too. Place compressed files next to the identity file
before startup or embedding:

```text
pkg/app.js      # required identity bytes
pkg/app.js.br   # optional Brotli variant
pkg/app.js.gz   # optional gzip variant
```

For paired files, the base URL (for example `/pkg/app.js`) negotiates
`Accept-Encoding` quality values and prefers `br`, then `gzip`, then identity
on ties. Responses include `Vary: accept-encoding`, `Content-Encoding` when
compressed, and encoding-specific `ETag` values; `If-None-Match` can return
`304`, `HEAD` returns the selected variant's headers without a body, and a
request that accepts none of the available variants returns `406`. Paired
`.br`/`.gz` sibling URLs themselves are not exposed. Generate siblings before
building the image, for example:

```sh
gzip -9 -k -f pkg/app.js
brotli -q 11 -f pkg/app.js
```

On Cloudflare Workers the adapter uses `request.cf.clientAcceptEncoding` when
present (Cloudflare rewrites the wire `Accept-Encoding`) and sets
`encodeBody: "manual"` for precompressed responses so Workers does not compress
them again.

### Prometheus metrics and JSON access logs

Set `--admin-addr` (or `LEAN_HOST_ADMIN_ADDR`) to enable the separate admin
listener and per-request metrics. Bind it to loopback for local use:

```sh
lean-wasmtime-host --admin-addr 127.0.0.1:9090 --log-format json \
  --addr 0.0.0.0:8080 /app/app.cwasm
```

In Kubernetes the admin listener normally uses `0.0.0.0:9090` so kubelet probes
and Prometheus can reach the pod, but the surrounding Service/network policy
must keep that unauthenticated port cluster-internal.

- `GET /healthz` and `GET /livez` — liveness.
- `GET /readyz` — readiness; returns `503` as soon as graceful drain starts.
- `GET /metrics` — Prometheus text format with `lean_host_ready`,
  `lean_host_draining`, `lean_host_in_flight_requests`,
  `lean_host_streaming_uploads_active`, `lean_host_requests_total`,
  `lean_host_responses_4xx_total`, `lean_host_responses_5xx_total`,
  `lean_host_access_logs_dropped_total`, `lean_host_worker_threads`, and the
  `lean_host_request_duration_seconds` histogram.

`--log-format json` (`LEAN_HOST_LOG_FORMAT=json`) writes one non-blocking,
bounded-queue JSON access-log line per completed request to `stderr`:

```json
{"method":"POST","target":"/api/upload","status":201,"duration_ms":1.250,"traceparent":"00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"}
```

`traceparent` is included only when the incoming request carries a non-empty
W3C `traceparent` header. If the bounded queue fills, lines are dropped rather
than blocking requests and `lean_host_access_logs_dropped_total` increases.

### Streaming requests and responses

Small fixed-length request bodies (`Content-Length <= 64 KiB`) use the buffered
fast path. `Transfer-Encoding: chunked` and larger fixed-length bodies stream
on demand across the custom host, WASIp2, WASIp3, WASIX, and Cloudflare Workers;
the host enforces `--max-body-mib` and `--read-timeout-ms` mid-stream and maps
failures to `413` or `408` where the protocol still allows it.

Streaming responses work for `<Suspense>` SSR and application bodies: once a
response cannot complete synchronously, the host emits the bytes already
written with `Transfer-Encoding: chunked` and continues polling the body.
This supports server-sent events (`text/event-stream`), multipart responses,
large downloads, and incremental HTML without buffering the whole response in
the guest or host. Cloudflare Workers uses its direct Web API fast path for
synchronous responses and falls back to a JS `ReadableStream` only when a body
actually streams.

Operational caveats:

- `lean-wasmtime-host` defaults to cleartext HTTP/1.1 for zero-overhead
  proxying behind an ingress or load balancer; pass `--tls-cert` and
  `--tls-key` to serve direct HTTPS (`h2` + `http/1.1` fallback) without a
  proxy.
- Native `--assets` and per-tenant assets are read into memory at startup.
  Changing files requires a restart or rolling deployment, and very large
  asset trees increase pod memory use.
- Per-request Prometheus counters/histograms are enabled only when the admin
  listener is enabled; the admin port should not be exposed publicly.
- The containerd shim intentionally rejects `--tenant` and
  `LEAN_HOST_TENANTS`: a shim must execute only the validated OCI module, not
  tenant-supplied paths.

## Get started

You need Rust (the version in `rust-toolchain.toml`) with the `wasm32-wasip2`
target, and [`wasm-tools`](https://github.com/bytecodealliance/wasm-tools).

On a fresh Linux machine or Devin session, install the pinned toolchain and
warm the Rust dependency cache with:

```sh
./scripts/setup-dev.sh
# Load the new Rust installation into this shell if Cargo was not already on PATH.
if ! command -v cargo >/dev/null 2>&1; then
  . "${CARGO_HOME:-$HOME/.cargo}/env"
fi
```

Then build and open the styled counter demo on the custom host:

```sh
./scripts/run-counter-demo.sh
```

It serves `http://127.0.0.1:8090` by default; set `PORT` to change the port.
The counter, hydrate, and islands demos use Tailwind through `cargo-leptos`;
`examples/cf-counter` uses a hand-written static stylesheet.

**1. Write the app.** Add the adapter, and patch the router so routed pages
render faster:

```toml
[lib]
crate-type = ["cdylib"]

[dependencies]
leptos = { version = "=0.8.22", features = ["ssr"] }
leptos-wasi-lean = { git = "https://github.com/codeitlikemiley/leptos_wasi", branch = "ultra" }
wasi = "=0.14.7"

[patch.crates-io]
leptos_router = { git = "https://github.com/codeitlikemiley/leptos_wasi", branch = "ultra" }
tachys = { git = "https://github.com/codeitlikemiley/leptos_wasi", branch = "ultra" }
# Only for apps that use `App::meta`.
leptos_meta = { git = "https://github.com/codeitlikemiley/leptos_wasi", branch = "ultra" }
```

```rust
use leptos::prelude::*;
use leptos_wasi_lean::{App, IncomingRequest, ResponseOutparam};
use wasi::exports::wasi::http::incoming_handler::Guest;

#[server]
async fn hello() -> Result<String, ServerFnError> {
    Ok("hi".into())
}

fn app() -> App {
    App::new()
        .server_fn::<Hello>()
        .ssr(|| view! { <!DOCTYPE html><html><body><p>"Hello"</p></body></html> })
}

thread_local! {
    static APP: App = app();
}

struct Server;

impl Guest for Server {
    fn handle(request: IncomingRequest, response: ResponseOutparam) {
        APP.with(|app| app.handle(request, response));
    }
}

wasi::http::proxy::export!(Server with_types_in wasi);
```

**2. Build it** and extract the core module the custom host runs:

```sh
cargo build --release --target wasm32-wasip2
wasm-tools component unbundle target/wasm32-wasip2/release/my_app.wasm \
  --module-dir core -o core/shell.wasm
```

**3. Run it on the custom host (or deploy to Kubernetes):**

```sh
cargo build --release --manifest-path host/Cargo.toml
# Optional: precompile to AOT .cwasm for <5 ms cold start
host/target/release/lean-wasmtime-host --precompile core/app.cwasm core/unbundled-module0.wasm
host/target/release/lean-wasmtime-host --threads auto --admin-addr 127.0.0.1:9090 \
  --addr 127.0.0.1:8080 core/app.cwasm
```

Or run the component on any `wasi:http` host:

```sh
wasmtime serve -S cli target/wasm32-wasip2/release/my_app.wasm
```

For Kubernetes (`Deployment`, `Service`, `PDB`, `HPA`, and `KEDA` manifests),
see [deploy/k8s/README.md](deploy/k8s/README.md). The [examples](examples/)
include complete apps for islands, hydration, and Cloudflare Workers.

## Features

- Server-side rendering with streaming, `<Suspense>` and the route modes
  `OutOfOrder`, `InOrder` and `Async`.
- Server functions, response options, redirects, and no-JS form posts.
- Islands, split browser wasm (`#[lazy]`), external `<HydrationScripts>`, and
  the islands router.
- `leptos_meta`, per-page CSP nonces and `tracing`.
- Static assets: embedded, from a callback, from a directory, or served
  natively by the custom host (`--assets`), with path traversal checks and
  optional `.br`/`.gz` precompressed variants.
- Streamed `<Suspense>` responses, server-sent events, multipart or large
  response bodies, and streamed chunked/large request uploads.
- Outbound HTTP/HTTPS, timers and streamed responses.
- Request limits: body size, `Content-Length` checks and timeouts.
- Multi-tenant host routing by validated `Host` header, with isolated
  per-tenant instance pools, memory limits, streaming slots, and static assets.
- Kubernetes observability: Prometheus metrics, latency histograms, structured
  JSON access logs with the incoming W3C `traceparent`, and graceful-drain
  probes.
- Multi-runtime targets: WASIp2 (`wasi`), WASIp3 (`wasip3`), WASIX (`wasix`),
  Cloudflare Workers (`workers`), and Kubernetes-native custom Wasmtime host.

Each optional feature is off by default, so requests that don't use it don't
pay for it.

## Documentation

| Guide | Contents |
|---|---|
| [Getting started](docs/getting-started.md) | Project setup, building, running, browser assets |
| [Adapter](docs/adapter.md) | Every adapter feature, Cargo feature flags (`wasi`, `wasip3`, `workers`), and request contract |
| [Custom host](docs/custom-host.md) | Options, AOT `.cwasm`, K8s probes/metrics/drain, security limits, instance pool |
| [Kubernetes deployment](deploy/k8s/README.md) | Distroless OCI image, AOT precompilation, HPA, and KEDA autoscaling |
| [Optimizations](docs/optimizations.md) | What makes it fast, with the measured gain of each change |
| [Benchmarks](docs/benchmarks.md) | Index & methodology, plus topic pages for [same-app/targets](docs/benchmarks/same-app.md), [H1/H2/H3 transports (localhost & WAN)](docs/benchmarks/transports.md), [host crypto & compression](docs/benchmarks/crypto.md), and [adapter/regression history](docs/benchmarks/adapter-and-history.md) |

## Repository layout

| Path | Contents |
|---|---|
| `src/` | The adapter (`wasi`, `wasip3`, `wasix`, and `workers` backends) |
| `host/` | The Kubernetes-ready custom Wasmtime host (library + CLI) |
| `shim/` | `containerd-shim-lean-v1` (`containerd-shim-wasm` / `RuntimeClass: lean`) |
| `deploy/k8s/` | Distroless AOT `Dockerfile`, K8s / HPA / KEDA manifests, and `shim/` (`FROM scratch` Wasm OCI + `RuntimeClass`) |
| `vendor/` | Patched `leptos`, `leptos_meta`, `leptos_router` and `tachys` |
| `examples/` | `islands`, `hydrate`, and `cf-counter` (Cloudflare Workers) example apps |
| `benchmarks/` | Same-app comparison (Axum, ntex, Wasmtime, Workers, Spin WASIp3, WASIX/Wasmer), host benchmarks, and bench guest |
| `docs/` | Guides and full benchmark results |

## Limitations

- The custom host only runs apps built with this adapter. It is not a
  general-purpose WASI host.
- Small fixed-length request bodies (`Content-Length <= 64 KiB`) are buffered
  on the fast path; `Transfer-Encoding: chunked` and larger bodies stream on
  demand across all targets (`wasi`, `wasip3`, `workers`, `wasix`, and the
  custom host).

## License

MIT
