# syntax=docker/dockerfile:1.7
#
# Packages a Leptos WASI core module + static assets with `lean-wasmtime-host`
# into a minimal distroless OCI image with AOT `.cwasm` precompilation for
# sub-5 ms Kubernetes cold starts.
#
# Expected build context (see deploy/k8s/README.md):
#   bin/lean-wasmtime-host   (Linux binary for the target architecture)
#   app/core.wasm            (unbundled WASI core module)
#   site/pkg/                (Leptos frontend static assets, optional)

FROM debian:bookworm-slim AS precompile
WORKDIR /work
COPY bin/lean-wasmtime-host /usr/local/bin/lean-wasmtime-host
COPY app/core.wasm /work/core.wasm
RUN /usr/local/bin/lean-wasmtime-host --precompile /work/core.cwasm /work/core.wasm

FROM gcr.io/distroless/cc-debian12:nonroot
COPY --from=precompile /usr/local/bin/lean-wasmtime-host /usr/local/bin/lean-wasmtime-host
COPY --from=precompile /work/core.cwasm /app/app.cwasm
COPY site/pkg /site/pkg

ENV LEAN_HOST_ADDR=0.0.0.0:8080 \
    LEAN_HOST_ADMIN_ADDR=0.0.0.0:9090 \
    LEAN_HOST_THREADS=auto \
    LEAN_HOST_SHUTDOWN_TIMEOUT_MS=15000 \
    LEAN_HOST_ASSETS=/pkg=/site/pkg \
    LEAN_HOST_ASSETS_CACHE_CONTROL="public, max-age=31536000, immutable" \
    LEAN_HOST_MODULE=/app/app.cwasm

EXPOSE 8080 9090
USER nonroot:nonroot
ENTRYPOINT ["/usr/local/bin/lean-wasmtime-host"]
