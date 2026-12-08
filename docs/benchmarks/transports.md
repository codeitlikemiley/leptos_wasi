# Transports: HTTP/1.1, HTTPS H1, HTTPS H2, and HTTPS HTTP/3

[Back to Benchmarks index](../benchmarks.md)

## Peak server capacity (localhost, 0 ms RTT)

### Construct Minimal UI (`main` `a18cc89`)

Same-machine comparison on `main` (`a18cc89`) with the Construct Minimal Starter Home (`/`), Centered Counter (`/counter`), `/about`, and 6 runtime guide routes (4 server CPUs `0-3`, 4 client CPUs `4-7`, median of 3 rotated rounds, 64 concurrent requests/streams). req/s (p99):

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

### Minimal counter baseline with HTTP/3 (`9482ed7`)

Same-machine comparison on `9482ed7` (prior lightweight single-card counter UI) with 4 server CPUs (`0-3`) and
4 client CPUs (`4-7`), median of 3 rotated rounds, 64 concurrent
requests/streams, 100% HTTP 200, 0 errors. req/s (p99):

| Endpoint | Axum (HTTP/1.1) | ntex (HTTP/1.1) | Lean HTTP/1.1 | Lean HTTPS H1 | Lean HTTPS H2 (`16×4`) | Lean HTTPS H3 (`16×4`) |
|---|---:|---:|---:|---:|---:|---:|
| counter page (`GET /`) | 32,858 (3.53 ms) | 31,834 (3.52 ms) | **62,371** (1.66 ms) | 55,736 (1.48 ms) | 59,143 (2.21 ms) | 52,765 (1.85 ms) |
| about page (`GET /about`) | 50,389 (2.29 ms) | 46,080 (2.42 ms) | **113,448** (0.72 ms) | 99,814 (0.89 ms) | 103,278 (1.28 ms) | 93,255 (1.35 ms) |
| islands-router nav (`GET /about`) | 49,956 (2.30 ms) | 45,820 (2.42 ms) | **113,179** (0.77 ms) | 98,772 (0.87 ms) | 102,619 (1.08 ms) | 90,347 (1.24 ms) |
| `POST /api/get_count` | 220,576 (0.59 ms) | 284,006 (0.37 ms) | **294,912** (0.38 ms) | 248,796 (0.48 ms) | 260,477 (0.44 ms) | 173,909 (0.85 ms) |
| `POST /api/increment_count` | 207,412 (0.63 ms) | **246,608** (0.41 ms) | 244,453 (0.42 ms) | 209,670 (0.67 ms) | 226,053 (0.52 ms) | 162,347 (0.87 ms) |
| `GET /api/hello` (JSON) | 231,248 (0.51 ms) | 284,423 (0.35 ms) | **362,226** (0.56 ms) | 283,264 (3.23 ms) | 331,430 (0.38 ms) | 195,356 (0.63 ms) |
| static `counter.js` | 27,586 (4.02 ms) | 34,459 (5.23 ms) | **305,195** (3.25 ms) | 91,437 (3.47 ms) | 116,952 (1.23 ms) | 80,105 (1.55 ms) |

Even over full TLS 1.3 (HTTPS H1, H2, and HTTP/3), `lean-wasmtime-host` beats
cleartext native Axum and cleartext native ntex on all SSR and static endpoints
(1.61×–1.80× Axum and 1.66×–1.86× ntex on `counter page`).

## Why HTTP/3 looks lower on localhost — and where it wins

On lossless localhost, HTTP/3 has lower raw req/s than HTTP/1.1 and HTTP/2
because QUIC runs congestion control, ACKs, and per-packet (~1.2 KiB) AEAD
encryption in userspace over UDP, whereas Linux TCP runs in-kernel with large
loopback buffers and 16 KiB TLS records.

HTTP/3's advantage is **real-world internet latency and packet loss** (1-RTT
combined handshake and no TCP head-of-line blocking). To measure that on one
machine, we run the exact same binary across an isolated `veth` pair with
`tc netem` simulating a **single browser tab (`1 connection × 16 streams`)**.

> **Reading the WAN req/s numbers (Little's Law):** The WAN table shows
> ~500 req/s not because the server slowed down, but because of the single-user
> concurrency limit (`max req/s = in-flight requests / RTT`). Think of a
> highway built for **60,000 cars/sec** with only **16 cars** driving a
> **30 ms** loop: at most `16 / 0.030 = 533` cars/sec can finish a lap even
> while the highway is 99% empty. The localhost table measures **total server
> capacity** across many users; the WAN table measures **one user's
> experience** over a real network link.

## Simulated WAN: HTTPS H2 vs HTTPS H3 (`tc netem`, single browser tab)

Cold connection `GET /` (handshake + full HTML response, 20 fresh connections):

| Network profile | HTTPS H2 (p50 / p95) | HTTPS H3 (p50 / p95) | H3 vs H2 (p50) |
|---|---:|---:|---:|
| 30 ms RTT, 0% loss | 95.2 ms / 104.5 ms | **65.4 ms** / 70.5 ms | **−31%** (−1 RTT) |
| 30 ms RTT, 1% loss | 95.3 ms / 165.7 ms | **65.2 ms** / 126.2 ms | **−32%** |
| 50 ms RTT, 2% loss | 155.3 ms / 155.5 ms | **104.9 ms** / 361.8 ms | **−32%** (−1 RTT) |

Multiplexed single-connection load (`1 conn × 16 streams`, 8 s/endpoint):

| Profile | Endpoint | HTTPS H2 (req/s, p50 / p99) | HTTPS H3 (req/s, p50 / p99) | H3 / H2 |
|---|---|---:|---:|---:|
| 30 ms, 0% loss | `counter page` | 498.5 (31.6 / 32.3 ms) | **516.1** (30.7 / 39.8 ms) | **1.04×** |
| 30 ms, 0% loss | `static counter.js` | 486.9 (31.4 / 44.3 ms) | **522.6** (30.5 / 33.6 ms) | **1.07×** |
| 30 ms, 1% loss | `counter page` | 264.8 (60.4 / 135.9 ms) | **440.6** (31.3 / 60.9 ms) | **1.66×** |
| 30 ms, 1% loss | `about page` | 405.2 (30.8 / 61.7 ms) | **499.3** (30.5 / 60.8 ms) | **1.23×** |
| 30 ms, 1% loss | `static counter.js` | 96.3 (151.3 / 454.3 ms) | 95.3 (161.2 / **270.9 ms**) | 0.99× (−40% p99) |
| 50 ms, 2% loss | `about page` | 189.4 (96.4 / 151.4 ms) | **303.3** (50.6 / 101.1 ms) | **1.60×** |
| 50 ms, 2% loss | `hello json` | 294.2 (51.0 / 51.3 ms) | **310.5** (50.7 / 101.2 ms) | **1.06×** |
| 50 ms, 2% loss | `static counter.js` | 30.4 (451.3 / 955.2 ms) | **37.8** (386.8 / 918.9 ms) | **1.25×** |

## 1-CPU HTTP/3 & parity baselines

1-CPU HTTPS HTTP/3 (`4` client UDP sockets × `4` streams = `16` concurrent
streams, median of 3 rounds) and 1-CPU HTTP/1.1 regression check (`--http3`
off, median of 5 rotated interleaved rounds vs `ultra` `f4d9813`):

| Endpoint | 1-CPU HTTPS HTTP/3 (req/s / p99) | 1-CPU HTTP/1.1 regression (`ultra` `f4d9813` vs candidate) |
|---|---:|---:|
| counter page (`GET /`) | 14,665 / 1.65 ms | 16,760 (−0.73%) |
| about page (`GET /about`) | 25,620 / 0.75 ms | 31,109 (+9.27%) |
| islands-router nav (`GET /about`) | 23,618 / 0.88 ms | 31,049 (+1.61%) |
| `POST /api/get_count` | 57,790 / 0.37 ms | 74,057 (+0.54%) |
| `POST /api/increment_count` | 48,713 / 0.48 ms | 66,249 (+1.31%) |
| `GET /api/hello` (JSON) | 62,406 / 0.43 ms | 80,722 (−0.53%) |
| static `counter.js` | 22,964 / 0.95 ms | 72,967 (−0.87%) |

On the `benchmarks/host` parity app (`lean-core.wasm`, 4 CPUs, 64 concurrent
requests, 3 rounds), multiplexed HTTPS HTTP/2 (`-c 4 -p 16`) reached 326k
req/s (0.40 ms p99) on `/json` and 357k req/s (0.37 ms p99) on `/users/12345`.
