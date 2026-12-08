# leptos_wasi

Leptos on WebAssembly servers — **faster than native Axum and ntex** on SSR pages, with sandboxed memory limits, timeouts, and multi-runtime deployment across **Kubernetes**, **Wasmtime**, **Spin 4.x / SpinKube (WASIp3)**, **WASIX / Wasmer Edge**, and **Cloudflare Workers**.

- **Adapter (`leptos-wasi-lean`):** runs a Leptos app on `wasi:http` Preview 2 (`wasi`, default), WASI Preview 3 (`wasip3`), WASIX (`wasix`), or Cloudflare Workers (`workers`).
- **Custom host (`lean-wasmtime-host` in `host/`):** Kubernetes-ready Wasmtime server with AOT `.cwasm` (**2.9 ms** `/readyz`, **4.5 ms** first HTTP 200), direct TLS (HTTP/2, HTTP/1.1, opt-in HTTP/3 QUIC), SNI cert hot-reload, multi-tenant routing, `lean:crypto/v1`, Prometheus `/metrics`, and graceful `SIGTERM` drain.

<p align="center">
  <a href="docs/assets/demo.mp4">
    <img src="docs/assets/demo-fallback.png" alt="leptos_wasi starter home, centered counter, and runtime guides demo (click to play video)" width="100%" />
  </a>
  <br />
  <sub>
    <a href="docs/assets/demo.mp4">Watch demo video (MP4, 429 KiB)</a> · Starter Home, Centered Counter, Light/Dark mode, and interactive Runtime Guides
  </sub>
</p>

## Get started

Requires Rust (`rust-toolchain.toml`) with the `wasm32-wasip2` target and [`wasm-tools`](https://github.com/bytecodealliance/wasm-tools).

### Run the demo

```sh
./scripts/setup-dev.sh
./scripts/run-counter-demo.sh
```

Serves `http://127.0.0.1:8090` by default (`PORT=...` to override).

### Build your own app

**1. Add dependencies** (`Cargo.toml`):

```toml
[lib]
crate-type = ["cdylib"]

[dependencies]
leptos = { version = "=0.8.22", features = ["ssr"] }
leptos-wasi-lean = { git = "https://github.com/codeitlikemiley/leptos_wasi", branch = "main" }
wasi = "=0.14.7"

[patch.crates-io]
leptos_router = { git = "https://github.com/codeitlikemiley/leptos_wasi", branch = "main" }
tachys = { git = "https://github.com/codeitlikemiley/leptos_wasi", branch = "main" }
# Only for apps that use `App::meta`.
leptos_meta = { git = "https://github.com/codeitlikemiley/leptos_wasi", branch = "main" }
```

**2. Export the handler** (`src/lib.rs`):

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

**3. Build and run:**

```sh
# Build the WASI component
cargo build --release --target wasm32-wasip2

# Option A: run on any standard wasi:http host
wasmtime serve -S cli target/wasm32-wasip2/release/my_app.wasm

# Option B: extract core module & run on the custom host (with optional AOT .cwasm)
wasm-tools component unbundle target/wasm32-wasip2/release/my_app.wasm \
  --module-dir core -o core/shell.wasm
cargo build --release --manifest-path host/Cargo.toml
host/target/release/lean-wasmtime-host --precompile core/app.cwasm core/unbundled-module0.wasm
host/target/release/lean-wasmtime-host --threads auto --admin-addr 127.0.0.1:9090 \
  --addr 127.0.0.1:8080 core/app.cwasm
```

See [docs/getting-started.md](docs/getting-started.md) for browser assets, islands, and target-specific entrypoints, and [examples/](examples/) for complete `islands`, `hydrate`, and `cf-counter` apps.

## Supported deployment targets

| Target | Cargo feature | Guide / Example |
|---|---|---|
| **Custom Wasmtime host & Kubernetes** (AOT `.cwasm`, HTTP/1.1, HTTPS H2/H3, Prometheus, HPA/KEDA) | `wasi` (default) | [deploy/k8s/README.md](deploy/k8s/README.md), [docs/custom-host.md](docs/custom-host.md) |
| **Kubernetes `RuntimeClass: lean` shim** (`containerd-shim-lean-v1`, **3.52 MB** `FROM scratch` Wasm OCI) | `wasi` (default) | [deploy/k8s/shim/README.md](deploy/k8s/shim/README.md) |
| **Standard `wasi:http` Preview 2** (`wasmtime serve`, Spin) | `wasi` (default) | [docs/getting-started.md](docs/getting-started.md) |
| **Spin 4.x / SpinKube (WASIp3)** (`wasi:http/handler@0.3.2`) | `wasip3` | [benchmarks/compare/spin-p3](benchmarks/compare/spin-p3) |
| **Cloudflare Workers** (`wasm32-unknown-unknown`, direct Web API, Durable Objects) | `workers` | [examples/cf-counter](examples/cf-counter), [benchmarks/compare/workers](benchmarks/compare/workers) |
| **WASIX / Wasmer Edge** (`wasm32-wasmer-wasi`, direct TCP HTTP/1.1) | `wasix` | [benchmarks/compare/wasix](benchmarks/compare/wasix) |

## Benchmarks

Same Leptos counter app (SSR with lazy `#[island]`, `/about`, `islands-router`, `get_count` / `increment_count` server functions, JSON `hello`, and static `counter.js`), 4 server CPUs (`0-3`), 4 client CPUs (`4-7`), median of 3 rotated rounds, 64 concurrent requests/streams, 100% HTTP 200 (req/s, p99):

| Endpoint | **Lean HTTP/1.1** | **Lean HTTPS H2** | **Lean HTTPS H3** | Axum (native) | ntex (native) |
|---|---:|---:|---:|---:|---:|
| Counter page (`GET /`) | **62,371** (1.66 ms) | 59,143 (2.21 ms) | 52,765 (1.85 ms) | 32,858 (3.53 ms) | 31,834 (3.52 ms) |
| About page (`GET /about`) | **113,448** (0.72 ms) | 103,278 (1.28 ms) | 93,255 (1.35 ms) | 50,389 (2.29 ms) | 46,080 (2.42 ms) |
| Islands-router nav | **113,179** (0.77 ms) | 102,619 (1.08 ms) | 90,347 (1.24 ms) | 49,956 (2.30 ms) | 45,820 (2.42 ms) |
| `POST /api/get_count` | **294,912** (0.38 ms) | 260,477 (0.44 ms) | 173,909 (0.85 ms) | 220,576 (0.59 ms) | 284,006 (0.37 ms) |
| `POST /api/increment_count` | 244,453 (0.42 ms) | 226,053 (0.52 ms) | 162,347 (0.87 ms) | 207,412 (0.63 ms) | **246,608** (0.41 ms) |
| `GET /api/hello` (JSON) | **362,226** (0.56 ms) | 331,430 (0.38 ms) | 195,356 (0.63 ms) | 231,248 (0.51 ms) | 284,423 (0.35 ms) |
| Static `counter.js` | **305,195** (3.25 ms) | 116,952 (1.23 ms) | 80,105 (1.55 ms) | 27,586 (4.02 ms) | 34,459 (5.23 ms) |

- **AOT `.cwasm` cold start:** **2.9 ms** `/readyz`, **4.5 ms** first HTTP 200 (124× / 80× faster than JIT `.wasm`).
- **Simulated WAN (`tc netem`):** HTTPS HTTP/3 cuts cold-connection p50 latency by **31–32%** and delivers up to **1.66×** throughput over HTTP/2 under packet loss.
- **Full benchmark suite:** [docs/benchmarks.md](docs/benchmarks.md) (index & methodology) — [same-app & all deployment targets](docs/benchmarks/same-app.md), [H1/H2/H3 localhost & WAN transports](docs/benchmarks/transports.md), [host crypto & compression](docs/benchmarks/crypto.md), and [adapter & regression history](docs/benchmarks/adapter-and-history.md).

## Documentation

All feature details, operational flags, and architecture notes live in `docs/`:

| Guide | Contents |
|---|---|
| [Getting started](docs/getting-started.md) | Requirements, project setup, browser assets, and target entrypoints |
| [Adapter](docs/adapter.md) | Routing, server functions, SSR/streaming, static assets, CSP nonces, islands, Cargo features (`wasi`, `wasip3`, `wasix`, `workers`, `crypto`, `host-crypto`), request contract |
| [Custom host](docs/custom-host.md) | CLI/env flags, TLS/HTTP/2/HTTP/3, SNI cert hot-reload, multi-tenant routing, guest env, `lean:crypto/v1`, outbound HTTP, `--compress`, Prometheus metrics, JSON logs, limits |
| [Kubernetes deployment](deploy/k8s/README.md) | Distroless AOT OCI image, `Deployment`, `Service`, `PDB`, HPA, and KEDA autoscaling |
| [containerd shim](deploy/k8s/shim/README.md) | `containerd-shim-lean-v1`, `FROM scratch` Wasm OCI image, and `RuntimeClass: lean` |
| [Benchmarks](docs/benchmarks.md) | Methodology, regression gate, and per-topic benchmark reports |
| [Optimizations](docs/optimizations.md) | Measured breakdown of each adapter and host optimization |
| [Changelog](CHANGELOG.md) | Release highlights and version history |

## License

MIT
