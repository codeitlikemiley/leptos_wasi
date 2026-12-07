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

Full methodology, latency, memory, and per-optimization breakdowns are in
[docs/benchmarks.md](docs/benchmarks.md) and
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

## Get started

You need Rust (the version in `rust-toolchain.toml`) with the `wasm32-wasip2`
target, and [`wasm-tools`](https://github.com/bytecodealliance/wasm-tools).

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
  natively by the custom host (`--assets`), with path traversal checks.
- Outbound HTTP/HTTPS, timers and streamed responses.
- Request limits: body size, `Content-Length` checks and timeouts.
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
| [Benchmarks](docs/benchmarks.md) | All 1-CPU and 4-CPU results, methodology, and how to reproduce them |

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
