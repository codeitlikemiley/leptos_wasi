# Deploying & Scaling `lean-wasmtime-host` on Kubernetes

`lean-wasmtime-host` packages a Leptos WASI core module (`.wasm` -> AOT `.cwasm`) and static frontend assets into a minimal `gcr.io/distroless/cc-debian12:nonroot` OCI image that runs on **any** Kubernetes cluster (EKS, GKE, AKS, k3s, kind) without custom node shims, while delivering 14.4k-90k req/s per CPU and sub-5 ms AOT cold starts.

## Features Built into `lean-wasmtime-host`

- **AOT `.cwasm` precompilation**: `--precompile <out.cwasm> <core.wasm>` compiles once at `docker build` time; pods mmap `.cwasm` on startup instead of running Cranelift JIT.
- **Cgroup-aware workers**: `LEAN_HOST_THREADS=auto` (or `--threads auto`) reads Linux cgroup v2 (`cpu.max`) / v1 (`cpu.cfs_quota_us`) CPU limits and sizes `SO_REUSEPORT` worker threads accordingly.
- **Dedicated K8s admin server (`--admin-addr` / `LEAN_HOST_ADMIN_ADDR`)**:
  - `GET /healthz` (`200 OK`) for liveness probes
  - `GET /readyz` (`200 OK` once all workers bind, `503` immediately on drain) for startup & readiness probes
  - `GET /metrics` (Prometheus text 0.0.4: `lean_host_ready`, `lean_host_draining`, `lean_host_in_flight_requests`, `lean_host_requests_total`, `lean_host_responses_5xx_total`, `lean_host_worker_threads`)
- **Graceful `SIGTERM`/`SIGINT` drain**: flips `/readyz` to `503`, closes idle keep-alive sockets immediately, stops accepting new connections, drains active requests up to `LEAN_HOST_SHUTDOWN_TIMEOUT_MS` (default `15000`), and exits `0`.
- **Shim-ready library**: `host/src/lib.rs` exports `Options`, `precompile`, `run`, and `run_with_state` so a future `containerd-shim-wasm` (`runwasi`) shim can embed the same engine.

## Build the OCI Image

```sh
# 1. Build the host binary, frontend bundle, and unbundled WASI core module
(cd benchmarks/compare && ./build.sh)

# 2. Stage a minimal Docker build context
rm -rf /tmp/lean-oci && mkdir -p /tmp/lean-oci/bin /tmp/lean-oci/app /tmp/lean-oci/site
cp host/target/release/lean-wasmtime-host /tmp/lean-oci/bin/
cp benchmarks/compare/lean/target/run/core/unbundled-module0.wasm /tmp/lean-oci/app/core.wasm
cp -r benchmarks/compare/target/site/pkg /tmp/lean-oci/site/pkg

# 3. Build the distroless AOT image
docker build -f deploy/k8s/Dockerfile -t leptos-lean-host:local /tmp/lean-oci
```

## Run Locally with Docker

```sh
docker run --rm --cpus=1 -p 8080:8080 -p 9090:9090 leptos-lean-host:local

curl -i http://127.0.0.1:9090/readyz
curl -i http://127.0.0.1:8080/api/hello
curl -s http://127.0.0.1:9090/metrics
```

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
