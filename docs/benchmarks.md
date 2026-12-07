# Benchmarks

Two sets of benchmarks, both reproducible from this repository:

| Set | What it compares | Setup |
|---|---|---|
| [Same-app comparison](#same-app-comparison) | One Leptos app on Axum, ntex, `wasmtime serve` and the custom host | [`benchmarks/compare`](../benchmarks/compare) |
| [Adapter and host](#adapter-and-host) | Adapter builds and host variants on a small bench app, plus native baselines | [`benchmarks/host`](../benchmarks/host) |

The browser recording of the comparison app on all five servers is on
[PR #57](https://github.com/codeitlikemiley/leptos_wasi/pull/57#issuecomment-7400155872).

## Methodology

- 8-CPU x86-64 Linux VM, Wasmtime 50.0.0, `oha` 1.17.0.
- Server pinned to CPUs 0–3, load generator to CPUs 4–7. One-CPU runs pin
  the server to CPU 0.
- Keep-alive connections: 64 on 4 CPUs, 16 on 1 CPU.
- Every endpoint is checked for 200 before it is measured. A run with any
  error or unexpected status is rejected.
- Stack order rotates between rounds. Tables show the median of 3 rounds
  unless stated otherwise.
- `wasmtime serve` runs a precompiled component with
  `-O opt-level=2 -C cache=y --max-instance-reuse-count 20000
  -S http-outgoing-body-buffer-chunks=64`.

**Load-generator ceiling.** One `oha` process on 4 CPUs sends about 390k
req/s. The host does the same with no wasm at all (`--static`), so any row
near that number shows the ceiling, not a ranking.

## Regression gate

Every feature was measured against the build before it, in the same run:

- Within 3% of base: pass.
- 3–5% lower: rerun with 5 rounds.
- Confirmed more than 5% lower: fix it or make it opt-in.

On 4 threads the fast paths sit at the ceiling and `wasmtime serve` varies
about ±7%, so small costs are invisible. `benchmarks/host/ab1.sh` runs one
custom-host worker on one CPU with 16 connections, where throughput is bound
by guest work and spread is about ±3%. That is the gate used for adapter
changes.

## Same-app comparison

The original leptos_wasi counter example: a server-rendered page with one
lazy `#[island]` counter (`get_count`, `increment_count`), an `/about` page
for `islands-router` navigation, a JSON `hello` server function and split
browser wasm. All five servers run the same crate.

### Latest five-server comparison

Measured on `ultra` (including mailbox v2, `talc`, external `HydrationScripts`,
`deliver` mailbox completion, and lightweight SSR nested routing) with
[`bench.py`](../benchmarks/compare/bench.py) (median of 3 rotated rounds,
req/s and p99).

#### Counter page, req/s

| Server | 4 CPUs | 1 CPU |
|---|---:|---:|
| Axum | 31,735 | 8,520 |
| ntex | 31,617 | 8,067 |
| Original leptos_wasi, `wasmtime serve` | 22,104 | 5,549 |
| Lean, `wasmtime serve` | 35,620 | 8,982 |
| Lean, custom host | 61,584 | 14,449 |

#### All endpoints, 4 server CPUs, 64 connections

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

#### All endpoints, 1 server CPU, 16 connections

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
- **Pages (`wasmtime serve`):** the earlier 7–10% gap vs original
  `leptos_wasi` is gone — Lean on stock `wasmtime serve` now beats original
  `leptos_wasi` on all 7/7 endpoints (1.61× on counter, 1.97× on about at 4
  CPUs) and also beats Axum and ntex on the counter and about pages.
- **Server functions (custom host):** faster than Axum on all three endpoints
  at 4 CPUs (`get_count` 1.25×, `increment_count` 1.07×, `hello` 1.51×) and
  within −7% to +30% of ntex in the 5-server run. After the lazy SSR `Url` and
  `POST` fast-path changes ([PR #66](https://github.com/codeitlikemiley/leptos_wasi/pull/66)),
  head-to-head 4-CPU `bench.py` against ntex beats ntex on **all 7/7 endpoints**
  (`increment_count` 233,781 vs 217,349 = 1.08×; `get_count` 281,354 vs 249,175
  = 1.13×; `about` 105,978 vs 42,005 = 2.52×; `counter` 56,103 vs 29,430 = 1.91×).
- **Static files:** the custom host serves `/pkg` natively (`--assets`), so
  its row measures the host, not Leptos.

### Cloudflare Workers, Spin 4.3 (WASIp3), and Kubernetes AOT (1 CPU)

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

Raw data: [`results/4cpu`](../benchmarks/compare/results/4cpu),
[`results/1cpu`](../benchmarks/compare/results/1cpu).

## Adapter and host

A small bench app (`benchmarks/guest`): `/plain` and `/json` are
`#[server]` functions, `/users/12345` a path-param server function, `/` a
routed SSR page and `/cached` the same page through `cache_ssr`.

### Adapter vs the original, `wasmtime serve`

req/s / p50 ms / p99 ms, 4 CPUs.

| Stack | `/plain` | `/json` | `/users/12345` | SSR `/` |
|---|---:|---:|---:|---:|
| Bare `wasi:http` guest (no Leptos) | 109,855 / 0.57 / 1.17 | 113,521 / 0.56 / 1.10 | 107,014 / 0.58 / 1.24 | – |
| Lean adapter | 102,406 / 0.61 / 1.29 | 100,836 / 0.62 / 1.29 | 109,804 / 0.57 / 1.19 | 63,446 / 0.99 / 2.04 |
| Original leptos_wasi | 63,012 / 0.99 / 2.09 | 62,722 / 0.99 / 2.12 | 70,098 / 0.90 / 1.89 | 43,322 / 1.46 / 2.99 |

Peak RSS: bare 25 MiB, lean 30–31 MiB, original 31–34 MiB.

### Host calls per warm request

Counted with `WASMTIME_LOG=trace` (`benchmarks/host/count-host-calls.sh`);
resource drops are not traced.

| Stack | `/plain` | `/json` | `/users/12345` | SSR `/` |
|---|---:|---:|---:|---:|
| Bare `wasi:http` guest | 9 | 9 | 9 | – |
| Lean adapter | 9 | 9 | 9 | 9 |
| Original leptos_wasi | 15 | 15 | 13 | 15 |

On the custom host, with the mailbox, the buffered paths above make 0 host
calls (counted with the host's `count-calls` feature); see
[optimizations](optimizations.md#mailbox-no-host-calls-for-ready-responses).

Paths that wait add only what they wait on:

| Path | Calls | Extra |
|---|---:|---|
| `/sleep` (server function awaiting a 20 ms timer) | 11 | `subscribe-duration`, `poll` |
| `/slow` (`<Suspense>` awaiting a 50 ms timer) | 12 | `subscribe-duration`, `poll`, a second write |

### Where uncached SSR time goes

| Variant of `/` | req/s |
|---|---:|
| `<Router>` + one `<Route>`, streamed (default) | 63,112 |
| Same, synchronous `to_html()` | 64,502 |
| Same page without `<Router>` | 97,856 (mean of 2) |
| `cache_ssr` (no render) | 109,661 |

`leptos_router` was about 21 of the 25 µs of CPU that uncached SSR adds.
That led to the [router patch](optimizations.md#patched-leptos_router):

| Endpoint | Patched router | Stock router |
|---|---:|---:|
| SSR `/` | 69,768 / 0.90 / 1.88 | 56,240 / 1.11 / 2.36 |
| Plaintext | 100,490 / 0.63 / 1.25 | 97,611 / 0.64 / 1.31 |
| SSR `/cached` | 104,852 / 0.59 / 1.25 | 110,448 / 0.57 / 1.16 |

Native per-request cost (`cargo test --release ssr_cost -- --ignored`):

| Variant | Stock | URL fast path | + server route path |
|---|---:|---:|---:|
| Routed `/` | 10,928 ns | 9,893 ns | 7,817 ns |
| Routed `/?a=1` | 11,547 ns | 10,591 ns | 8,092 ns |
| No router `/` | 938 ns | 945 ns | 935 ns |

### Custom host vs `wasmtime serve`

Same run, round 3 build, 4 CPUs.

| Endpoint | Custom host | Sync host (`a2509ba`) | `wasmtime serve` |
|---|---:|---:|---:|
| `/plain` | 364,846 / 0.17 / 0.34 | 386,260 / 0.16 / 0.30 | 101,599 / 0.61 / 1.31 |
| `/json` | 361,370 / 0.16 / 0.29 | 388,614 / 0.16 / 0.29 | 102,321 / 0.61 / 1.28 |
| `/users/12345` | 387,586 / 0.16 / 0.28 | 386,998 / 0.17 / 0.26 | 108,025 / 0.57 / 1.23 |
| SSR `/` | 138,606 / 0.47 / 0.78 | 173,749 / 0.33 / 1.03 | 63,369 / 0.99 / 2.06 |
| SSR `/cached` | 387,200 / 0.15 / 0.27 | 392,320 / 0.17 / 0.23 | 109,027 / 0.57 / 1.21 |
| Peak RSS | 49 MiB | 44 MiB | 31–34 MiB |

The shipped host is async: it can wait on timers and outbound HTTP without
blocking its worker. The sync host was an earlier version that could not.

Epoch interruption cost, separate run:

| Host | `/plain` | SSR `/` |
|---|---:|---:|
| Epoch interruption on (default) | 386,099 / 0.16 / 0.28 | 142,847 / 0.42 / 0.79 |
| `--no-epoch` | 376,740 / 0.17 / 0.32 | 165,692 / 0.38 / 0.53 |
| Sync host (`a2509ba`) | 389,971 / 0.16 / 0.28 | 177,838 / 0.36 / 0.71 |

`--epoch-path` (one worker, one CPU, 5 rounds) against the default host:
`/` +13.0%, `/json` +6.0%, `/cached` +8.9%.

### Native baselines

Same endpoints on ntex and Ruvel, separate run, 4 CPUs:

| Stack | `/plain` | `/json` | `/users/12345` | Peak RSS |
|---|---:|---:|---:|---:|
| ntex, native | 399,645 / 0.16 / 0.23 | 392,995 / 0.16 / 0.27 | 398,854 / 0.15 / 0.26 | 10 MiB |
| Ruvel, native | 368,517 / 0.16 / 0.36 | 370,457 / 0.16 / 0.38 | 361,215 / 0.17 / 0.44 | 7 MiB |
| Custom host | 375,406 / 0.17 / 0.33 | 368,820 / 0.17 / 0.32 | 389,985 / 0.16 / 0.28 | 49 MiB |
| Custom host, `--no-epoch` | 377,144 / 0.17 / 0.33 | 382,116 / 0.15 / 0.32 | 391,526 / 0.16 / 0.27 | 45 MiB |

All four are within about 8% and at the load-generator ceiling, so this
shows the sandboxed stack has caught up with native on these endpoints, not
which is faster.

### Feature gates

Each feature phase against the one before it. One worker on one CPU unless
noted; raw CSVs in [`benchmarks/host/results`](../benchmarks/host/results).

| Phase | Result |
|---|---|
| 0: host I/O, streaming, router patch on round 3 | Custom-host uncached SSR 133k → 175k req/s (4 CPUs) |
| 1–4: request handling, assets, `meta`, nonce | Every path within 3%; closest SSR `/` −2.9% over 5 rounds |
| 5: islands, split wasm | `/json` −0.3%, `/users/12345` +1.8%, `/` +0.9%, `/cached` +3.9% |
| 6: `islands-router` | Feature off: within 3%. On: islands example `/` about 70k → 54k req/s (4 CPUs) |
| 6 follow-up: tachys marker patch | Islands example `/` +4.1%, `/about` +3.3% |
| 7: route modes | Every path within 3%; an `Async` route is about 5% slower than out of order |
| 8: tracing, hardening | App code within 1.6% (`/cached` −3.1%, rerun +4.8%); host timeouts within 2% on `/json` (`/cached` −4.8%, rerun +1.8%) |
| Mailbox ABI ([PR #59](https://github.com/codeitlikemiley/leptos_wasi/pull/59)) | 1 CPU: `/json` +9.7%, `/users/12345` +13.8%, SSR `/` +7.3%, `/cached` +14.7%; compare `get_count` +8.6% (4 CPUs) |
| One-scan `<head>` ([PR #60](https://github.com/codeitlikemiley/leptos_wasi/pull/60)) | Compare custom host (1 CPU / 4 CPUs): counter +24.1% / +20.5%, about +31.9% / +33.3%, nav +32.9% / +34.5%; `wasmtime serve` counter +7.6% (1 CPU) |
| Direct TLS HTTP/1.1 ([PR #83](https://github.com/codeitlikemiley/leptos_wasi/pull/83)) | Cleartext `ab1.sh` (1 CPU): `/json` −0.05%, `/users/12345` +0.01%, `/` −1.83%, `/cached` −0.86% |
| Direct TLS HTTP/2 + ALPN fallback ([PR #84](https://github.com/codeitlikemiley/leptos_wasi/pull/84)) | Cleartext `ab1.sh` (1 CPU): `/json` −2.33%, `/users/12345` +0.54%, `/` +0.43%, `/cached` +0.37%; compare 1-CPU POSTs: `get_count` −0.88%, `increment_count` −1.79% |

### Wasmtime `Config` sweep (`wasmtime serve`)

| Config | Plaintext | SSR `/` | Peak RSS (MiB) |
|---|---:|---:|---:|
| Baseline | 100,800 | 62,353 | 31–33 |
| `pooling-allocator=y` | 101,997 | 64,041 | 30 |
| Pooling + 64 MiB memory, 1 MiB tables and stacks resident, 1000 warm slots | 96,182 | 64,668 | 63–65 |
| `memory-reservation=8G`, `memory-guard-size=4G`, `memory-may-move=n` | 99,864 | 59,530 | 30–32 |
| `-C inlining=y` | 99,978 | 53,676 | 32 |
| All of the above | 103,931 | 55,265 | 55–63 |
| 8 worker threads on 4 CPUs | 90,308 | 58,605 | 32 |

No setting gives a gain outside the ±5% spread.

### WASIX SSR tail latency (`wasmer 7.6.0`)

4 server CPUs (`0-3`), 4 client CPUs (`4-7`), `--llvm`, 64 connections, 2 s warmup + 8 s measurement, median of 5 interleaved A/B rounds on `benchmarks/compare/wasix` (after raising `ShardedWasixAlloc` `MAX_LOCAL_ALIGN` to 4096 and enabling `reactive_graph/sandboxed-arenas` under the `wasix` feature):

| Endpoint | Before (req/s / p99) | After (req/s / p99) | p99 speedup |
|---|---:|---:|---:|
| Counter page (`GET /`) | 25,623 / 35.14 ms | 29,351 / 7.51 ms (+14.6%) | 4.68× |
| About page (`GET /about`) | 49,760 / 14.53 ms | 49,567 / 4.77 ms (−0.4%) | 3.04× |
| Islands-router nav (`GET /about`) | 49,747 / 14.74 ms | 47,629 / 4.36 ms (−4.3%) | 3.38× |
| `GET /api/hello` (JSON) | 102,488 / 1.45 ms | 104,208 / 1.40 ms (+1.7%) | 1.03× |

See [`benchmarks/compare/wasix/README.md`](../benchmarks/compare/wasix/README.md) for full 7-endpoint numbers and root-cause details.

### Direct TLS (HTTP/1.1 and HTTP/2)

All 7 `benchmarks/compare` endpoints on `lean-wasmtime-host` (`2bacb75`, 4 server CPUs `0-3`, 4 client CPUs `4-7`, 100% HTTP 200, 0 errors). Cleartext HTTP/1.1 uses 5 rotated interleaved rounds (`-c 64`); HTTPS HTTP/1.1 (`-c 64`) and multiplexed HTTPS HTTP/2 (`-c 4 -p 16`, 64 concurrent streams) use 3 interleaved rounds:

| Endpoint | Cleartext HTTP/1.1 (req/s / p99) | HTTPS HTTP/1.1 (req/s / p99) | HTTPS HTTP/2 (req/s / p99) |
|---|---:|---:|---:|
| counter page (`GET /`) | 60,352 / 1.77 ms | 53,000 / 2.27 ms | 30,714 / 3.09 ms |
| about page (`GET /about`) | 112,208 / 0.91 ms | 93,124 / 1.25 ms | 84,094 / 1.42 ms |
| islands-router nav (`GET /about`) | 111,992 / 0.91 ms | 96,169 / 1.26 ms | 79,132 / 2.08 ms |
| `POST /api/get_count` | 281,446 / 0.43 ms | 241,215 / 0.52 ms | 201,781 / 0.54 ms |
| `POST /api/increment_count` | 238,147 / 0.51 ms | 205,149 / 0.62 ms | 161,749 / 0.66 ms |
| `GET /api/hello` (JSON) | 360,064 / 0.41 ms | 296,481 / 1.23 ms | 254,354 / 0.44 ms |
| static `counter.js` | 315,705 / 1.59 ms | 96,612 / 3.85 ms | 109,545 / 1.11 ms |

On the `benchmarks/host` parity app (`lean-core.wasm`, 4 CPUs, 64 concurrent requests, 3 rounds), multiplexed HTTPS HTTP/2 (`-c 4 -p 16`) reached 326k req/s (0.40 ms p99) on `/json` and 357k req/s (0.37 ms p99) on `/users/12345`.

### Production primitives regression check (`ultra` `8b44383` vs candidate)

Interleaved 3-round A/B check across all 7 `benchmarks/compare` endpoints (100% HTTP 200, 0 errors) confirming zero hot-path regression from per-instance ChaCha20 CSPRNG, `lean:crypto/v1`, explicit guest env, full outbound HTTP, and opt-in `--compress` (disabled by default):

| Endpoint | 4-CPU HTTP/1.1 (`-c 64`) | 4-CPU HTTPS H1 (`-c 64`) | 1-CPU HTTPS H2 (`-c 4 -p 4`, zero skew) |
|---|---:|---:|---:|
| counter page (`GET /`) | 60,011 (+3.45%) | 53,876 (+3.29%) | 14,785 (+1.88%) |
| about page (`GET /about`) | 108,692 (+7.82%) | 92,111 (−4.33%) | 25,881 (+1.64%) |
| islands-router nav (`GET /about`) | 106,634 (−0.44%) | 90,348 (+2.56%) | 25,338 (+0.19%) |
| `POST /api/get_count` | 276,399 (−1.98%) | 234,069 (+0.24%) | 75,597 (−0.07%) |
| `POST /api/increment_count` | 236,555 (+0.69%) | 203,805 (+2.34%) | 59,679 (+0.37%) |
| `GET /api/hello` (JSON) | 366,813 (+6.46%) | 297,484 (+8.38%) | 97,927 (+2.41%) |
| static `counter.js` | 315,175 (+11.77%) | 94,893 (−0.37%) | 34,247 (−0.64%) |

With `--compress` enabled on `benchmarks/compare`, `GET /` compresses dynamically to 1,465 bytes (`content-encoding: br`, `vary: accept-encoding`) or 1,696 bytes (`gzip`), and `GET /about` compresses to 718 bytes (`br`).

### Host-accelerated crypto (`lean:crypto/v1`) vs pure-Wasm software crypto

Interleaved 3-round A/B benchmark of [`benchmarks/crypto`](../benchmarks/crypto) on `lean-wasmtime-host` (4 CPUs `0-3`, `-c 32`, `--no-epoch`, `--env SESSION_SECRET=...`, 100% HTTP 200, 0 errors), comparing the same `wasm32-wasip2` guest built with `--features crypto` (pure-Rust Wasm) vs `--features host-crypto` (native `ring` / AES-NI / SHA-NI via `lean:crypto/v1`):

| Workload | Software Wasm (req/s / p99) | Host `lean:crypto/v1` (req/s / p99) | Speedup |
|---|---:|---:|---:|
| `/session/gcm` (4 KiB AES-256-GCM seal + open + CSPRNG nonce) | 13,901 / 4.50 ms | 247,940 / 0.23 ms | **17.84×** |
| `/session/cbc` (4 KiB AES-256-CBC + HMAC-SHA256 + CSPRNG IV) | 13,462 / 3.24 ms | 89,291 / 0.68 ms | **6.63×** |
| `/session/sha256` (64 KiB SHA-256 digest) | 12,466 / 4.22 ms | 20,297 / 3.94 ms | **1.63×** |

### TLS SNI, hot-reload & observability regression check (`ultra` `91b12b2` vs candidate)

Interleaved 3-round A/B check across all 7 `benchmarks/compare` endpoints (100% HTTP 200, 0 errors) confirming zero hot-path regression from `DynamicCertResolver` (per-tenant SNI + hot-reload) and `track_metrics`-gated protocol/compression/reload counters:

| Endpoint | 4-CPU HTTP/1.1 (`-c 64`) | 4-CPU HTTPS H1 (`-c 64`) | 1-CPU HTTPS H2 (`-c 4 -p 4`, zero skew) |
|---|---:|---:|---:|
| counter page (`GET /`) | 61,536 (−2.06%) | 54,730 (+1.92%) | 38,214 (+0.07%) |
| about page (`GET /about`) | 113,852 (−0.31%) | 99,197 (+0.69%) | 48,810 (+0.89%) |
| islands-router nav (`GET /about`) | 111,995 (−0.86%) | 96,313 (−2.58%) | 47,758 (+1.21%) |
| `POST /api/get_count` | 294,579 (−1.40%) | 247,311 (+5.94%) | 92,287 (−1.38%) |
| `POST /api/increment_count` | 245,857 (−0.47%) | 211,892 (−0.06%) | 79,920 (+1.90%) |
| `GET /api/hello` (JSON) | 371,832 (+1.16%) | 308,710 (+3.76%) | 111,949 (+0.75%) |
| static `counter.js` | 323,643 (−1.58%) | 95,540 (−0.20%) | 55,967 (+0.23%) |

### Direct HTTP/3 (QUIC) over TLS

All 7 `benchmarks/compare` endpoints on `lean-wasmtime-host --http3` (100% HTTP 200, 0 errors, median of 3 rounds with a native Rust `quinn` + `h3` client pinned to CPUs `4-7`). Four-CPU runs pin the server to CPUs `0-3` using 16 distinct client UDP sockets × 4 streams (64 concurrent streams distributed across the 4 `SO_REUSEPORT` workers); 1-CPU runs pin the server to CPU `0` using 4 sockets × 4 streams (16 concurrent streams):

| Endpoint | 4-CPU HTTPS HTTP/3 (req/s / p99) | 1-CPU HTTPS HTTP/3 (req/s / p99) | 1-CPU HTTP/1.1 regression (`ultra` `f4d9813` vs candidate) |
|---|---:|---:|---:|
| counter page (`GET /`) | 40,978 / 4.16 ms | 14,665 / 1.65 ms | 16,760 (−0.73%) |
| about page (`GET /about`) | 69,262 / 1.89 ms | 25,620 / 0.75 ms | 31,109 (+9.27%) |
| islands-router nav (`GET /about`) | 66,417 / 1.94 ms | 23,618 / 0.88 ms | 31,049 (+1.61%) |
| `POST /api/get_count` | 147,669 / 0.97 ms | 57,790 / 0.37 ms | 74,057 (+0.54%) |
| `POST /api/increment_count` | 121,870 / 0.99 ms | 48,713 / 0.48 ms | 66,249 (+1.31%) |
| `GET /api/hello` (JSON) | 162,363 / 0.82 ms | 62,406 / 0.43 ms | 80,722 (−0.53%) |
| static `counter.js` | 63,256 / 2.19 ms | 22,964 / 0.95 ms | 72,967 (−0.87%) |

The 1-CPU HTTP/1.1 regression column is the median of 5 rotated interleaved rounds (`-c 16`, `--http3` off), confirming zero hot-path regression across all 7 endpoints (within −0.87% to +9.27%).

## Reproduce

- Same-app comparison: [`benchmarks/compare/README.md`](../benchmarks/compare/README.md)
- Adapter and host, including the A/B gate:
  [`benchmarks/host/README.md`](../benchmarks/host/README.md)
