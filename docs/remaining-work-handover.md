# Remaining work handover

Snapshot: 2026-12-07, `ultra` at `e3267fe` plus open documentation PR #80.
This file is the copy-paste handover for a fresh Devin session.

## Completion inventory

The attached original implementation plan is complete. Its planned production-readiness
wave was PR A through PR D, and all four are merged:

| Original item | Merged as | Status |
|---|---|---|
| PR A — multi-target CI for `wasip3`, Workers, WASIX, and shim | [#76](https://github.com/codeitlikemiley/leptos_wasi/pull/76) | Done |
| PR B — precompressed `.br` / `.gz` static assets | [#77](https://github.com/codeitlikemiley/leptos_wasi/pull/77) | Done |
| PR C — host observability and streaming E2E | [#78](https://github.com/codeitlikemiley/leptos_wasi/pull/78) | Done |
| PR D — multi-tenant single-process host | [#79](https://github.com/codeitlikemiley/leptos_wasi/pull/79) | Done |

The earlier prerequisites are also merged: SSR/router/mailbox optimization PRs #62–#66,
Cloudflare Workers #67, WASIp3 #68, Kubernetes host #69, WASIX baseline #72, streaming
PRs #74–#75, and the controlled regression verification through `e3267fe`.

Documentation/deployment polish is implemented in open PR
[#80](https://github.com/codeitlikemiley/leptos_wasi/pull/80). Check whether it has been
merged before starting new work; do not merge it from the implementation session unless
the user explicitly instructs that.

The only roadmap items left are the two items below. They were not part of the original
PR A–D plan:

1. **WASIX SSR p99 profiling** — baseline WASIX throughput exists, but tail-latency
   profiling and optimization have not been done.
2. **Standalone HTTP/2 and TLS** — the custom host is still cleartext HTTP/1.1 only;
   direct server-side TLS and H2 termination are not implemented.

Treat them as separate PRs/tasks. Do not combine them.

## Copy-paste prompt for a fresh session

```text
Continue github.com/codeitlikemiley/leptos_wasi on branch ultra.

Current state:
- ultra is at e3267fe or later.
- Original PR A-D production-readiness wave is complete and merged as PRs #76-#79:
  multi-target CI, precompressed .br/.gz assets, observability/streaming E2E, and
  multi-tenant host routing.
- Docs polish may be open as PR #80; inspect its status before branching.
- Only two roadmap items remain, and they are separate efforts:
  1. WASIX SSR p99 profiling/optimization for Wasmer Cloud deployments.
  2. Standalone HTTP/2 and TLS termination in lean-wasmtime-host.

Hard rules:
- Never merge a pull request or change labels/base/draft state unless explicitly asked.
- Never rewrite pushed commits; fixes are new commits.
- Keep changes small and focused. Measure performance before/after on the same machine.
- Use controlled interleaved A/B runs; do not compare benchmark runs taken far apart.
- Preserve the zero-fast-path-overhead invariant: optional features must not tax the
  existing cleartext HTTP/1.1 path when disabled.

Read first:
- docs/remaining-work-handover.md
- docs/benchmarks.md
- benchmarks/compare/README.md
- benchmarks/host/README.md
- benchmarks/compare/wasix/README.md for the WASIX task
- host/src/lib.rs for the HTTP/2/TLS task

Start with the task I name in this session. If I do not name one, ask whether to start
WASIX p99 profiling or standalone TLS/H2.
```

## Shared benchmark method

Use the repository benchmark guides rather than inventing a new method:

- `benchmarks/compare/README.md` — same app on Axum, ntex, original `leptos_wasi`,
  Lean `wasmtime serve`, and Lean custom host.
- `benchmarks/host/README.md` — adapter/host regression harness, ntex/Ruvel baselines,
  and A/B gates.
- `docs/benchmarks.md` — methodology, regression thresholds, and recorded results.

Important method details recovered from prior sessions:

- Optimization probes used one custom-host worker:
  `SERVER_CPUS=0 THREADS=1 CONNECTIONS=16 ./ab-custom-host.sh <base-host> <base-core.wasm> <cand-host> <cand-core.wasm>`.
- Four-CPU verification used:
  `SERVER_CPUS=0-3 THREADS=4 CONNECTIONS=64`.
- Main comparison defaults pin servers to CPUs `0-3`, `oha` to CPUs `4-7`, use 64
  connections, 2s warmup + 8s measurement, rotate server order, and reject non-200 or
  client-error runs.
- Shared-VM jitter is roughly ±5%; use interleaved base/candidate rounds in the same
  run. A comparison of runs 90 minutes apart previously produced a false regression.
- Regression gate: within 3% passes; 3–5% lower requires a 5-round rerun; confirmed
  >5% lower must be fixed or made opt-in.

Useful commands:

```sh
cd benchmarks/compare
WASM_TOOLS=/path/to/wasm-tools ./build.sh
python3 bench.py --oha /path/to/oha --wasmtime /path/to/wasmtime --output results/4cpu
python3 bench.py --oha /path/to/oha --wasmtime /path/to/wasmtime \
  --server-cpus 0 --concurrency 16 --output results/1cpu
python3 summarize.py results/4cpu/measurements.csv
```

## Task 1 — WASIX SSR p99 profiling

### Objective

Profile and optimize WASIX tail latency, especially SSR page p99, for Wasmer Cloud /
Wasmer Edge deployments. Do not optimize blindly: first identify whether the tail comes
from connection dispatch, worker wakeups, allocation behavior, SSR rendering, response
finalization, socket writes, or Wasmer itself.

### Current baseline

`benchmarks/compare/wasix/README.md` records `wasmer 7.6.0 --llvm` on 4 CPUs:

| Endpoint | Throughput | p99 |
|---|---:|---:|
| Counter page (`GET /`) | 28,563 req/s | 31.6 ms |
| About page (`GET /about`) | 56,355 req/s | 13.6 ms |
| Islands-router nav | 56,367 req/s | 13.7 ms |
| `POST /api/get_count` | 108,678 req/s | 1.05 ms |
| `POST /api/increment_count` | 104,180 req/s | 1.10 ms |
| `GET /api/hello` | 113,078 req/s | 1.09 ms |
| Static `counter.js` | 110,322 req/s | 1.07 ms |

The interesting signal is not raw throughput: SSR pages have much worse p99 than API
and static endpoints. That gap is the profiling target.

### Build and run locally

```sh
cd benchmarks/compare

# Browser assets must exist first.
(cd app && cargo leptos build --release --split --frontend-only)

cd wasix
RUSTC=/path/to/wasix-rust/bin/rustc \
  cargo build --release --target wasm32-wasmer-wasi

wasmer run --llvm --net --env PORT=8080 \
  target/wasm32-wasmer-wasi/release/compare-wasix.wasm
```

Verify with `benchmarks/compare/browser_test.py` before benchmarking. Use `oha` with
HTTP/1.1 keep-alive and the same CPU pinning/concurrency conventions as the existing
benchmarks.

### Profiling plan

1. Reproduce the baseline locally with `--llvm` and `--cranelift`; record req/s, p50,
   p99, and distribution shape for `/`, `/about`, islands nav, `/api/hello`, and static.
2. Add temporary high-resolution instrumentation behind a compile-time or runtime flag:
   - accept-to-dispatch time;
   - queue wait time in `WorkerPool`;
   - request parse time;
   - `handle_wasix_page` / `run_wasix_server_fn` time;
   - `block_on_local` wait/park time;
   - response serialization and socket-write time;
   - allocation/remote-free counters if practical.
3. Check these hypotheses in order:
   - `WorkerPool` queueing/condvar behavior under 64 keep-alive connections;
   - `block_on_local`'s executor polling and `park_timeout(Duration::from_millis(1))`
     adding tail latency when futures do not wake promptly;
   - SSR-only allocation patterns interacting with `ShardedWasixAlloc` remote frees;
   - streaming page finalization in `finalize_wasix_page_body`, including buffering,
       chunk coalescing, and first-byte behavior;
   - many small socket writes versus buffered response writes;
   - Wasmer scheduler/thread behavior, if guest-side instrumentation cannot explain the tail.
4. Remove or gate temporary instrumentation before the final PR.
5. Optimize one cause at a time. Measure each candidate against the same base in an
   interleaved A/B run.

### Acceptance criteria

- Exact measured p99 before/after for SSR pages and at least one API control endpoint.
- No meaningful throughput regression; use the repository regression gate.
- `cargo test --no-default-features --features wasix` passes.
- Browser verification passes for the compare app.
- Document the root cause and final numbers in `benchmarks/compare/wasix/README.md` and
  `docs/benchmarks.md` if they change the published baseline.

## Task 2 — Standalone HTTP/2 and TLS in `lean-wasmtime-host`

### Objective

Add direct TLS termination and HTTP/2 support to `lean-wasmtime-host` so edge or
bare-metal deployments can expose the host without requiring an ingress proxy for
protocol termination.

This is larger and riskier than the WASIX profiling task. Split it:

1. TLS for the existing HTTP/1.1 path first.
2. HTTP/2 as a separate follow-up only after TLS is measured and stable.

### Current architecture constraint

`host/src/lib.rs` does not use Hyper for inbound traffic. Each worker thread has a
single-threaded Tokio runtime and `SO_REUSEPORT` listener. Accepted `tokio::net::TcpStream`
connections are split into TCP-specific `OwnedReadHalf`/`OwnedWriteHalf`, and the host
manually parses HTTP/1.1 with a low-allocation keep-alive loop.

That means TLS/H2 is not a small dependency addition:

- TLS requires a transport abstraction because rustls streams are not TCP `OwnedReadHalf`
  /`OwnedWriteHalf`.
- H2 requires framing, stream multiplexing, flow control, and a request/response bridge
  into the existing guest execution machinery.
- A naive boxed/trait-object transport or extra copying layer can regress the current
  cleartext HTTP/1.1 fast path.

### Suggested implementation sequence

#### Phase 1: TLS-terminated HTTP/1.1

1. Add explicit configuration, disabled by default:
   - certificate path;
   - private-key path;
   - optional separate TLS listen address, or a clearly exclusive cleartext/TLS mode;
   - ALPN initially limited to `h1`.
2. Use maintained Rust TLS crates (`rustls`/`tokio-rustls`; add PEM parsing support as
   needed). Do not implement cryptography manually.
3. Introduce the narrowest possible internal stream abstraction that lets HTTP/1.1 run
   over either cleartext TCP or rustls without penalizing cleartext. Prefer compile-time
   enum/generic specialization over per-byte trait-object dispatch.
4. Keep the existing manual HTTP/1.1 parser and response path unchanged semantically.
5. Test certificate loading failures, ALPN, TLS handshake errors, keep-alive, streaming
   bodies, chunked bodies, HEAD, graceful shutdown, and admin listener separation.
6. Benchmark cleartext versus TLS HTTP/1.1. Cleartext performance with TLS disabled must
   remain flat; TLS itself may be slower but should be documented.

#### Phase 2: HTTP/2 over TLS

1. Use the `h2` crate rather than hand-rolling frame parsing.
2. Advertise `h2` and `h1` through ALPN. Keep H1 fallback.
3. Map each H2 stream into the same internal request model:
   - pseudo-header validation and `Host`/authority handling;
   - request body streaming with flow-control credit;
   - response streaming/backpressure;
   - cancellation/reset propagation;
   - max concurrent streams and header-list limits.
4. Preserve tenant isolation, body limits, timeouts, access logs, metrics, tracing, and
   graceful drain semantics.
5. Run protocol correctness tests. If `h2spec` is available, use it; otherwise document
   the gap and test with clients that support HTTP/2 prior knowledge/TLS ALPN.
6. Benchmark H1 cleartext, H1 TLS, and H2 TLS separately. H1 cleartext must not regress
   when H2/TLS are disabled.

### Acceptance criteria

- TLS/H2 disabled by default; existing deployments need no config change.
- No cleartext fast-path regression beyond the established measurement gate.
- No secret or private key committed to the repository.
- Documentation in `README.md`, `docs/custom-host.md`, and `deploy/k8s/README.md`.
- Explicitly document that enabling direct TLS changes the deployment model and that
  ingress termination remains valid for clusters that already have it.

## Recommended order

Start with **WASIX SSR p99 profiling**. It is measurement-led, isolated from the custom
host, and likely lower risk. TLS/H2 touches the host's central transport path and should
be split into at least two measured PRs.
