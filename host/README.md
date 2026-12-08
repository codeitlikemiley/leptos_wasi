# Custom Wasmtime host

`lean-wasmtime-host` serves apps built with `leptos-wasi-lean`. It calls the
app's `wasi:http` handler on the core module directly, with its own HTTP/1.1
server, and keeps the guest sandboxed with memory limits, timeouts and
instance recycling. It runs only modules built with this adapter.

```sh
cargo build --release
wasm-tools component unbundle app.wasm --module-dir core -o core/shell.wasm
# Optional: precompile to AOT .cwasm for <5 ms cold start
target/release/lean-wasmtime-host --precompile core/app.cwasm core/unbundled-module0.wasm
target/release/lean-wasmtime-host --threads auto --admin-addr 127.0.0.1:9090 \
  --addr 127.0.0.1:8080 core/app.cwasm
```

Options, behaviour and limits: [docs/custom-host.md](../docs/custom-host.md).
Kubernetes OCI image & manifests: [deploy/k8s/README.md](../deploy/k8s/README.md).
Results: [docs/benchmarks.md](../docs/benchmarks.md) ([H1/H2/H3 transports](../docs/benchmarks/transports.md), [crypto & compression](../docs/benchmarks/crypto.md)).
