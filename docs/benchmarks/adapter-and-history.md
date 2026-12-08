# Adapter, host internals & regression history

[Back to Benchmarks index](../benchmarks.md)

A small bench app (`benchmarks/guest`): `/plain` and `/json` are `#[server]`
functions, `/users/12345` a path-param server function, `/` a routed SSR page,
and `/cached` the same page through `cache_ssr`.

## Adapter vs the original, `wasmtime serve`

req/s / p50 ms / p99 ms, 4 CPUs.

| Stack | `/plain` | `/json` | `/users/12345` | SSR `/` |
|---|---:|---:|---:|---:|
| Bare `wasi:http` guest (no Leptos) | 109,855 / 0.57 / 1.17 | 113,521 / 0.56 / 1.10 | 107,014 / 0.58 / 1.24 | – |
| Lean adapter | 102,406 / 0.61 / 1.29 | 100,836 / 0.62 / 1.29 | 109,804 / 0.57 / 1.19 | 63,446 / 0.99 / 2.04 |
| Original leptos_wasi | 63,012 / 0.99 / 2.09 | 62,722 / 0.99 / 2.12 | 70,098 / 0.90 / 1.89 | 43,322 / 1.46 / 2.99 |

Peak RSS: bare 25 MiB, lean 30–31 MiB, original 31–34 MiB.

## Host calls per warm request

Counted with `WASMTIME_LOG=trace` (`benchmarks/host/count-host-calls.sh`);
resource drops are not traced.

| Stack | `/plain` | `/json` | `/users/12345` | SSR `/` |
|---|---:|---:|---:|---:|
| Bare `wasi:http` guest | 9 | 9 | 9 | – |
| Lean adapter | 9 | 9 | 9 | 9 |
| Original leptos_wasi | 15 | 15 | 13 | 15 |

On the custom host, with the mailbox, the buffered paths above make 0 host
calls (counted with the host's `count-calls` feature); see
[optimizations](../optimizations.md#mailbox-no-host-calls-for-ready-responses).

Paths that wait add only what they wait on:

| Path | Calls | Extra |
|---|---:|---|
| `/sleep` (server function awaiting a 20 ms timer) | 11 | `subscribe-duration`, `poll` |
| `/slow` (`<Suspense>` awaiting a 50 ms timer) | 12 | `subscribe-duration`, `poll`, a second write |

## Where uncached SSR time goes

| Variant of `/` | req/s |
|---|---:|
| `<Router>` + one `<Route>`, streamed (default) | 63,112 |
| Same, synchronous `to_html()` | 64,502 |
| Same page without `<Router>` | 97,856 (mean of 2) |
| `cache_ssr` (no render) | 109,661 |

`leptos_router` was about 21 of the 25 µs of CPU that uncached SSR adds. That
led to the [router patch](../optimizations.md#patched-leptos_router):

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

## Custom host vs `wasmtime serve`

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

## Native baselines

Same endpoints on ntex and Ruvel, separate run, 4 CPUs:

| Stack | `/plain` | `/json` | `/users/12345` | Peak RSS |
|---|---:|---:|---:|---:|
| ntex, native | 399,645 / 0.16 / 0.23 | 392,995 / 0.16 / 0.27 | 398,854 / 0.15 / 0.26 | 10 MiB |
| Ruvel, native | 368,517 / 0.16 / 0.36 | 370,457 / 0.16 / 0.38 | 361,215 / 0.17 / 0.44 | 7 MiB |
| Custom host | 375,406 / 0.17 / 0.33 | 368,820 / 0.17 / 0.32 | 389,985 / 0.16 / 0.28 | 49 MiB |
| Custom host, `--no-epoch` | 377,144 / 0.17 / 0.33 | 382,116 / 0.15 / 0.32 | 391,526 / 0.16 / 0.27 | 45 MiB |

All four are within about 8% and at the load-generator ceiling, so this shows
the sandboxed stack has caught up with native on these endpoints, not which is
faster.

## Wasmtime `Config` sweep (`wasmtime serve`)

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

## Feature regression gates

Each feature phase against the one before it. One worker on one CPU unless
noted; raw CSVs in [`benchmarks/host/results`](../../benchmarks/host/results).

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
| Production primitives ([PR #87](https://github.com/codeitlikemiley/leptos_wasi/pull/87), `8b44383` vs candidate) | 7-endpoint interleaved A/B (4-CPU H1, 4-CPU HTTPS H1, 1-CPU HTTPS H2): all paths within −1.98% to +11.77% (1-CPU H2 −0.64% to +2.41%) |
| TLS SNI, hot-reload & observability ([PR #88](https://github.com/codeitlikemiley/leptos_wasi/pull/88), `91b12b2` vs candidate) | 7-endpoint interleaved A/B (4-CPU H1, 4-CPU HTTPS H1, 1-CPU HTTPS H2): 4-CPU H1 −2.06% to +1.16%, 1-CPU H2 −1.38% to +1.90% |
| Direct HTTP/3 QUIC ([PR #89](https://github.com/codeitlikemiley/leptos_wasi/pull/89), `f4d9813` vs candidate) | 7-endpoint 1-CPU HTTP/1.1 (5 rotated rounds, `--http3` off): −0.87% to +9.27% |
