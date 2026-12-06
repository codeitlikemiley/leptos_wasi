//! WASIX / Wasmer Edge HTTP/1.1 server for the benchmark counter app.
//!
//! Runs directly on `wasmer run --net` and deploys to Wasmer Edge via
//! `wasmer deploy` (`wasmer.toml` + `app.yaml`).

#![recursion_limit = "256"]

mod alloc;

#[global_allocator]
static ALLOCATOR: alloc::ShardedWasixAlloc = alloc::ShardedWasixAlloc;

use compare_app::{GetCount, Hello, IncrementCount, options, shell};
use leptos_wasi_lean::{
    App, Assets, Hydration,
    wasix::{WasixConfig, serve},
};

include!(concat!(env!("OUT_DIR"), "/pkg.rs"));

fn build_app() -> App {
    let app = App::new()
        .server_fn::<GetCount>()
        .server_fn::<IncrementCount>()
        .server_fn::<Hello>()
        .meta()
        .nonce()
        .assets("/pkg", Assets::embedded(PKG));
    let manifest = PKG
        .iter()
        .find(|(name, _)| *name == "__wasm_split_manifest.json")
        .and_then(|(_, bytes)| std::str::from_utf8(bytes).ok());
    let app = match manifest {
        Some(manifest) => app.split_manifest("/pkg", manifest),
        None => app,
    };
    app.external_hydration_scripts(&options(), Hydration::IslandsRouter, "")
        .ssr(|| shell(options()))
}

fn main() -> std::io::Result<()> {
    let config = WasixConfig::from_env();
    serve(build_app, &config)
}
