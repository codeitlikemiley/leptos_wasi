# Benchmarks

| Directory | What it is |
|---|---|
| [`compare/`](compare) | One Leptos counter app on Axum, ntex, the original leptos_wasi, and this adapter on `wasmtime serve` and the custom host, with a browser check for each |
| [`host/`](host) | Harness for adapter and host changes: plans, the one-CPU A/B gate, ntex and Ruvel baselines, and every recorded run |
| [`guest/`](guest) | The bench app used by `host/` |
| [`crypto/`](crypto) | Stateful auth/session guest comparing pure-Wasm software crypto vs host-accelerated `lean:crypto/v1` |

Results and methodology: [docs/benchmarks.md](../docs/benchmarks.md) ([same-app & targets](../docs/benchmarks/same-app.md), [H1/H2/H3 transports](../docs/benchmarks/transports.md), [crypto & compression](../docs/benchmarks/crypto.md), [adapter & history](../docs/benchmarks/adapter-and-history.md)).

The browser recording of the compare app on all five servers is on
[PR #57](https://github.com/codeitlikemiley/leptos_wasi/pull/57#issuecomment-7400155872).
