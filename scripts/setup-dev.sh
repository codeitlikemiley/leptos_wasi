#!/usr/bin/env bash
# Idempotent development environment setup for the ultra branch.
set -euo pipefail

RUST_VERSION="1.99.0"
WASMTIME_VERSION="50.0.0"
WASM_TOOLS_VERSION="1.243.0"
WASM_BINDGEN_VERSION="0.2.130"
CARGO_LEPTOS_VERSION="0.3.13"
TAILWIND_VERSION="v4.2.1"

case "$(uname -m)" in
  x86_64|amd64)
    LINUX_ARCH="x86_64"
    TAILWIND_ARCH="x64"
    ;;
  aarch64|arm64)
    LINUX_ARCH="aarch64"
    TAILWIND_ARCH="arm64"
    ;;
  *)
    echo "unsupported Linux architecture: $(uname -m)" >&2
    exit 1
    ;;
esac

log() { printf '\n=== %s ===\n' "$1"; }
have_version() {
  local cmd="$1" want="$2"
  command -v "$cmd" >/dev/null 2>&1 && "$cmd" --version 2>&1 | grep -qF "$want"
}

SUDO=""
if [[ "$(id -u)" -ne 0 ]] && command -v sudo >/dev/null 2>&1; then
  SUDO="sudo"
fi

log "System packages"
if command -v apt-get >/dev/null 2>&1; then
  export DEBIAN_FRONTEND=noninteractive
  $SUDO apt-get update -qq
  $SUDO apt-get install -y -qq --no-install-recommends \
    ca-certificates curl git pkg-config libssl-dev libseccomp-dev protobuf-compiler \
    build-essential xz-utils python3 python3-pip python3-venv
fi

log "Rust ${RUST_VERSION} and WebAssembly targets"
if ! command -v rustup >/dev/null 2>&1; then
  curl -sSf https://sh.rustup.rs | sh -s -- -y --default-toolchain "$RUST_VERSION"
  # shellcheck disable=SC1091
  source "${CARGO_HOME:-$HOME/.cargo}/env"
fi
rustup toolchain install "$RUST_VERSION" --profile minimal --component clippy,rustfmt
rustup default "$RUST_VERSION"
rustup target add wasm32-wasip2 wasm32-unknown-unknown

install_prebuilt() {
  local cmd="$1" want="$2" url="$3" inner="$4"
  if have_version "$cmd" "$want"; then
    echo "$cmd $want already installed"
    return 0
  fi
  local tmp
  tmp="$(mktemp -d)"
  curl -fSL -o "$tmp/download" "$url"
  tar -xf "$tmp/download" -C "$tmp"
  $SUDO install -m 0755 "$tmp/$inner" "/usr/local/bin/$cmd"
  rm -rf "$tmp"
  echo "installed $cmd: $("$cmd" --version 2>&1 | head -n1)"
}

log "wasmtime ${WASMTIME_VERSION}"
install_prebuilt wasmtime "$WASMTIME_VERSION" \
  "https://github.com/bytecodealliance/wasmtime/releases/download/v${WASMTIME_VERSION}/wasmtime-v${WASMTIME_VERSION}-${LINUX_ARCH}-linux.tar.xz" \
  "wasmtime-v${WASMTIME_VERSION}-${LINUX_ARCH}-linux/wasmtime"

log "wasm-tools ${WASM_TOOLS_VERSION}"
install_prebuilt wasm-tools "$WASM_TOOLS_VERSION" \
  "https://github.com/bytecodealliance/wasm-tools/releases/download/v${WASM_TOOLS_VERSION}/wasm-tools-${WASM_TOOLS_VERSION}-${LINUX_ARCH}-linux.tar.gz" \
  "wasm-tools-${WASM_TOOLS_VERSION}-${LINUX_ARCH}-linux/wasm-tools"

log "wasm-bindgen ${WASM_BINDGEN_VERSION}"
install_prebuilt wasm-bindgen "$WASM_BINDGEN_VERSION" \
  "https://github.com/wasm-bindgen/wasm-bindgen/releases/download/${WASM_BINDGEN_VERSION}/wasm-bindgen-${WASM_BINDGEN_VERSION}-${LINUX_ARCH}-unknown-linux-musl.tar.gz" \
  "wasm-bindgen-${WASM_BINDGEN_VERSION}-${LINUX_ARCH}-unknown-linux-musl/wasm-bindgen"

log "cargo-leptos ${CARGO_LEPTOS_VERSION}"
if have_version cargo-leptos "$CARGO_LEPTOS_VERSION"; then
  echo "cargo-leptos $CARGO_LEPTOS_VERSION already installed"
else
  # Upstream publishes crates.io releases before GitHub binary releases, so the
  # pinned CLI is built from source. Cargo skips the compile on later runs.
  cargo install cargo-leptos --version "$CARGO_LEPTOS_VERSION" --locked
fi

log "tailwindcss ${TAILWIND_VERSION} (glibc build for cargo-leptos)"
if command -v tailwindcss >/dev/null 2>&1 && \
  timeout 10s tailwindcss --help 2>&1 | grep -qF "${TAILWIND_VERSION#v}"; then
  echo "tailwindcss $TAILWIND_VERSION already installed"
else
  tmp="$(mktemp -d)"
  curl -fSL -o "$tmp/tailwindcss" \
    "https://github.com/tailwindlabs/tailwindcss/releases/download/${TAILWIND_VERSION}/tailwindcss-linux-${TAILWIND_ARCH}"
  $SUDO install -m 0755 "$tmp/tailwindcss" /usr/local/bin/tailwindcss
  rm -rf "$tmp"
  echo "installed tailwindcss $TAILWIND_VERSION"
fi

if [[ "${SETUP_SKIP_CHECK:-0}" != 1 ]]; then
  log "Warm Rust dependency cache"
  cargo check --locked
  cargo check --locked --manifest-path host/Cargo.toml
fi

log "Environment ready"
rustc --version
wasmtime --version | head -n1
wasm-tools --version
wasm-bindgen --version
cargo leptos --version
