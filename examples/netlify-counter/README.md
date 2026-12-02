# netlify-counter: Leptos SSR in a Netlify Edge Function

The [`leptos_wasi`](https://crates.io/crates/leptos-wasi-runtime) `edge`
adapter end to end: the entire application - SSR, server functions, the
counter backend - compiles to **one wasm module** running inside the
isolate, speaking the standard Fetch API. No compatibility shim, no
vendor crate: Netlify Edge is Deno, and Deno is WinterCG, so the export
signature *is* the contract.

## Why the wasm is embedded in the JavaScript

The edge function is one self-contained JavaScript file: `embed-wasm.mjs`
inlines the wasm bytes as base64 into the wasm-bindgen glue and
instantiates synchronously. Both choices are deliberate. A runtime fetch
of a `.wasm` binary depends on how the platform bundler treats binary
assets, which is exactly the kind of behavior that differs between a
local harness and production - and Netlify's bundler carries only
JavaScript in the first place, so a separate `.wasm` binary cannot ship
at all. Byte compilation is legal here: Netlify Edge is Deno, which
places no restriction on `new WebAssembly.Module(bytes)` - unlike the
Vercel isolate, where the same approach is forbidden outright (see the
vercel-counter README). Synchronous
instantiation registers the handler during initial evaluation, which is
the edge-runtime contract - listeners that appear only after evaluation
do not exist as far as the isolate is concerned. The production module
shipped here is byte-for-byte the artifact validated inside the runtime.
The bundle is gitignored as generated output: the documented build
pipeline regenerates it before every deploy.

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
  wasm is built. The build commands below set it; forgetting it produces
  pages whose hydration references are empty.

## The backend

Upstash Redis over REST - the canonical Netlify/Vercel pairing. `INCR` is
atomic on the server by Redis's single-threaded command execution, so the
counter needs neither transactions nor ETag retries: one roundtrip returns
the authoritative total, the same contract every platform in this series
has. `std::env` is empty on wasm, so the configuration reaches
`Deno.env` through JavaScript reflection - honest about its target,
because Netlify Edge is Deno.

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

# wasm-bindgen glue, then the self-contained edge bundle
wasm-bindgen target/wasm32-unknown-unknown/wasm-release/netlify_counter.wasm \
  --out-dir netlify/edge-functions/pkg --target web
node embed-wasm.mjs netlify/edge-functions/pkg netlify_counter netlify \
  netlify/edge-functions/ssr.js
```

## Local validation

The dev harness mimics the production split in plain Deno: `/pkg/*` answers
from `target/site` like the CDN would, everything else forwards to the wasm
module exactly as the production glue does:

```sh
UPSTASH_REDIS_REST_URL=<url> UPSTASH_REDIS_REST_TOKEN=<token> \
  deno run --allow-net --allow-read --allow-env dev-server.ts
```

Validated against a mock implementing the Upstash REST shape: SSR 200 with
correct hydration references, increments 2/3/4 distinct and sequential
through the wasm module, streaming SSR carrying both fallback and
resolution.

## Deploying

`netlify.toml` publishes `target/site` to the CDN and routes everything
else through the edge function, which excludes `/pkg/*`. Set the two
Upstash variables in the Netlify environment and `netlify deploy`.
