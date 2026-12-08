# Benchmarks

All benchmark suites are reproducible from this repository. Results are split by
topic for easier navigation:

| Page | Contents | Harness |
|---|---|---|
| [Same-app & deployment targets](benchmarks/same-app.md) | 5-server comparison (Axum, ntex, `wasmtime serve`, custom host), Cloudflare Workers, Spin 4.3 (`WASIp3`/`WASIp2`), K8s AOT cold start, and WASIX tail latency | [`benchmarks/compare`](../benchmarks/compare) |
| [Transports: H1, H2, and HTTP/3 (localhost & WAN)](benchmarks/transports.md) | Axum/ntex vs Lean HTTP/1.1, HTTPS H1, HTTPS H2, and HTTPS HTTP/3 capacity, why H3 looks lower on localhost (Little's Law), and simulated WAN (`tc netem`) H2 vs H3 latency/loss results | [`benchmarks/compare`](../benchmarks/compare) |
| [Host crypto & dynamic compression](benchmarks/crypto.md) | `lean:crypto/v1` (AES-256-GCM, AES-256-CBC+HMAC, SHA-256) vs pure-Wasm software crypto, plus `--compress` (`br`/`gzip`) sizes | [`benchmarks/crypto`](../benchmarks/crypto) |
| [Adapter, host internals & regression history](benchmarks/adapter-and-history.md) | Adapter vs original `wasmtime serve`, host-call counts, SSR breakdown, native baselines, Wasmtime `Config` sweep, and every per-phase regression gate | [`benchmarks/host`](../benchmarks/host) |

The browser recording of the comparison app on all five servers is on
[PR #57](https://github.com/codeitlikemiley/leptos_wasi/pull/57#issuecomment-7400155872).

## Headline snapshot (`ultra` `9482ed7`, 4 server CPUs, 64 concurrent)

req/s (p99), median of 3 rotated rounds, 100% HTTP 200, 0 errors:

| Endpoint | Axum (HTTP/1.1) | ntex (HTTP/1.1) | Lean HTTP/1.1 | Lean HTTPS H2 (`16×4`) | Lean HTTPS H3 (`16×4`) |
|---|---:|---:|---:|---:|---:|
| counter page (`GET /`) | 32,858 (3.53 ms) | 31,834 (3.52 ms) | **62,371** (1.66 ms) | 59,143 (2.21 ms) | 52,765 (1.85 ms) |
| about page (`GET /about`) | 50,389 (2.29 ms) | 46,080 (2.42 ms) | **113,448** (0.72 ms) | 103,278 (1.28 ms) | 93,255 (1.35 ms) |
| islands-router nav (`GET /about`) | 49,956 (2.30 ms) | 45,820 (2.42 ms) | **113,179** (0.77 ms) | 102,619 (1.08 ms) | 90,347 (1.24 ms) |
| `POST /api/get_count` | 220,576 (0.59 ms) | 284,006 (0.37 ms) | **294,912** (0.38 ms) | 260,477 (0.44 ms) | 173,909 (0.85 ms) |
| `POST /api/increment_count` | 207,412 (0.63 ms) | **246,608** (0.41 ms) | 244,453 (0.42 ms) | 226,053 (0.52 ms) | 162,347 (0.87 ms) |
| `GET /api/hello` (JSON) | 231,248 (0.51 ms) | 284,423 (0.35 ms) | **362,226** (0.56 ms) | 331,430 (0.38 ms) | 195,356 (0.63 ms) |
| static `counter.js` | 27,586 (4.02 ms) | 34,459 (5.23 ms) | **305,195** (3.25 ms) | 116,952 (1.23 ms) | 80,105 (1.55 ms) |

Under simulated WAN latency and packet loss (`tc netem`, single browser tab),
HTTP/3 cuts cold-connection `GET /` latency by **31–32%** (−1 RTT) and beats
HTTP/2 by up to **1.66×** throughput and **2.23×** lower p99 under 1% packet
loss; see [Transports: H1, H2, and HTTP/3](benchmarks/transports.md).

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

## Reproduce

- Same-app comparison: [`benchmarks/compare/README.md`](../benchmarks/compare/README.md)
- Adapter and host, including the A/B gate:
  [`benchmarks/host/README.md`](../benchmarks/host/README.md)
- Host-accelerated crypto benchmark: [`benchmarks/crypto`](../benchmarks/crypto)
