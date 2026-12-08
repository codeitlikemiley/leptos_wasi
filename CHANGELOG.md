# Changelog

All notable changes to `leptos-wasi-lean`, `lean-wasmtime-host`, and
`containerd-shim-lean` are documented here.

## [0.1.0] - 2026-12-08 (`ultra` → `main`)

Initial production-ready release of the minimal-host-call Leptos adapter,
custom Wasmtime host, and `containerd-shim-lean-v1` runtime.

### Adapter (`leptos-wasi-lean`)
- **Multi-target backends:** WASI Preview 2 (`wasi`, default, 9 host calls per
  warm request on `wasmtime serve`, 0 on custom-host mailbox), WASI Preview 3
  (`wasip3` for Spin 4.x / SpinKube), Cloudflare Workers (`workers` with direct
  Web API `App::handle_web`), and WASIX / Wasmer Edge (`wasix` with sharded
  allocator and `reactive_graph/sandboxed-arenas`).
- **Leptos SSR features:** `meta`, `nonce` / CSP, `islands`, `islands-router`,
  `external-hydration`, `tracing`, streaming request/response bodies,
  precompressed static assets (`.br`/`.gz`), and `cache_ssr`.
- **Portable & host-accelerated crypto:** `crypto` (pure-Rust SHA-256,
  HMAC-SHA256, AES-256-GCM, AES-256-CBC) and `host-crypto` (`lean:crypto/v1`
  offload delivering 17.84× GCM and 6.63× CBC+HMAC speedups).

### Custom Wasmtime host (`lean-wasmtime-host`)
- **Direct transports:** Cleartext HTTP/1.1 (default), opt-in TLS 1.3/1.2 with
  HTTP/2 + HTTP/1.1 ALPN (`--tls-cert`/`--tls-key`), and opt-in **HTTP/3
  (QUIC)** over UDP (`--http3`, `--http3-alt-svc-port`, `Alt-Svc`, graceful
  `GOAWAY` drain).
- **Zero-downtime TLS & multi-tenancy:** Per-tenant SNI (`tls-cert`/`tls-key`)
  and atomic certificate hot-reload via `SIGHUP` or `--tls-reload-secs` shared
  across TCP TLS and QUIC, with per-tenant memory/instance/asset isolation.
- **Production primitives:** Per-instance ChaCha20 CSPRNG (`wasi:random`),
  `lean:crypto/v1`, explicit guest env (`--env`/`--env-pass`), full outbound
  HTTP (`--outbound-http`), and opt-in dynamic response compression
  (`--compress`).
- **Kubernetes & observability:** AOT `.cwasm` precompilation (<5 ms cold
  start), `/healthz`/`/livez`/`/readyz`, Prometheus `/metrics` (protocol,
  compression, TLS reload, latency histogram), JSON access logs with W3C
  `traceparent`, and distroless/HPA/KEDA manifests under `deploy/k8s/`.

### Containerd shim (`containerd-shim-lean-v1`)
- `containerd-shim-wasm` runtime (`io.containerd.lean.v1`) executing 3.52 MB
  `FROM scratch` Wasm OCI images inside `containerd`.

### Benchmarks & Documentation
- Reorganized [`docs/benchmarks.md`](docs/benchmarks.md) into focused topic
  pages under `docs/benchmarks/` covering same-app/targets, H1/H2/H3 localhost
  capacity + simulated WAN (`tc netem`) results, host crypto, and regression
  history.
