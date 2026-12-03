# Results

Wasmtime 50.0.0, WASIp2, precompiled (`wasmtime compile -O opt-level=2`),
`wasmtime serve -S cli=y -O opt-level=2 -C cache=y --max-instance-reuse-count 20000
-S http-outgoing-body-buffer-chunks=64`. `oha` 1.17.0, 64 keep-alive
connections, 5 s warmup, 10 s timed, server on CPUs 0-3, client on 4-7.
Median of 3 rounds; every run is in `results.csv`.

Each cell is requests/s / p50 ms / p99 ms.

| Stack | `/plain` | `/json` | `/users/12345` | SSR `/` |
|---|---:|---:|---:|---:|
| Bare `wasi:http` guest (no Leptos) | 109,855 / 0.57 / 1.17 | 113,521 / 0.56 / 1.10 | 107,014 / 0.58 / 1.24 | - |
| `leptos-wasi-lean` | 102,406 / 0.61 / 1.29 | 100,836 / 0.62 / 1.29 | 109,804 / 0.57 / 1.19 | 63,446 / 0.99 / 2.04 |
| `leptos_wasi` (main crate) | 63,012 / 0.99 / 2.09 | 62,722 / 0.99 / 2.12 | 70,098 / 0.90 / 1.89 | 43,322 / 1.46 / 2.99 |

`/plain` and `/json` are real `#[server]` functions in both Leptos rows; the
bare guest returns constant bytes. Peak RSS: bare 25 MiB, lean 30-31 MiB,
main crate 31-34 MiB.

## Host calls per warm request

Counted with `WASMTIME_LOG=trace` (`count-host-calls.sh`); resource drops are
not traced.

| Stack | `/plain` | `/json` | `/users/12345` | SSR `/` |
|---|---:|---:|---:|---:|
| Bare `wasi:http` guest | 9 | 9 | 9 | - |
| `leptos-wasi-lean` | 9 | 9 | 9 | 9 |
| `leptos_wasi` (main crate) | 15 | 15 | 13 | 15 |

## Round 2: closing the remaining gap

Wasmtime's guest profiler (`--profile=guest`) on `/plain` puts adapter and
server-function code at about 5% of guest samples and allocation at about
7%; the rest is the nine host calls the bare guest also makes. On SSR `/`,
Leptos rendering and routing is about 23% of guest samples.

- **Micro-optimizations, not kept:** caching the converted response header
  list and polling with a no-op waker first. Four interleaved A/B rounds on
  `/plain` and `/json` showed no gain; run-to-run spread on this machine is
  about +/-10% (`results-round2-micro-opts.csv` has the build with them).
- **`App::cache_ssr`, kept:** opt-in, renders a listed target once per
  component instance and serves the stored HTML afterwards. Median of 3:
  109,661 req/s / 0.57 ms p50 / 1.20 ms p99 for `/cached`, against 62,070
  for uncached `/` in the same run (`results-round2-cached-ssr.csv`), and
  108,105 for the bare guest's `/plain` in the run before it. Still 9 host
  calls.

## Round 3: where uncached SSR time goes

Same setup, `/` at 64 connections.

| Variant of `/` | req/s | Runs |
|---|---:|---:|
| `<Router>` + one `<Route>`, in-order stream (default) | 63,112 | median of 3 |
| Same, rendered with synchronous `to_html()` | 64,502 | median of 3 |
| Same page without `<Router>` (`NO_ROUTER=1` build of the bench guest) | 97,856 | mean of 2 |
| `cache_ssr` (no render) | 109,661 | median of 3 |

`leptos_router` accounts for roughly 21 of the 25 microseconds of CPU that
uncached SSR adds per request. Guest-profile split of one routed SSR
request: 44% rendering through `NestedRoutesView` (async route building,
memos), 29% building the view (12% is `url::Url::parse` of the request URL
against a constant base, redone every request), 18% dropping the reactive
owner. All of it is inside `leptos_router` 0.8.17, not the adapter.

## Round 4: host I/O, streaming and response options

Same setup (Wasmtime 50.0.0, oha, 64 connections, 5 s warmup, 10 s runs,
server CPUs 0-3, client CPUs 4-7), three stacks interleaved in one run.
req/s / p50 ms / p99 ms, median of 3.

| Stack | Plaintext | JSON | Path param | SSR `/` | SSR `/cached` |
|---|---:|---:|---:|---:|---:|
| Bare component | 111,177 / 0.56 / 1.18 | 110,829 / 0.56 / 1.17 | 111,040 / 0.56 / 1.14 | - | - |
| Lean, this round | 98,202 / 0.64 / 1.31 | 98,787 / 0.64 / 1.29 | 108,234 / 0.58 / 1.20 | 60,536 / 1.04 / 2.21 | 108,210 / 0.58 / 1.19 |
| Lean, previous round | 106,969 / 0.59 / 1.15 | 104,917 / 0.60 / 1.21 | 110,630 / 0.57 / 1.19 | 63,485 / 0.99 / 2.04 | 109,225 / 0.57 / 1.19 |

Peak RSS: lean 30-34 MiB, bare 25-26 MiB. Server functions and SSR are 5-8%
below the previous round on the median; individual runs overlap (plaintext
97-103k vs 101-108k). Those two paths now create a per-request scope for
`ResponseOptions` and go through the streaming body path.

Host calls for one warm request:

| Path | Calls | Extra over the 9 of the fast path |
|---|---:|---|
| `/plain`, `/json`, `/users/12345`, `/` | 9 | none |
| `/sleep` (server function awaiting a 20 ms timer) | 11 | `subscribe-duration`, `poll` |
| `/slow` (`<Suspense>` awaiting a 50 ms timer) | 12 | `subscribe-duration`, `poll`, second `blocking-write-and-flush` |

`/slow` arrived as two chunks 42 ms apart (136 bytes with the fallback, then
43 bytes). `/fetch` returned the body of a local HTTP server through
`outgoing-handler`. `/old` answered 302 with `location: /`; `/teapot`
answered 418 with two `set-cookie` headers.
