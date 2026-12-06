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

## Node-side AOT precompilation & security

- **Filesystem-layer `FROM scratch` images (`Dockerfile.wasm`)**: `docker build`
  emits standard filesystem layers containing `/core.wasm` + `/site/pkg`
  (**3.52 MB**). For Wasm isolation, `containerd-shim-lean-v1` **refuses**
  untrusted `.cwasm` files from the container rootfs and compiles `/core.wasm`
  with Cranelift on pod start.
- **OCI Wasm layers (`application/wasm`)**: when an image declares a Wasm
  architecture and attaches the core module with media type `application/wasm`
  (or `application/vnd.bytecodealliance.wasm.component.layer.v0+wasm`, e.g. via
  `oras push`), `LeanCompiler` precompiles the layer once on the node and caches
  the trusted `.cwasm` artifact in containerd's content store under
  `runwasi.io/precompiled/lean/<cache_key>`. Subsequent pods on the same node
  skip Cranelift JIT and boot in **<5 ms**. Precompiled OCI layers are compiled
  with epoch interruption enabled (incompatible with `--no-epoch` /
  `--epoch-path`).

## Live `containerd 2.4.2` benchmarks

Measured against the **820.9 KiB compressed / 3.52 MB uncompressed** `FROM scratch`
Wasm OCI image (`ctr run --net-host --runtime io.containerd.lean.v1`, `oha`, 100% HTTP 200):

| Endpoint | 4 CPUs (`-c 64`) | 1 CPU (`LEAN_HOST_THREADS=1`, `-c 16`) |
|---|---:|---:|
| `GET /` (counter) | **58,750 req/s** | **14,987 req/s** |
| `GET /about` | **106,712 req/s** | **26,203 req/s** |
| `GET /about` (`islands-router`) | **100,869 req/s** | **27,355 req/s** |
| `POST /api/get_count` | **278,982 req/s** | **67,688 req/s** |
| `POST /api/increment_count` | **261,884 req/s** | **62,646 req/s** |
| `GET /api/hello` | **323,563 req/s** | **77,523 req/s** |
| `GET /pkg/counter.js` | **270,145 req/s** | **65,174 req/s** |

Note: when running raw `ctr` with `FROM scratch` and no `/sys/fs/cgroup` mount,
pass `LEAN_HOST_THREADS` explicitly if you cap CPU quota (Kubernetes mounts
cgroupfs so `LEAN_HOST_THREADS=auto` detects pod CPU limits automatically).

## Standard K8s vs `RuntimeClass: lean`

| Mode | Image size | Node setup | Best for |
|---|---|---|---|
| **Phase A** (`deploy/k8s/Dockerfile`) | ~65 MB (distroless + host + `.cwasm`) | None (works on any EKS/GKE/AKS/k3s) | Managed clusters without node shim access |
| **Phase B** (`deploy/k8s/shim/`) | **3.52 MB** (`FROM scratch`, Wasm + assets only) | `containerd-shim-lean-v1` + `RuntimeClass: lean` | SpinKube-style Wasm nodes & high-density clusters |
