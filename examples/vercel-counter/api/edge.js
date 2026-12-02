// Production entrypoint - committed source, not generated.
//
// Vercel's Edge runtime disables compiling wasm from bytes at runtime:
// WebAssembly.compile and WebAssembly.instantiate of a buffer are not
// available in the isolate. The `?module` import is the platform contract
// for shipping wasm: the build pipeline pre-compiles the binary and the
// import yields a WebAssembly.Module, which initSync only instantiates -
// the glue's compile path is never taken because the module is already
// compiled. Instantiation is synchronous so the handler exists as soon as
// the module finishes evaluating, which is the isolate's contract.
import wasmModule from "./pkg/vercel_counter_bg.wasm?module";
import { initSync, fetch as wasmFetch } from "./pkg/vercel_counter.js";

initSync({ module: wasmModule });

export default async function edge(request) {
  return wasmFetch(request);
}

export const config = { runtime: "edge" };
