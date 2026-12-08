# Same-app & deployment targets

[Back to Benchmarks index](../benchmarks.md)

The original `leptos_wasi` counter example (`benchmarks/compare`): a
server-rendered page with one lazy `#[island]` counter (`get_count`,
`increment_count`), an `/about` page for `islands-router` navigation, a JSON
`hello` server function, and split browser wasm. All servers run the same
application crate.

## Five-server comparison

Measured on `ultra` (including mailbox v2, `talc`, external `HydrationScripts`,
`deliver` mailbox completion, and lightweight SSR nested routing) with
[`bench.py`](../../benchmarks/compare/bench.py) (median of 3 rotated rounds,
req/s and p99).

### Counter page, req/s

| Server | 4 CPUs | 1 CPU |
|---|---:|---:|
| Axum | 31,735 | 8,520 |
| ntex | 31,617 | 8,067 |
| Original leptos_wasi, `wasmtime serve` | 22,104 | 5,549 |
| Lean, `wasmtime serve` | 35,620 | 8,982 |
| Lean, custom host | 61,584 | 14,449 |

### All endpoints, 4 server CPUs, 64 connections

req/s (p99).

| Endpoint | Axum | ntex | leptos_wasi (`wasmtime serve`) | Lean (`wasmtime serve`) | Lean (custom host) |
|---|---:|---:|---:|---:|---:|
| counter page | 31,735 (3.73 ms) | 31,617 (3.61 ms) | 22,104 (5.58 ms) | 35,620 (3.48 ms) | 61,584 (1.69 ms) |
| about page | 49,402 (2.37 ms) | 45,588 (2.65 ms) | 25,951 (4.97 ms) | 51,120 (2.46 ms) | 108,760 (0.98 ms) |
| islands-router nav | 48,086 (2.43 ms) | 45,709 (2.36 ms) | 24,801 (5.24 ms) | 46,575 (2.83 ms) | 107,127 (1.01 ms) |
| get_count | 220,238 (0.56 ms) | 268,515 (0.44 ms) | 51,842 (2.51 ms) | 66,541 (1.96 ms) | 275,087 (0.47 ms) |
| increment_count | 216,761 (0.60 ms) | 250,951 (0.49 ms) | 44,059 (3.00 ms) | 57,494 (2.26 ms) | 232,445 (0.51 ms) |
| hello (GET json) | 235,802 (0.57 ms) | 274,552 (0.43 ms) | 59,889 (2.25 ms) | 95,943 (1.36 ms) | 356,857 (1.25 ms) |
| static counter.js | 27,624 (4.03 ms) | 35,428 (5.28 ms) | 22,112 (5.61 ms) | 49,065 (2.35 ms) | 296,339 (3.18 ms) |

### All endpoints, 1 server CPU, 16 connections

| Endpoint | Axum | ntex | leptos_wasi (`wasmtime serve`) | Lean (`wasmtime serve`) | Lean (custom host) |
|---|---:|---:|---:|---:|---:|
| counter page | 8,520 (2.83 ms) | 8,067 (3.36 ms) | 5,549 (5.22 ms) | 8,982 (3.18 ms) | 14,449 (1.55 ms) |
| about page | 13,372 (1.53 ms) | 11,411 (2.54 ms) | 6,878 (4.24 ms) | 11,532 (2.35 ms) | 26,489 (0.92 ms) |
| islands-router nav | 12,960 (1.92 ms) | 10,713 (2.86 ms) | 6,435 (4.20 ms) | 11,410 (2.27 ms) | 26,888 (0.86 ms) |
| get_count | 68,979 (0.32 ms) | 68,208 (0.36 ms) | 12,989 (2.00 ms) | 14,757 (1.51 ms) | 67,062 (0.36 ms) |
| increment_count | 61,518 (0.40 ms) | 60,743 (0.38 ms) | 11,235 (2.25 ms) | 12,894 (1.86 ms) | 59,515 (0.30 ms) |
| hello (GET json) | 71,344 (0.27 ms) | 70,153 (0.32 ms) | 15,301 (1.81 ms) | 23,249 (1.26 ms) | 90,189 (0.24 ms) |
| static counter.js | 15,825 (2.08 ms) | 10,940 (8.42 ms) | 5,688 (5.25 ms) | 13,345 (1.96 ms) | 79,680 (0.29 ms) |

Peak RSS on 4 CPUs: Axum 12.6 MiB, ntex 19.8 MiB, original `leptos_wasi`
66.3 MiB, Lean (`wasmtime serve`) 67.8 MiB, Lean (custom host) 73.8 MiB.

**Reading it:**

- **Pages (custom host):** 1.94–2.23× faster than Axum and 1.95–2.39× faster
  than ntex on 4 CPUs (61.6k counter, 108.8k about, 107.1k nav).
- **Pages (`wasmtime serve`):** Lean on stock `wasmtime serve` beats original
  `leptos_wasi` on all 7/7 endpoints (1.61× on counter, 1.97× on about at 4
  CPUs) and also beats Axum and ntex on the counter and about pages.
- **Server functions (custom host):** faster than Axum on all three endpoints
  at 4 CPUs (`get_count` 1.25×, `increment_count` 1.07×, `hello` 1.51×). After
  the lazy SSR `Url` and `POST` fast-path changes
  ([PR #66](https://github.com/codeitlikemiley/leptos_wasi/pull/66)),
  head-to-head 4-CPU `bench.py` against ntex beats ntex on **all 7/7 endpoints**
  (`increment_count` 233,781 vs 217,349 = 1.08×; `get_count` 281,354 vs 249,175
  = 1.13×; `about` 105,978 vs 42,005 = 2.52×; `counter` 56,103 vs 29,430 = 1.91×).
- **Static files:** the custom host serves `/pkg` natively (`--assets`), so
  its row measures the host, not Leptos.

## Cloudflare Workers, Spin 4.3 (`WASIp3`), and Kubernetes AOT (1 CPU)

Same `compare-app` measured on 1 CPU (`-c 16`, 100% HTTP 200) across the
additional deployment targets added in PRs #67–#69:

| Endpoint | Lean (custom host AOT `.cwasm`) | Cloudflare Workers (`workerd`) | Spin 4.3 (`WASIp3`, `reuse=10000`) | Spin 4.3 (`WASIp2`) |
|---|---:|---:|---:|---:|
| counter page (`GET /`) | **15,768** | 6,172 | 4,933 (p99 5.39 ms) | 1,004 |
| about page (`GET /about`) | **26,869** | 8,678 | 5,702 (p99 5.73 ms) | 1,068 |
| islands-router nav | – | 8,396 | 5,514 (p99 4.08 ms) | 919 |
| `POST /api/get_count` | **77,189** | 11,487 | 6,299 (p99 3.41 ms) | 1,166 |
| `POST /api/increment_count` | **63,499** | 7,957 | 5,767 (p99 3.88 ms) | 1,149 |
| `GET /api/hello` (JSON) | **90,346** | 13,609 | 8,002 (p99 2.36 ms) | 1,255 |
| static `counter.js` | **78,392** | 11,625 | 7,856 (p99 5.64 ms) | 389 |

- **Kubernetes AOT `.cwasm` cold start** (`deploy/k8s/Dockerfile`, 65 MB
  uncompressed distroless nonroot image): `/readyz` **356.0 ms → 2.9 ms
  (124×)**; first HTTP 200 **359.7 ms → 4.5 ms (80×)**, with 0% throughput
  regression.
- **Spin 4.3 `WASIp3`** enables instance reuse (`wasi:http/handler@0.3.2`) and
  is **4.9×–20.2× faster** than Spin `WASIp2`.
- **Cloudflare Workers (`App::handle_web`)** bypasses `worker`'s `http::Request`
  bridge and lifts raw 1-CPU `workerd` throughput **2.21×–4.20×** over the
  bridged path.

## WASIX SSR tail latency (`wasmer 7.6.0`)

4 server CPUs (`0-3`), 4 client CPUs (`4-7`), `--llvm`, 64 connections, 2 s
warmup + 8 s measurement, median of 5 interleaved A/B rounds on
`benchmarks/compare/wasix` (after raising `ShardedWasixAlloc` `MAX_LOCAL_ALIGN`
to 4096 and enabling `reactive_graph/sandboxed-arenas` under the `wasix`
feature):

| Endpoint | Before (req/s / p99) | After (req/s / p99) | p99 speedup |
|---|---:|---:|---:|
| Counter page (`GET /`) | 25,623 / 35.14 ms | 29,351 / 7.51 ms (+14.6%) | 4.68× |
| About page (`GET /about`) | 49,760 / 14.53 ms | 49,567 / 4.77 ms (−0.4%) | 3.04× |
| Islands-router nav (`GET /about`) | 49,747 / 14.74 ms | 47,629 / 4.36 ms (−4.3%) | 3.38× |
| `GET /api/hello` (JSON) | 102,488 / 1.45 ms | 104,208 / 1.40 ms (+1.7%) | 1.03× |

See [`benchmarks/compare/wasix/README.md`](../../benchmarks/compare/wasix/README.md)
for full 7-endpoint numbers and root-cause details.

Raw data: [`results/4cpu`](../../benchmarks/compare/results/4cpu),
[`results/1cpu`](../../benchmarks/compare/results/1cpu).
