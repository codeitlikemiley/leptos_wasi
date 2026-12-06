# WASIX / Wasmer Edge (`compare-wasix`)

The shared Leptos comparison app (counter SSR page with lazy `#[island]`, `/about`, `islands-router`, `get_count`/`increment_count` POST server functions, JSON `/api/hello`, and embedded split `/pkg` assets) compiled for **WASIX** (`wasm32-wasmer-wasi`) using `leptos-wasi-lean`'s `wasix` feature.

## Build

Requires the prebuilt WASIX Rust toolchain (`wasix-org/rust`, verified with `v2026-09-18.1+rust-1.97`) and the browser assets in `../target/site/pkg`:

```sh
# 1. Build split browser assets once (if ../target/site/pkg is missing)
(cd ../app && cargo leptos build --release --split --frontend-only)

# 2. Build the WASIX guest binary (~2.4 MB)
RUSTC=/path/to/wasix-rust/bin/rustc \
  cargo build --release --target wasm32-wasmer-wasi
```

## Run locally with Wasmer

```sh
# Using wasmer.toml in this directory
wasmer run --net . --env PORT=8080

# Or directly from the compiled .wasm
wasmer run --net --env PORT=8080 \
  target/wasm32-wasmer-wasi/release/compare-wasix.wasm
```

## Deploy to Wasmer Edge

`wasmer.toml` and `app.yaml` are configured for Wasmer Edge (`wasmer deploy` — requires a logged-in Wasmer account).

## Measured performance (`wasmer 7.6.0`)

Verified with `benchmarks/compare/browser_test.py` (`PASS wasix`) and `oha` (`--http-version 1.1`, 100% HTTP 200) on an 8-CPU x86-64 Linux VM:

| Endpoint | 1 CPU (`taskset -c 0`, `-c 16`) | 4 CPUs (`taskset -c 0-3`, `-c 64`) |
|---|---:|---:|
| Counter page (`GET /`) | **6,318 req/s** | 4,009 req/s |
| About page (`GET /about`) | **10,911 req/s** | **12,222 req/s** |
| Islands-router nav (`GET /about`) | **11,129 req/s** | **11,903 req/s** |
| `POST /api/get_count` | **24,660 req/s** | **58,292 req/s** |
| `POST /api/increment_count` | **24,388 req/s** | **46,109 req/s** |
| `GET /api/hello` (JSON) | **26,543 req/s** | **67,320 req/s** |
| Static `counter.js` | **28,691 req/s** | **86,769 req/s** |

On 1 CPU, WASIX on `wasmer 7.6.0` outperforms both Cloudflare Workers (`workerd`) and Spin 4.3 (`WASIp3`) on all 7/7 endpoints (2.0×–3.1× faster than Workers and 3.3×–4.2× faster than Spin WASIp3 on API/static endpoints). On 4 CPUs, `GET /` currently scales below 1 CPU due to multi-thread contention in WASIX on `<Suspense>` / `any_spawner` at `-c 64`, while API and static endpoints scale to 46k–87k req/s.
