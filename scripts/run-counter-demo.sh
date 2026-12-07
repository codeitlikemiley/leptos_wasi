#!/usr/bin/env bash
# Build and serve the styled counter comparison app on the custom Wasmtime host.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
PORT="${PORT:-8090}"
THREADS="${THREADS:-2}"
COMPARE="$ROOT/benchmarks/compare"
HOST_BIN="$ROOT/host/target/release/lean-wasmtime-host"

# Leptos derives the browser wasm import name from this at compile time;
# without it counter.js requests counter_bg.wasm, which cargo-leptos does not write.
export LEPTOS_OUTPUT_NAME=counter

cd "$COMPARE/app"
cargo leptos build --release --split --frontend-only

cd "$COMPARE/lean"
COMPARE_PKG="$COMPARE/target/site/pkg" COMPARE_SITE_ROOT=/site \
  cargo build --release --locked --target wasm32-wasip2

mkdir -p target/run/core
wasm-tools component unbundle target/wasm32-wasip2/release/compare_lean.wasm \
  --module-dir target/run/core -o target/run/shell.wasm

cargo build --release --locked --manifest-path "$ROOT/host/Cargo.toml"

echo "Serving styled counter demo at http://127.0.0.1:$PORT"
exec "$HOST_BIN" --threads "$THREADS" --addr "127.0.0.1:$PORT" \
  --assets "/pkg=$COMPARE/target/site/pkg" \
  target/run/core/unbundled-module0.wasm
