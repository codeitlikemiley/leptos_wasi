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

## Headline snapshot (`main` `a18cc89`, Construct Minimal UI, 4 server CPUs, 64 concurrent)

req/s (p99), median of 3 rotated rounds:

| Endpoint | Axum (HTTP/1.1) | ntex (HTTP/1.1) | Lean HTTP/1.1 | Lean HTTPS H2 (`16×4`) |
|---|---:|---:|---:|---:|
| Starter Home (`GET /`) | 16,654 (8.51 ms) | 16,735 (8.53 ms) | **23,062** (3.98 ms) | **23,574** (6.47 ms) |
| Centered Counter (`GET /counter`) | 19,516 (6.76 ms) | 20,968 (6.61 ms) | **31,260** (5.18 ms) | 29,746 (5.89 ms) |
| About (`GET /about`) | 28,163 (4.69 ms) | 28,758 (5.31 ms) | **48,614** (2.35 ms) | 44,148 (3.36 ms) |
| Islands-router nav (`GET /about`) | 26,729 (4.45 ms) | 27,831 (5.25 ms) | **48,116** (2.01 ms) | 47,953 (3.66 ms) |
| `POST /api/get_count` | 204,558 (0.63 ms) | 217,350 (0.59 ms) | **227,635** (0.63 ms) | 214,077 (0.65 ms) |
| `POST /api/increment_count` | 176,204 (0.80 ms) | 173,304 (0.80 ms) | **186,130** (0.72 ms) | 165,811 (0.77 ms) |
| `GET /api/hello` (JSON) | 162,971 (0.84 ms) | 233,235 (0.66 ms) | **249,692** (0.71 ms) | **265,161** (0.58 ms) |
| Static `counter.js` | 23,856 (4.88 ms) | 25,051 (7.23 ms) | **236,502** (3.19 ms) | 93,731 (1.70 ms) |

Lean Custom Host beats both native Axum and native ntex across all 8/8 endpoints (1.38× on Starter Home, 1.49×–1.60× on Centered Counter, 1.69×–1.80× on `/about` & `islands-router` nav, and 9.44×–9.91× on static `counter.js`). For the earlier minimal-page H1/H2/H3 comparison and simulated WAN (`tc netem`) results, see [Transports: H1, H2, and HTTP/3](benchmarks/transports.md).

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
