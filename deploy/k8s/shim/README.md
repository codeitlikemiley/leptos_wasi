# `containerd-shim-lean-v1` (Option C Phase B — SpinKube-style `RuntimeClass`)

Run **~3 MB `FROM scratch` Wasm OCI images** directly on containerd & Kubernetes
using `runtimeClassName: lean`, backed by the exact same `lean-wasmtime-host`
engine (**61k–356k req/s** on 4 CPUs, **5×–11× faster than Spin**), with
node-side AOT precompilation cached in containerd's content store.

## How it works

1. **Build the shim once per node architecture** (`shim/`):

   ```sh
   # Requires protobuf-compiler (protoc) and libseccomp-dev on Linux
   cargo build --release --locked --manifest-path shim/Cargo.toml
   # Produces shim/target/release/containerd-shim-lean-v1
   ```

2. **Package your app as a ~3 MB `FROM scratch` Wasm OCI image** (no OS, no
   libc, no host binary):

   ```sh
   wasm-tools component unbundle target/wasm32-wasip2/release/my_app.wasm \
     --module-dir /tmp/lean-wasm-ctx/app -o /tmp/lean-wasm-ctx/app/shell.wasm
   mv /tmp/lean-wasm-ctx/app/unbundled-module0.wasm /tmp/lean-wasm-ctx/app/core.wasm
   cp -r target/site/pkg /tmp/lean-wasm-ctx/app/site/pkg
   docker build -f deploy/k8s/shim/Dockerfile.wasm -t ghcr.io/example/leptos-lean-app:wasm /tmp/lean-wasm-ctx
   ```

3. **Install the shim on Kubernetes nodes & apply the `RuntimeClass`**:

   ```sh
   kubectl label node <node-name> leptos-wasi.dev/lean-shim=true
   kubectl apply -f deploy/k8s/shim/installer-daemonset.yaml
   kubectl apply -f deploy/k8s/shim/runtimeclass.yaml
   kubectl apply -f deploy/k8s/shim/deployment-shim.yaml
   ```

4. **Test locally with `ctr`**:

   ```sh
   sudo install -m 0755 shim/target/release/containerd-shim-lean-v1 /usr/local/bin/
   sudo ctr run --rm --net-host --runtime io.containerd.lean.v1 \
     ghcr.io/example/leptos-lean-app:wasm leptos-test /core.wasm
   ```

## Node-side AOT precompilation

`LeanShim` implements `containerd_shim_wasm::shim::Compiler`: when containerd
starts an image with OCI Wasm layers, `LeanCompiler` precompiles the core module
once and caches the `.cwasm` artifact in containerd's content store under
`runwasi.io/precompiled/lean/<cache_key>`. Subsequent pods on the same node skip
Cranelift JIT and boot in **<5 ms**.

## Standard K8s vs `RuntimeClass: lean`

| Mode | Image size | Node setup | Best for |
|---|---|---|---|
| **Phase A** (`deploy/k8s/Dockerfile`) | ~65 MB (distroless + host + `.cwasm`) | None (works on any EKS/GKE/AKS/k3s) | Managed clusters without node shim access |
| **Phase B** (`deploy/k8s/shim/`) | **3.52 MB** (`FROM scratch`, Wasm + assets only) | `containerd-shim-lean-v1` + `RuntimeClass: lean` | SpinKube-style Wasm nodes & high-density clusters |
