# Deploying & Scaling `lean-wasmtime-host` on Kubernetes

`lean-wasmtime-host` packages a Leptos WASI core module (`.wasm` -> AOT `.cwasm`) and static frontend assets into a minimal `gcr.io/distroless/cc-debian12:nonroot` OCI image that runs on **any** Kubernetes cluster (EKS, GKE, AKS, k3s, kind) without custom node shims, while delivering 14.4k-90k req/s per CPU and sub-5 ms AOT cold starts.

## Features Built into `lean-wasmtime-host`

- **AOT `.cwasm` precompilation**: `--precompile <out.cwasm> <core.wasm>` compiles once at `docker build` time; pods mmap `.cwasm` on startup instead of running Cranelift JIT.
- **Cgroup-aware workers**: `LEAN_HOST_THREADS=auto` (or `--threads auto`) reads Linux cgroup v2 (`cpu.max`) / v1 (`cpu.cfs_quota_us`) CPU limits and sizes `SO_REUSEPORT` worker threads accordingly.
- **Dedicated admin server (`--admin-addr` / `LEAN_HOST_ADMIN_ADDR`)**:
  - `GET /healthz` and `GET /livez` (`200 OK`) for liveness probes
  - `GET /readyz` (`200 OK` once all workers bind, `503` immediately on drain) for startup & readiness probes
  - `GET /metrics` (Prometheus text 0.0.4)
  - Bounded global and per-peer-IP concurrency so scrape traffic cannot starve kubelet probes
- **Prometheus observability**: readiness/drain gauges, in-flight requests, streaming uploads, request/4xx/5xx counters, access-log drops, worker count, and an HTTP latency histogram.
- **Structured JSON access logs**: `LEAN_HOST_LOG_FORMAT=json` writes non-blocking bounded-queue JSON lines to `stderr`, including the incoming W3C `traceparent` header when present.
- **Graceful `SIGTERM`/`SIGINT` drain**: flips `/readyz` to `503`, closes idle keep-alive sockets immediately, stops accepting new connections, drains active requests up to `LEAN_HOST_SHUTDOWN_TIMEOUT_MS` (default `15000`), and exits `0`.
- **Streaming uploads and responses**: chunked uploads and fixed-length request bodies over 64 KiB stream on demand; streamed SSR, server-sent events, multipart responses, and large downloads use chunked responses instead of buffering the complete body.
- **Precompressed static assets**: native asset mounts negotiate paired `.br` and `.gz` siblings with correct `Content-Encoding`, `Vary`, ETag, `HEAD`, `304`, and `406` behavior.
- **Optional multi-tenant host routing**: one process can route validated `Host` headers to isolated per-tenant module pools, memory limits, streaming slots, and asset mounts.
- **Shim-ready library**: `host/src/lib.rs` exports `Options`, `precompile`, `run`, and `run_with_state` so the containerd shim can embed the same engine.

## Build the OCI Image

```sh
# 1. Build the host binary, frontend bundle, and unbundled WASI core module
(cd benchmarks/compare && ./build.sh)

# 2. Stage a minimal Docker build context
rm -rf /tmp/lean-oci && mkdir -p /tmp/lean-oci/bin /tmp/lean-oci/app /tmp/lean-oci/site
cp host/target/release/lean-wasmtime-host /tmp/lean-oci/bin/
cp benchmarks/compare/lean/target/run/core/unbundled-module0.wasm /tmp/lean-oci/app/core.wasm
cp -r benchmarks/compare/target/site/pkg /tmp/lean-oci/site/pkg

# 3. Optional: add precompressed siblings for static assets. Keep the identity
# file; the base URL negotiates among identity, Brotli, and gzip.
find /tmp/lean-oci/site/pkg -type f ! -name '*.br' ! -name '*.gz' \
  -exec sh -c 'for file do gzip -9 -k -f "$file"; brotli -q 11 -f "$file"; done' _ {} +

# 4. Build the distroless AOT image
docker build -f deploy/k8s/Dockerfile -t leptos-lean-host:local /tmp/lean-oci
```

For content-hashed assets, prefer immutable caching in the image or deployment:

```yaml
- name: LEAN_HOST_ASSETS_CACHE_CONTROL
  value: "public, max-age=31536000, immutable"
```

For non-hashed asset URLs, keep revalidation enabled (the default example uses `public, max-age=0, must-revalidate`). Compressed and identity variants have distinct strong ETags, and paired files send `Vary: accept-encoding` so shared caches do not mix variants.

## Run Locally with Docker

```sh
docker run --rm --cpus=1 -p 8080:8080 -p 127.0.0.1:9090:9090 leptos-lean-host:local

curl -i http://127.0.0.1:9090/readyz
curl -i http://127.0.0.1:8080/api/hello
curl -s http://127.0.0.1:9090/metrics

# Inspect static-asset negotiation without decoding it:
curl -sI -H 'Accept-Encoding: br' http://127.0.0.1:8080/pkg/counter.js |
  grep -Ei 'content-encoding|vary|etag|content-length'
```

## Configuration Reference

The main runtime options have `LEAN_HOST_*` environment equivalents suitable for Kubernetes. CLI arguments override environment variables.

| Environment variable | Default | Purpose |
|---|---:|---|
| `LEAN_HOST_ADDR` | `127.0.0.1:8080` | HTTP listen address (switches to HTTPS/1.1 when TLS cert + key are set). Use `0.0.0.0:8080` (or `0.0.0.0:8443`) in a pod. |
| `LEAN_HOST_ADMIN_ADDR` | none | Admin listener for `/healthz`, `/livez`, `/readyz`, `/metrics` (always cleartext HTTP/1.1); also enables per-request Prometheus counters/histograms. |
| `LEAN_HOST_TLS_CERT` | none | Optional PEM TLS certificate chain path (e.g. mounted from a Kubernetes `tls` Secret). Must be paired with `LEAN_HOST_TLS_KEY`. |
| `LEAN_HOST_TLS_KEY` | none | Optional PEM TLS private key path. Must be paired with `LEAN_HOST_TLS_CERT`. Leave both unset when terminating TLS at Ingress/Gateway. |
| `LEAN_HOST_TLS_RELOAD_SECS` | none | Optional interval (seconds) to poll TLS cert/key files for changes and atomically hot-reload without dropping connections (for cert-manager Secret mounts). `SIGHUP` also triggers immediate reload on Unix. |
| `LEAN_HOST_COMPRESS` | `false` | Opt-in dynamic `br`/`gzip` compression for buffered text/HTML/JSON responses ≥ 1 KiB. |
| `LEAN_HOST_ENV` | none | Semicolon- or newline-delimited `KEY=VALUE` pairs exposed to guests via `wasi:cli/environment`. |
| `LEAN_HOST_ENV_PASS` | none | Comma-separated allowlist of host environment variable names forwarded to guests (rejects `LEAN_HOST_*`). |
| `LEAN_HOST_LOG_FORMAT` | `off` | `json` emits one structured access-log line per completed request to `stderr`; `off` has zero request-path logging overhead. |
| `LEAN_HOST_THREADS` | `4` | Worker threads; `auto` detects cgroup CPU quota/cpuset. |
| `LEAN_HOST_INSTANCES_PER_THREAD` | `64` | Maximum concurrent guest instances per worker thread. |
| `LEAN_HOST_MAX_REUSE` | `20000` | Requests served before recycling one instance. |
| `LEAN_HOST_MAX_MEMORY_MIB` | `256` | Wasm linear-memory limit per instance. |
| `LEAN_HOST_MAX_BODY_MIB` | `16` | Maximum request body size; enforced during streaming too. |
| `LEAN_HOST_TIMEOUT_MS` | `30000` | Wall-clock request execution timeout. |
| `LEAN_HOST_READ_TIMEOUT_MS` | `10000` | Timeout for a started request body/upload. |
| `LEAN_HOST_IDLE_TIMEOUT_MS` | `60000` | Keep-alive idle timeout; `0` disables it. |
| `LEAN_HOST_SHUTDOWN_TIMEOUT_MS` | `15000` | Maximum graceful-drain time after `SIGTERM`/`SIGINT`. |
| `LEAN_HOST_ASSETS` | none | Comma-separated native mounts as `/prefix=/dir` (repeatable as CLI `--assets`). |
| `LEAN_HOST_ASSETS_CACHE_CONTROL` | none | Optional `Cache-Control` value for native assets. |
| `LEAN_HOST_MODULE` | none | Single-tenant `.wasm` or `.cwasm` module path. Mutually exclusive with `LEAN_HOST_TENANTS`. |
| `LEAN_HOST_TENANTS` | none | Semicolon-separated tenant specs (see below). Mutually exclusive with `LEAN_HOST_MODULE`. |
| `LEAN_HOST_TARGET` | host CPU | Portable target triple used with `--precompile`, normally `x86_64-unknown-linux-gnu` or `aarch64-unknown-linux-gnu`. |

## Prometheus Metrics and Access Logs

`GET /metrics` exports:

- `lean_host_ready`
- `lean_host_draining`
- `lean_host_in_flight_requests`
- `lean_host_streaming_uploads_active`
- `lean_host_requests_total`
- `lean_host_requests_by_protocol_total{protocol="http1|https1|h2"}`
- `lean_host_compressed_responses_total{encoding="br|gzip"}`
- `lean_host_tls_cert_reloads_total{result="ok|error"}`
- `lean_host_tls_cert_reload_timestamp_seconds`
- `lean_host_responses_4xx_total`
- `lean_host_responses_5xx_total`
- `lean_host_access_logs_dropped_total`
- `lean_host_worker_threads`
- `lean_host_request_duration_seconds` histogram

Useful queries:

```promql
# Request rate for KEDA or dashboards
sum(rate(lean_host_requests_total{service="leptos-lean-host"}[2m]))

# 5xx ratio
sum(rate(lean_host_responses_5xx_total{service="leptos-lean-host"}[5m]))
  / sum(rate(lean_host_requests_total{service="leptos-lean-host"}[5m]))

# p99 request latency
histogram_quantile(0.99,
  sum(rate(lean_host_request_duration_seconds_bucket{service="leptos-lean-host"}[5m])) by (le))
```

Set `LEAN_HOST_LOG_FORMAT=json` to write access logs to container `stderr` (collected by the cluster logging stack):

```json
{"method":"POST","target":"/api/upload","status":201,"duration_ms":1.250,"traceparent":"00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"}
```

The logger is asynchronous and bounded: when the queue is full it drops lines instead of blocking request workers, and increments `lean_host_access_logs_dropped_total`. Do not expose the admin port publicly; the example Service exposes it only inside the cluster for Prometheus.

## Streaming Uploads and Responses

Requests with `Content-Length <= 64 KiB` are buffered on the fast path. `Transfer-Encoding: chunked` and larger fixed-length bodies stream on demand, while `LEAN_HOST_MAX_BODY_MIB` and `LEAN_HOST_READ_TIMEOUT_MS` remain enforced mid-stream. If your ingress normalizes or buffers uploads, large/chunked uploads are still subject to that ingress's own body-size and timeout limits.

Streamed SSR, server-sent events (`text/event-stream`), multipart responses, and large downloads are emitted as chunked HTTP/1.1 responses. For SSE or interactive streaming, configure the ingress/proxy not to buffer responses (for example, NGINX-compatible proxies often honor `X-Accel-Buffering: no`) and keep idle timeouts aligned with the expected stream lifetime.

## Multi-Tenant Deployment

A single host process can serve multiple trusted applications by hostname. Tenant syntax is:

```text
<host>=<module>[,assets=<prefix>=<dir>][,max-memory-mib=<N>][,instances=<N>][,env=<KEY>=<VALUE>][,tls-cert=<path>,tls-key=<path>]
```

Example pod environment:

```yaml
env:
  - name: LEAN_HOST_TENANTS
    value: >-
      app-a.example.com=/tenants/a/app.cwasm,assets=/pkg=/tenants/a/pkg,max-memory-mib=128,instances=32;
      app-b.example.com=/tenants/b/app.cwasm,assets=/pkg=/tenants/b/pkg
  - name: LEAN_HOST_ASSETS_CACHE_CONTROL
    value: "public, max-age=0, must-revalidate"
```

Operational requirements:

- Do **not** also set `LEAN_HOST_MODULE`; single-tenant module configuration and multi-tenant mode are mutually exclusive.
- Repeat `--tenant` on the CLI or separate `LEAN_HOST_TENANTS` entries with semicolons.
- Each tenant module can be `.wasm` or AOT `.cwasm`. Precompile each tenant module separately during image build; `--precompile` itself is single-module and cannot be combined with `--tenant` in one invocation.
- `max-memory-mib` and `instances` are per-tenant overrides of the global defaults. Each tenant has isolated instance/streaming capacity and asset mounts.
- Hostnames are normalized (lowercase, valid port stripped, IPv6 canonicalized). Requests must contain exactly one valid `Host` header: missing/duplicate/invalid hostnames return `400`; unknown hostnames return `404`.
- Configure DNS/Ingress for every tenant hostname and ensure the proxy forwards the original `Host` header.
- Use multi-tenancy only for trusted module paths baked into the image or mounted by the operator. The containerd shim deliberately rejects `--tenant` and `LEAN_HOST_TENANTS` because a shim must execute only the validated OCI module.

## Apply to Kubernetes

Update `image:` in `deployment.yaml` to your pushed registry image, then apply:

```sh
kubectl apply -f deploy/k8s/deployment.yaml
kubectl apply -f deploy/k8s/service.yaml
kubectl apply -f deploy/k8s/pdb.yaml

# Choose ONE autoscaler (KEDA creates its own HPA and conflicts with hpa.yaml;
# if migrating from HPA to KEDA, run `kubectl delete hpa leptos-lean-host` first):
# Option 1: Built-in Kubernetes CPU HPA
kubectl apply -f deploy/k8s/hpa.yaml
# Option 2: Prometheus ServiceMonitor + KEDA request-rate autoscaling
# (Ensure `ServiceMonitor.metadata.labels.release` matches your Prometheus
# `serviceMonitorSelector`, set `namespace="..."` in the PromQL query to your
# target namespace, and verify `lean_host_requests_total` is scraped in
# Prometheus before enabling KEDA.)
# kubectl apply -f deploy/k8s/keda-scaledobject.yaml
```

## Production Caveats

- By default `lean-wasmtime-host` serves cleartext HTTP/1.1 for zero-overhead proxying behind a cluster ingress/load balancer. Pass `--tls-cert`/`--tls-key` (`LEAN_HOST_TLS_CERT`/`LEAN_HOST_TLS_KEY`) when you need direct HTTPS (`h2` + `http/1.1` fallback) on `--addr`, and add `--http3` (`LEAN_HOST_HTTP3=true`) plus a UDP port on `Deployment`/`Service` to enable HTTP/3 (QUIC) sharing the same certificate resolver and advertising `Alt-Svc: h3=":<port>"; ma=86400` on TCP HTTPS responses; `--admin-addr` remains cleartext HTTP/1.1 for kubelet probes and Prometheus scrapes.
- Keep the admin listener cluster-internal. It is lightweight and concurrency-capped, but it is not a public authenticated endpoint.
- Native assets are read into memory at startup. Changing them requires a restart or rollout, and both identity and compressed variants consume pod memory.
- Set container memory limits with both Wasm guest memory and in-memory assets in mind. A conservative single-tenant upper bound is `threads × instances-per-thread × max-memory-mib`; in multi-tenant mode use `threads × Σ(instances × max-memory-mib)` across tenants. Actual resident memory is normally far below that theoretical maximum, but the sum is the safe upper bound.
- `terminationGracePeriodSeconds` should exceed `LEAN_HOST_SHUTDOWN_TIMEOUT_MS` plus a small margin; the example uses 20 seconds for the 15 second drain default.
