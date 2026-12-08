# Host crypto & dynamic compression

[Back to Benchmarks index](../benchmarks.md)

## Host-accelerated crypto (`lean:crypto/v1`) vs pure-Wasm software crypto

Interleaved 3-round A/B benchmark of
[`benchmarks/crypto`](../../benchmarks/crypto) on `lean-wasmtime-host` (4 CPUs
`0-3`, `-c 32`, `--no-epoch`, `--env SESSION_SECRET=...`, 100% HTTP 200, 0
errors), comparing the same `wasm32-wasip2` guest built with `--features crypto`
(pure-Rust Wasm) vs `--features host-crypto` (native `ring` / AES-NI / SHA-NI
via `lean:crypto/v1`):

| Workload | Software Wasm (req/s / p99) | Host `lean:crypto/v1` (req/s / p99) | Speedup |
|---|---:|---:|---:|
| `/session/gcm` (4 KiB AES-256-GCM seal + open + CSPRNG nonce) | 13,901 / 4.50 ms | 247,940 / 0.23 ms | **17.84×** |
| `/session/cbc` (4 KiB AES-256-CBC + HMAC-SHA256 + CSPRNG IV) | 13,462 / 3.24 ms | 89,291 / 0.68 ms | **6.63×** |
| `/session/sha256` (64 KiB SHA-256 digest) | 12,466 / 4.22 ms | 20,297 / 3.94 ms | **1.63×** |

## Dynamic response compression (`--compress`)

With `--compress` enabled on `benchmarks/compare`, `GET /` compresses
dynamically to 1,465 bytes (`content-encoding: br`, `vary: accept-encoding`) or
1,696 bytes (`gzip`), and `GET /about` compresses to 718 bytes (`br`).
Compression is opt-in (`--compress` / `LEAN_HOST_COMPRESS=true`) so the default
hot path has zero overhead.
