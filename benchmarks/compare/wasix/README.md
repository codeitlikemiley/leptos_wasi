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

## Multi-core scaling & SSR tail latency (`src/alloc.rs`, `wasix` feature)

Under `wasm32-wasmer-wasi`, musl's default `malloc` uses a single global lock across all WASIX threads. On allocation-heavy SSR routes, that global lock caused 4-CPU `GET /` to regress to 4,009 req/s. Replacing it with `ShardedWasixAlloc` (per-thread unsynchronized `TalcCell` arenas with a remote-free inbox for cross-thread drops) paired with `leptos_wasi_lean::wasix`'s reusable worker thread pool improved 4-CPU `GET /` by **7.7×** (`4,009` → `31,062 req/s`) and achieves **3.6×–4.6×** scaling across 4 CPUs.

Two further cross-thread lock-contention bottlenecks drove SSR p99 tail latency (35 ms on `GET /`, 14.5 ms on `/about` vs 1.4–1.7 ms on API/static endpoints):

1. **Over-aligned SSR allocations bypassing `ShardedWasixAlloc`**: SSR routes allocate `(size=256, align=64)` blocks that exceeded the original 16-byte alignment limit and fell back to musl's globally locked `System` allocator. Claiming 4096-aligned arena chunks (`MAX_LOCAL_ALIGN = 4096`) keeps aligned blocks up to 4 KiB on the lock-free per-thread `talc` heap.
2. **Global `reactive_graph` arena `RwLock`**: without `reactive_graph/sandboxed-arenas`, all WASIX worker threads contend on a single process-wide `RwLock<ArenaMap>` when creating/dropping signals, actions, and effects. Enabling `reactive_graph/sandboxed-arenas` under `leptos-wasi-lean`'s `wasix` feature gives each request's `Owner::new_root` an isolated arena while keeping zero overhead on single-threaded `wasi` / `wasip3` / `workers` builds.

## Measured performance (`wasmer 7.6.0`)

Verified with `benchmarks/compare/browser_test.py` (`PASS wasix`) and `oha` (`--http-version 1.1`, 100% HTTP 200) on an 8-CPU x86-64 Linux VM (4 server CPUs pinned `0-3`, 4 client CPUs `4-7`, `-c 64`, 2s warmup + 8s measurement, median of 5 interleaved A/B rounds comparing `ultra` before vs after the SSR p99 fixes):

| Endpoint | Before (req/s / p99) | After (req/s / p99) | p99 speedup |
|---|---:|---:|---:|
| Counter page (`GET /`) | 25,623 / 35.14 ms | **29,351 / 7.51 ms** (+14.6%) | **4.68×** |
| About page (`GET /about`) | 49,760 / 14.53 ms | **49,567 / 4.77 ms** (−0.4%) | **3.04×** |
| Islands-router nav (`GET /about`) | 49,747 / 14.74 ms | **47,629 / 4.36 ms** (−4.3%) | **3.38×** |
| `POST /api/get_count` | 98,132 / 1.66 ms | 95,422 / **1.53 ms** (−2.8%) | 1.09× |
| `POST /api/increment_count` | 93,187 / 1.56 ms | 89,864 / 1.76 ms (−3.6%) | 0.89× |
| `GET /api/hello` (JSON) | 102,488 / 1.45 ms | **104,208 / 1.40 ms** (+1.7%) | 1.03× |
| Static `counter.js` | 97,651 / 1.60 ms | 87,880 / 2.08 ms (peak 104,033 / 1.27 ms) | — |

On 4 CPUs with `--llvm`, single-process WASIX on `wasmer 7.6.0` achieves single-digit millisecond SSR p99 across all pages while preserving API/static throughput within VM jitter.
