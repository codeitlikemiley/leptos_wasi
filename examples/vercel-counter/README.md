# vercel-counter: Leptos SSR in a Vercel Edge Function

The [`leptos_wasi`](https://crates.io/crates/leptos-wasi-runtime) `edge`
adapter end to end: the entire application - SSR, server functions, the
counter backend - compiles to **one wasm module** running inside the
isolate, speaking the standard Fetch API. No compatibility shim, no
vendor crate: Vercel Edge is a standards-based V8 isolate, so the export signature
*is* the contract.

## How the wasm reaches the isolate

Vercel's Edge runtime disables compiling wasm from bytes at runtime:
`WebAssembly.compile` and `WebAssembly.instantiate` of a buffer are not
available in the isolate, full stop. The one supported path is the
`?module` import: Vercel's build pipeline pre-compiles the binary and the
import yields a `WebAssembly.Module`, which the glue then only
*instantiates*. `api/edge.js` is therefore committed source with that
import shape, not a generated bundle. Initialization uses the async
default rather than `initSync` on purpose: `initSync` branches on
`instanceof WebAssembly.Module`, a prototype-chain check that fails for
objects carried across a realm boundary - exactly how `vercel dev`
injects the module it compiles outside the isolate - while the async
initializer hands the module straight to `WebAssembly.instantiate`,
whose type check is realm-agnostic.

This is also why the packaging differs from the Netlify example despite
the shared adapter: Netlify Edge is Deno, where byte compilation is
legal and the bundler carries only JavaScript, so embedding the wasm as
base64 is correct there and wrong here.

## How the edge targets differ

- **Everything is wasm here.** Unlike the native-binary platforms, the
  server side compiles to `wasm32-unknown-unknown` and runs single-threaded
  on the isolate's microtask queue - the same execution model as the
  Cloudflare adapter, without the `worker` crate.
- **Bodies stream in both directions.** Request bodies flow through the
  shared ingest with the size policy and read deadline applied while bytes
  arrive; rendered responses leave as a `ReadableStream` through
  `wasm-streams`, so progressive SSR flushing reaches the client.
- **Non-Send JavaScript values are sound anyway.** reqwest's wasm backend
  holds JS objects across awaits; server functions must produce `Send`
  futures. `SendWrapper` witnesses that inside an isolate nothing crosses
  threads because no second thread exists - the same invariant the
  `worker` crate relies on.
- **`LEPTOS_OUTPUT_NAME` is compile-time env.** wasm has no runtime
  environment, so leptos bakes the output name into the binary when the
  wasm is built. The project's `.cargo/config.toml` supplies it on every
  platform - no per-command shell wiring to forget.

## The backend

Upstash Redis over REST - the canonical Netlify/Vercel pairing. `INCR` is
atomic on the server by Redis's single-threaded command execution, so the
counter needs neither transactions nor ETag retries: one roundtrip returns
the authoritative total, the same contract every platform in this series
has. `std::env` is empty on wasm, so the configuration reaches
`process.env` through JavaScript reflection - honest about its target,
since the Vercel edge runtime polyfills it. One consequence to know
before deploying: Vercel discovers edge-function environment variables by
statically analyzing the *JavaScript*, and the references inside the wasm
are invisible to it - set `UPSTASH_REDIS_REST_URL` and
`UPSTASH_REDIS_REST_TOKEN` explicitly in the project environment.

## Building

```sh
# Hydration bundle + static assets into target/site
cargo leptos build

# The edge server module itself. cargo leptos build does not produce it:
# it builds the browser hydration wasm and (for binary targets) a native
# server, while the edge target is wasm with the ssr feature. The output
# name comes from .cargo/config.toml - no inline env needed.
cargo build --lib --features ssr \
  --target wasm32-unknown-unknown --profile wasm-release

# wasm-bindgen glue into api/pkg, which api/edge.js imports
wasm-bindgen target/wasm32-unknown-unknown/wasm-release/vercel_counter.wasm \
  --out-dir api/pkg --target web
```

## Local validation - and exactly what it proves

The validation harness runs the module inside the `edge-runtime` npm
package - the same V8 isolate implementation Vercel ships - embedding the
wasm bytes across the isolate boundary and mimicking the CDN/edge split.
Instantiation is synchronous (`initSync`) because the runtime honors
listeners registered during evaluation. Validated: SSR 200 with correct
hydration references, increments distinct and sequential through the wasm
module against the Upstash REST shape, streaming SSR carrying both
fallback and resolution.

The caveat that shapes how much this proves: the harness does **not**
enforce the production prohibition on byte-compilation, and `?module` is
a build-pipeline feature no local runner evaluates - the harness
therefore validates the wasm module's *behavior* (SSR correctness,
streaming, server-function roundtrips) but cannot validate the production
*loading* contract. That contract is verifiable only against the real
platform: `vercel dev` processes `?module` through the same pipeline, and
`vercel deploy` is the full proof. This gap is precisely why the original
embedded-bytes packaging survived local validation while being wrong for
production - treat the harness as necessary evidence, not sufficient.

## Deploying

`vercel.json` routes everything except `/pkg/*` through the edge
function while the CDN serves `target/site` directly. Set the two
Upstash variables in the Vercel environment and `vercel deploy`. The
CLI workflow is the supported path because the wasm artifacts are
build output: a Git-connected deployment checks out a tree that does
not contain them, so it needs its own build step compiling the module
and running wasm-bindgen before Vercel's pipeline takes over.
