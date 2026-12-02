// Production entrypoint - committed source, not generated.
//
// Vercel's Edge runtime disables compiling wasm from bytes at runtime:
// WebAssembly.compile and WebAssembly.instantiate of a buffer are not
// available in the isolate. The `?module` import is the platform contract
// for shipping wasm: the build pipeline pre-compiles the binary and the
// import yields a WebAssembly.Module.
//
// Initialization is deliberately the async default rather than initSync.
// initSync branches on `instanceof WebAssembly.Module`, a prototype-chain
// check that fails for objects carried across a realm boundary - which is
// exactly how `vercel dev` injects the module it compiled outside the
// isolate - and would misread the module as bytes and throw. The async
// initializer hands the module straight to WebAssembly.instantiate, whose
// type check uses internal slots and is realm-agnostic. The promise is
// created during evaluation and awaited per request, which costs nothing
// once resolved.
import wasmModule from "./pkg/vercel_counter_bg.wasm?module";
import init, { fetch as wasmFetch } from "./pkg/vercel_counter.js";

const ready = init({ module_or_path: wasmModule });

export default async function edge(request) {
  await ready;
  return wasmFetch(request);
}

export const config = { runtime: "edge" };
