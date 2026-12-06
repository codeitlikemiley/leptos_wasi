# WASIX / Wasmer Edge (`compare-wasix`)

The shared Leptos comparison app (counter SSR page with lazy `#[island]`, `/about`, `islands-router`, `get_count`/`increment_count` POST server functions, JSON `/api/hello`, and embedded split `/pkg` assets) compiled for **WASIX** (`wasm32-wasmer-wasi`) using `leptos-wasi-lean`'s `wasix` feature and a per-thread lock-free `talc` global allocator (`src/alloc.rs`).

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
# Using wasmer.toml in this directory (add --llvm for peak throughput)
wasmer run --llvm --net . --env PORT=8080

# Or directly from the compiled .wasm
wasmer run --llvm --net --env PORT=8080 \
  target/wasm32-wasmer-wasi/release/compare-wasix.wasm
```

## Deploy to Wasmer Edge

`wasmer.toml` and `app.yaml` are configured for Wasmer Edge (`wasmer deploy` — requires a logged-in Wasmer account).

## Multi-core scaling note (`src/alloc.rs`)

Under `wasm32-wasmer-wasi`, musl's default `malloc` uses a single global lock across all WASIX threads. On allocation-heavy SSR routes, that global lock caused 4-CPU `GET /` to regress to 4,009 req/s. Replacing it with `ShardedWasixAlloc` (per-thread unsynchronized `TalcCell` arenas with a remote-free inbox for cross-thread drops) paired with `leptos_wasi_lean::wasix`'s reusable worker thread pool improved 4-CPU `GET /` by **7.7×** (`4,009` → `31,062 req/s`) and achieves **3.6×–4.6×** scaling across 4 CPUs.

## Measured performance (`wasmer 7.6.0`)

Verified with `benchmarks/compare/browser_test.py` (`PASS wasix`) and `oha` (`--http-version 1.1`, 100% HTTP 200) on an 8-CPU x86-64 Linux VM:

| Endpoint | 1 CPU (`--llvm`, `-c 16`) | 4 CPUs (`--cranelift`, `-c 64`) | 4 CPUs (`--llvm`, `-c 64`) |
|---|---:|---:|---:|
| Counter page (`GET /`) | **8,270 req/s** | 27,300 req/s | **31,062 req/s** |
| About page (`GET /about`) | **12,572 req/s** | 52,117 req/s | **56,135 req/s** |
| Islands-router nav (`GET /about`) | **12,754 req/s** | 52,728 req/s | **58,377 req/s** |
| `POST /api/get_count` | **28,908 req/s** | 104,189 req/s | **108,284 req/s** |
| `POST /api/increment_count` | **26,527 req/s** | 97,152 req/s | **102,817 req/s** |
| `GET /api/hello` (JSON) | **31,546 req/s** | 108,606 req/s | **112,045 req/s** |
| Static `counter.js` | **31,047 req/s** | 107,633 req/s | **111,578 req/s** |

On 4 CPUs with `--llvm`, single-process WASIX on `wasmer 7.6.0` beats native Axum and native ntex on `/about`, `islands-router` navigation, and static assets, and matches them on the counter page (`31,062` vs `31,735` Axum / `31,617` ntex). On 1 CPU, it outperforms both Cloudflare Workers (`workerd`) and Spin 4.3 (`WASIp3`) on all 7/7 endpoints.
