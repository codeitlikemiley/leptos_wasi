<div align="center">
  <h1><code>leptos_wasi</code></h1>

  <p>
    <strong>One Leptos application, every deployment shape:
    WASI components, isolate runtimes, containers, and Lambda.</strong>
  </p>
</div>

`leptos_wasi` connects Leptos server functions, routing, streaming SSR,
islands, and static assets to the platform of your choice through one
shared handler core. The same application source - same routes, same
server functions, same shell - compiles to a WASI HTTP component for
Wasmtime or Spin, a wasm module for Cloudflare Workers or WinterCG edge
runtimes, or a plain native binary for Lambda and container platforms.

https://github.com/user-attachments/assets/6596e0f3-80c0-4258-a4e3-f85c41b328b4

## Where do you want to run?

Pick the platform; the feature and the example follow. Every row is the
same counter application - identical UI, identical server functions -
deployed a different way, which is the proof that the adapter boundary
holds.

| Platform | Feature | Artifact | Example | Validated |
|---|---|---|---|---|
| **Cloudflare Workers** | `workers` | wasm isolate | [`examples/cf-counter`](./examples/cf-counter) | real production deploy |
| **Netlify Edge** | `edge` | wasm isolate | [`examples/netlify-counter`](./examples/netlify-counter) | real Deno roundtrip |
| **Vercel Edge** | `edge` | wasm isolate | [`examples/vercel-counter`](./examples/vercel-counter) | `edge-runtime` roundtrip of the module; `?module` loading needs real deploy |
| **AWS Lambda** | `aws` | native binary | [`examples/aws-counter`](./examples/aws-counter) | Lambda emulator + DynamoDB protocol |
| **Google Cloud Run** | `serve` | native binary | [`examples/gcp-counter`](./examples/gcp-counter) | Firestore emulator, streaming proven |
| **Azure Container Apps** | `serve` | native binary | [`examples/azure-counter`](./examples/azure-counter) | azurite signed-REST roundtrip |
| **Wasmtime / Spin** | `wasip2` / `wasip3` | WASI component | [`examples/counter`](./examples/counter) | full CI matrix; browser hydration lane is Wasmtime |

The three adapter families cover their platform class, not just the
listed vendor: `serve` is correct for Fly.io, a VPS, or Kubernetes;
`edge` targets any runtime speaking the standard Fetch API.

On reading the validation column honestly: the harnesses are the vendors'
own runtimes or faithful emulators, but they cannot enforce every
production restriction - the Vercel row is the worked example. The Edge
runtime forbids compiling wasm from bytes, which only a real deployment
(or `vercel dev`) exercises through the `?module` pipeline; the harness
validates the module's behavior, not the loading contract. Each example
README states precisely what its validation does and does not prove.

### Templates

The fastest path is a scaffold. Every platform row has a [Spin
template](https://github.com/codeitlikemiley/leptos-spin) - they need
nothing but `spin` itself to generate, despite the name:

```sh
spin templates install --git https://github.com/codeitlikemiley/leptos-spin
spin new my-app -t leptos-aws        # or leptos-cloudflare, leptos-gcp,
                                     # leptos-azure, leptos-netlify, leptos-vercel
```

## Features

| Feature | Default | Purpose |
|---|---:|---|
| `wasip2` | Yes | Preview 2 incoming handler and cooperative pollable executor |
| `wasip3` | No | Preview 3 async HTTP adapter and host task spawner |
| `workers` | No | Cloudflare Workers adapter (`wasm32-unknown-unknown`) |
| `edge` | No | WinterCG isolate adapter: Netlify Edge, Vercel Edge, standard Fetch API runtimes |
| `aws` | No | AWS Lambda adapter (native binary on tokio, no wasm) |
| `serve` | No | Native HTTP server for container platforms and bare metal |
| `islands-router` | No | Request-aware Leptos islands-router SSR |
| `tracing` | No | Structured request spans without installing a subscriber |

Releases use the crates.io package name `leptos-wasi-runtime` because
publication access to the upstream `leptos_wasi` package is not available.
The dependency alias and library target remain `leptos_wasi`, so Rust
import paths are unchanged.

For the WASI Preview 2 component targets (the default):

```toml
[dependencies]
leptos_wasi = { package = "leptos-wasi-runtime", version = "0.5.5" }
```

For every other target, replace that one key - TOML allows only one
`leptos_wasi` entry - turning off the default component features and
naming the platform feature:

```toml
[dependencies]
leptos_wasi = { package = "leptos-wasi-runtime", version = "0.5.5", default-features = false, features = ["serve"] }
```

The features are additive. Enabling `wasip3` does not disable or replace
the `wasip2` API; a single dependency graph can compile both component
entrypoints.

## How the adapters work

Every adapter is a thin shell around one shared core. The adapter owns
only the platform boundary - how requests arrive, how responses leave,
what the executor is - and everything else is shared: server-function
registration, route discovery and validation, streaming SSR, the request
body policy, static asset handling. That is why the counter examples can
be byte-identical across six platforms, and why `serve` and `edge` each
covered two additional platforms with zero adapter changes.

What differs per platform is honest and documented per entrypoint below:
Lambda buffers bodies because the platform does, `serve` streams in both
directions so progressive SSR flushing reaches the client, the isolate
runtimes are single-threaded wasm with JavaScript-valued futures.

One practical note applying everywhere: hydration asset names are wired
through `[env] LEPTOS_OUTPUT_NAME` in each example's `.cargo/config.toml`
rather than shell assignments, so builds behave identically on Windows,
in Docker, and in CI.

## Entrypoints

Every typed server function uses the single canonical registration API in
every runtime:

```rust
handler
    .with_server_fn::<CreateTodo>()
    .with_server_fn::<DeleteTodo>();
```

The 0.3 aliases `with_server_fn_axum` and `with_server_fn_generic` were
removed. Axum-compatible body types remain an internal compatibility detail
of the code generated by Leptos; `leptos_wasi` does not run an Axum server.

### Preview 3 entrypoint (Wasmtime, Spin)

```rust
use leptos_wasi::wasip3::prelude::{Handler, init_wasip3_spawner};
```

### Preview 2 entrypoint (Wasmtime, Spin)

```rust
use leptos_wasi::wasip2::prelude::{
    Handler, IncomingRequest, Mode, ResponseOutparam, WasiExecutor,
};
```

The component model targets are the original deployment shape: the whole
application compiles to one `wasi:http` component, middleware composes
externally through WAC, and the host governs sockets, memory, and
instance lifecycle. See [Tested Compatibility](./COMPATIBILITY.md) for
the exact host versions and [Spin final-WASI compatibility](./SPIN_COMPATIBILITY.md)
for the Spin gates.

### Cloudflare Workers entrypoint

The `workers` feature adapts the same handler core to Cloudflare Workers
via `workers-rs`. The app compiles to `wasm32-unknown-unknown` (not a
WASI target) and bundles with `worker-build`; workerd does not implement
the component model, so this target is a separate artifact from the
Spin/Wasmtime component, built from the same application code.

```toml
leptos_wasi = { package = "leptos-wasi-runtime", version = "0.5.5", default-features = false, features = ["workers"] }
```

```rust
use leptos_wasi::workers::prelude::{Handler, init_workers_spawner};

#[worker::event(fetch)]
async fn fetch(
    req: worker::HttpRequest,
    env: worker::Env,
    _ctx: worker::Context,
) -> worker::Result<http::Response<leptos_wasi::response::Body>> {
    console_error_panic_hook::set_once();
    init_workers_spawner().map_err(worker_error)?;

    let conf = get_configuration(None).map_err(worker_error)?;
    let leptos_options = conf.leptos_options;

    let handler = Handler::build(req).await.map_err(worker_error)?;
    let handler = handler
        .with_server_fn::<GetCount>()
        .generate_routes(App)
        .map_err(worker_error)?;

    // `Env` is `Send + Sync` (the isolate is single-threaded), so server
    // functions can recover it with `use_context` for KV/D1/R2 access.
    Ok(handler
        .handle_with_context(move || shell(leptos_options.clone()), move || {
            provide_context(env.clone());
        })
        .await)
}
```

Serve static files through Workers Static Assets (`[assets]` in
`wrangler.toml` pointing at `target/site`) instead of a fileserver
component: assets are then answered by the platform without invoking the
worker. `examples/cf-counter` is the complete shape, deployed and
validated in production.

### WinterCG edge entrypoint (Netlify Edge, Vercel Edge)

The `edge` feature targets the standard Fetch API directly - no vendor
crate, unlike the Cloudflare adapter. The `web_sys`/`http` conversions
are implemented in the crate, with `wasm-streams` bridging both
directions: request bodies genuinely stream through the shared ingest
(size policy and read deadline apply while bytes arrive), and rendered
responses leave as a `ReadableStream` uncollected, so progressive SSR
flushing reaches the client inside the isolate.

```toml
leptos_wasi = { package = "leptos-wasi-runtime", version = "0.5.5", default-features = false, features = ["edge"] }
```

```rust
use leptos_wasi::edge::prelude::{Handler, init_edge_spawner};

#[wasm_bindgen]
pub async fn fetch(request: web_sys::Request) -> Result<web_sys::Response, JsError> {
    console_error_panic_hook::set_once();
    init_edge_spawner().map_err(js_error)?;

    let conf = get_configuration(None).map_err(js_error)?;
    let leptos_options = conf.leptos_options;

    let handler = Handler::build(request).await.map_err(js_error)?;
    let handler = handler
        .with_server_fn::<GetCount>()
        .generate_routes(App)
        .map_err(js_error)?;

    handler
        .handle_with_context(move || shell(leptos_options.clone()), || {})
        .await
        .map_err(js_error)
}
```

The whole application - SSR, server functions, backend - is one wasm
module. The examples document the edge-specific facts: `std::env` is
empty so configuration reaches the runtime's own environment through
reflection, and `SendWrapper` witnesses the single-threaded invariant
for JavaScript-valued futures.

Packaging differs per platform because the runtimes differ. Netlify Edge
is Deno: byte compilation is legal but the bundler carries only
JavaScript, so the wasm is embedded as base64 into one self-contained
file (`embed-wasm.mjs`). Vercel's Edge runtime forbids compiling wasm
from bytes outright - `WebAssembly.compile` and `instantiate` of a
buffer are disabled in the isolate - so the wasm ships as a binary asset
imported through the platform's `?module` contract, which pre-compiles
it at build time. The same adapter serves both because the platform
difference lives entirely in the packaging layer, not the module.

### AWS Lambda entrypoint

The `aws` feature adapts the handler core to AWS Lambda through
`lambda_http`. Unlike the wasm targets this is a native binary: plain
tokio, no wasm, no single-threaded executor constraint. Event sources -
function URLs, API Gateway, ALBs - buffer request bodies before
invocation, so there is no streaming ingest deadline; responses are
likewise collected whole because the platform serializes one response
object per invocation.

```toml
leptos_wasi = { package = "leptos-wasi-runtime", version = "0.5.5", default-features = false, features = ["aws"] }
```

```rust
use leptos_wasi::aws::prelude::{Handler, init_aws_spawner};

#[tokio::main]
async fn main() -> Result<(), lambda_http::Error> {
    lambda_http::run(lambda_http::service_fn(handle)).await
}

async fn handle(
    request: lambda_http::Request,
) -> Result<http::Response<lambda_http::Body>, lambda_http::Error> {
    init_aws_spawner()?;
    let conf = get_configuration(None)?;
    let leptos_options = conf.leptos_options;

    let handler = Handler::build(request).await?;
    let handler = handler
        .with_server_fn::<GetCount>()
        .generate_routes(App)?;

    handler
        .handle_with_context(move || shell(leptos_options.clone()), || {})
        .await
        .map_err(Into::into)
}
```

Server functions run inside the same invocation and reach DynamoDB, S3,
or any other AWS service through the regular SDKs - see
`examples/aws-counter` for the complete shape, including the function-URL
versus API Gateway stage-prefix caveat and the atomic-but-not-idempotent
increment semantics.

### Native server entrypoint (Cloud Run, Container Apps, bare metal)

The `serve` feature covers every platform that hands the application a
port and expects HTTP on it. Bodies stream in both directions -
progressive SSR flushing reaches the client - and `serve::run` bundles
the harness: spawner install, listener, per-connection hyper serving,
and SIGTERM-aware shutdown that drains in-flight connections before the
process exits.

```toml
leptos_wasi = { package = "leptos-wasi-runtime", version = "0.5.5", default-features = false, features = ["serve"] }
```

```rust
use leptos_wasi::serve::prelude::{Handler, run};

#[tokio::main]
async fn main() {
    let conf = get_configuration(None).expect("leptos configuration");
    let leptos_options = conf.leptos_options;
    let port: u16 = std::env::var("PORT")
        .ok()
        .and_then(|port| port.parse().ok())
        .unwrap_or(8080);
    // The closure's error type is boxed so ingest, registration, and
    // render errors all convert into one shape.
    type Error = Box<dyn std::error::Error + Send + Sync>;
    run(([0, 0, 0, 0], port).into(), move |request| {
        let leptos_options = leptos_options.clone();
        async move {
            let handler = Handler::build(request).await?;
            let handler = handler
                .with_server_fn::<GetCount>()
                .generate_routes(App)?;
            let response = handler
                .handle_with_context(move || shell(leptos_options.clone()), || {})
                .await?;
            Ok::<_, Error>(response)
        }
    })
    .await
    .expect("server must serve");
}
```

`serve::run` takes any `Fn(Request) -> Future` closure once per request;
applications needing their own listener logic - TLS termination, multiple
sockets, a header-read deadline for a directly exposed listener - use
`serve::Handler` directly and drive hyper themselves. `examples/gcp-counter`
and `examples/azure-counter` are the complete shapes, including the
Dockerfiles that are the whole deploy artifacts.

## Request policy

The default maximum buffered incoming body is 16 MiB. Configure a smaller
application-specific limit when building either handler:

```rust
use leptos_wasi::prelude::HandlerConfig;

let config = HandlerConfig::default()
    .with_max_request_body_size(2 * 1024 * 1024);
```

Pass `config` to the runtime handler's `build_with_config` method. Declared
and collected bodies over the limit receive `413 Payload Too Large`;
invalid or conflicting Content-Length values receive `400 Bad Request`.

The size limit bounds how large a body may be, never how long it may take
to arrive. A client that trickles bytes, or stalls without closing, holds
the instance until the platform ends the request. Request deadlines belong
at the ingress for that reason, but when an ingress cannot supply one, an
optional whole-body budget is available:

```rust
let config = HandlerConfig::default()
    .with_request_body_timeout_ns(5_000_000_000); // 5 seconds
```

It is `None` by default, so no existing deployment changes behaviour.
Exceeding it produces `408 Request Timeout`. The budget covers the whole
body rather than the gap between chunks, so a client feeding one byte at a
time cannot refresh it.

Incoming bodies are currently buffered. `SsrMode::Async` buffers the whole
page before the first byte; prefer `InOrder` or `OutOfOrder` when TTFB
matters. Request-body streaming, WebSockets, HTTP trailers, static SSR
generation, byte ranges, and automatic precompressed asset negotiation are
not supported. See [Production Support](./PRODUCTION.md) for the complete
contract and [Performance Baseline](./PERFORMANCE.md) for the recorded
comparison.

## Reusing the route table

`generate_routes` still discovers on every SSR request. When the host or
runtime reuses an instance, discover once per instance and install the
table with `generate_routes_from`. `thread_local!` is the usual choice in
a single-threaded runtime; `std::sync::OnceLock` is equivalent if you
prefer a static.

```rust
thread_local! {
    static ROUTES: Result<RouteTable, RegistrationError> =
        RouteTable::discover(App, None, || {});
}
// per request:
let routes = ROUTES.with(Clone::clone)?;
handler.generate_routes_from(&routes)?;
```

Discovery context must stay request-independent. Per-request context
belongs in `handle_with_context`.

## Validating the route table

Route discovery renders the whole application, so the handler skips it on
requests that cannot use the SSR router: a server function, a static
asset, or an already-selected response resolves without it. An application
reached only through those paths therefore never validates its route table
while serving.

`validate_route_table` closes that gap from a test. It applies exactly the
rules the request path applies - duplicate patterns, including ones
differing only by parameter name, and unsupported `SsrMode::Static`
routes - and shares its implementation with the request path, so the two
cannot drift apart.

```rust
#[test]
fn route_table_is_valid() {
    leptos_wasi::validate_route_table(App, None, || {})
        .expect("route table should be valid");
}
```

## Static assets

```rust
fn serve_static_files(path: String) -> Option<leptos_wasi::response::Body> {
    // `path` is normalized and relative to the registered URI prefix.
    std::fs::read(format!("/site/pkg/{path}"))
        .ok()
        .map(|bytes| leptos_wasi::response::Body::Sync(bytes.into()))
}

let handler = handler.static_files_handler("/pkg", serve_static_files)?;
```

The handler accepts GET and HEAD, rejects encoded separators and
traversal, and passes only a normalized relative path to the callback.
The callback must still prevent symlinks inside its asset root from
resolving outside that root. Guest-served responses set `Content-Type`,
`X-Content-Type-Options: nosniff`, and `Content-Length`; they set no
`Cache-Control`, `ETag`, or `Last-Modified`, and conditional requests are
not answered with `304`. For high-volume production assets, or anywhere
caching and revalidation headers matter, prefer a host fileserver or CDN -
the platform examples each demonstrate their platform's split: Workers
Static Assets, the Netlify/Vercel CDN, embedded rust-embed binaries for
Lambda and containers.

## Islands and split browser WASM

Leptos islands and browser WASM splitting work with the Preview 3 server
component on Wasmtime 50.0.0; the browser CI job runs that lane. Splitting
affects the browser target (`wasm32-unknown-unknown`), not the server
artifact.

```rust
#[wasm_bindgen::prelude::wasm_bindgen]
pub fn hydrate() {
    leptos::mount::hydrate_islands();
}

#[island(lazy)]
fn CounterIsland() -> impl IntoView {
    // Only this interactive island is included in its lazy browser chunk.
}
```

Render `<HydrationScripts options islands=true />`, build the frontend
with splitting, and deploy the complete `target/site/pkg` directory:

```bash
cargo leptos build --release --split --frontend-only
# The server component compiles outside cargo-leptos, and the WASI counter
# carries no .cargo/config.toml - set the output name inline or the
# hydration references render empty.
LEPTOS_OUTPUT_NAME=counter \
  cargo build --lib --target wasm32-wasip2 --release --no-default-features --features ssr
```

Keep Cargo Leptos `hash-files` disabled for this WASI flow. Current Leptos
hash manifest discovery relies on `current_exe()`, which Rust's WASI
standard library does not support. Deploy the unhashed package atomically
and avoid long-lived asset caching.

Enable `islands-router` in both the browser application and `leptos_wasi`
only when using Leptos client-side islands navigation. Ordinary multi-page
islands do not require it.

## Middleware and composition

Whole-service HTTP middleware is a separate deployment concern. A WASIp3
middleware component can wrap this terminal service through standard
component composition; it does not require another Handler builder method.
For the non-component platforms, middleware is ordinary platform
concern - a CDN rule, a Lambda layer, a reverse proxy.

Typed authentication, Cedar/SpiceDB authorization, and trusted ingress
live in the separately versioned `wasi-auth` repository, not in this
crate. HTTP middleware lives in `wasi-http-middleware`. See
[WASIp3 HTTP Middleware](./MIDDLEWARE.md) for the boundary between
component middleware, server-function middleware, and ingress policy,
including the validated composition matrix.

## Performance

The largest throughput lever for a WASIp2 deployment is not in this crate.
`wasmtime serve --max-instance-reuse-count` defaults to **1 for WASIp2** and
**128 for WASIp3**, so a Preview 2 deployment rebuilds the component for
every request unless it opts out - measured at about 14% of throughput.

Reuse also makes guest statics outlive a request, so test your application
under it before enabling it. Pair it with a `RouteTable` (see [Reusing the
route table](#reusing-the-route-table)) so discovery is not paid again on
every SSR request. See [Production
Support](./PRODUCTION.md#component-instance-reuse) for the measurements and
the obligation, and [Performance Baseline](./PERFORMANCE.md) for the method.
[Comparison with native axum](./PERFORMANCE.md#comparison-with-native-axum)
records throughput against `leptos_axum`, Wasmtime against Spin, and where
the difference comes from.

A redirect carried by a server-function response has its `Location` reduced
to a same-origin path before it is sent. A `Location` written through
`ResponseOptions`, including by `leptos_wasi::prelude::redirect`, is sent as
written. See [Production Support](./PRODUCTION.md#request-and-response-contract)
for the exact rule and how it differs from `leptos_axum` and `leptos_actix`.

## Content Security Policy

`leptos_wasi` provides a fresh Leptos nonce for every request, alongside the
other standard contexts, and stamps it onto the inline streaming `<script>`
elements it emits. Split-WASM preload links emitted by this crate use that
same nonce on the `nonce` attribute and `crossorigin="anonymous"`. It does
not emit a `Content-Security-Policy` header. An application can emit one
with no additional `leptos_wasi` API by writing the header through
`ResponseOptions` while the first chunk of the document is rendered:

```rust
use http::{HeaderValue, header::CONTENT_SECURITY_POLICY};
use leptos::prelude::use_context;
use leptos_wasi::prelude::ResponseOptions;

#[cfg(feature = "ssr")]
fn provide_csp() {
    let (Some(res), Some(nonce)) =
        (use_context::<ResponseOptions>(), leptos::nonce::use_nonce())
    else {
        return;
    };
    let policy = format!(
        "default-src 'self'; \
         script-src 'self' 'nonce-{nonce}' 'wasm-unsafe-eval'; \
         style-src 'self'; \
         connect-src 'self'; \
         object-src 'none'; \
         base-uri 'self'; \
         frame-ancestors 'none'"
    );
    // When `/pkg` is served from a CDN, add that origin to `script-src` and
    // `connect-src` as well, or the split WASM fetch and hydration scripts
    // are blocked.
    if let Ok(value) = HeaderValue::from_str(&policy) {
        res.insert_header(CONTENT_SECURITY_POLICY, value);
    }
}

#[component]
pub fn App() -> impl IntoView {
    provide_meta_context();
    #[cfg(feature = "ssr")]
    provide_csp();
    // ...
}
```

`ResponseOptions` is merged into the response after the first body chunk
has been awaited, so a header written synchronously from the application
component lands on the final response.

## Examples

| Example | Platform family | Backend demonstrates |
|---|---|---|
| [`counter`](./examples/counter) | WASI component | SQLite persistence behind a private HTTP boundary, islands, split WASM |
| [`cf-counter`](./examples/cf-counter) | Cloudflare Workers | Durable Object atomic increments |
| [`aws-counter`](./examples/aws-counter) | AWS Lambda | DynamoDB atomic `ADD` increments |
| [`gcp-counter`](./examples/gcp-counter) | Cloud Run / containers | Firestore transactions with retry |
| [`azure-counter`](./examples/azure-counter) | Container Apps | Table Storage ETag optimistic concurrency over signed REST |
| [`netlify-counter`](./examples/netlify-counter) | Netlify Edge | Upstash Redis server-atomic `INCR` |
| [`vercel-counter`](./examples/vercel-counter) | Vercel Edge | Upstash Redis server-atomic `INCR` |
| [`production-counter`](./examples/production-counter) | WASI component | the production-shaped persistence service |
| [`axum-vs-wasi`](./examples/axum-vs-wasi) | comparison | rendering-pipeline equivalence fixture |

Every counter is the same application: identical UI, identical server
functions, byte-comparable source. What each one proves about its platform
is in its own README.

## Requirements

- Rust 1.94.0 or newer. CI and `rust-toolchain.toml` pin 1.99.0
- `wasm32-wasip2` for the component targets, `wasm32-unknown-unknown` for
  the isolate targets, no extra target for the native ones
- Cargo Leptos 0.3.11 for the included islands example. 0.3.6 leaves
  `__wbindgen_placeholder__` imports in the split module, so the browser
  never instantiates it
- `wasm-bindgen-cli` 0.2.129, matching the counter's locked browser crate
- Wasmtime 50.0.0 and official Spin 4.2.5 serve this revision's Preview 3
  test-app, including server-function POST and SSR

The Rust target name is `wasm32-wasip2` for both component models. The
`wasip2` and `wasip3` crate features select the host bindings and
executor, not the Rust compilation target.

## Upgrade and operations

- Read [Migration guide](./MIGRATION.md) before upgrading.
- Read [Production Support](./PRODUCTION.md) before exposing a deployment
  to public traffic.
- Review [Performance Baseline](./PERFORMANCE.md) and retain the CI soak
  artifacts before a release.
- Run `cargo make ci` for the complete local verification matrix.
- After installing Chromium through Playwright, run
  `HOST=wasmtime ./tests/browser/run.sh` to verify lazy split-WASM
  hydration against the blocking final-WASI host.
- The middleware, authorization, and trusted-ingress harnesses are
  documented in [WASIp3 HTTP Middleware](./MIDDLEWARE.md); they exercise
  the component-composition deployment shape specifically.
