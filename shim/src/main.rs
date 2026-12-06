//! Binary entrypoint for `containerd-shim-lean-v1`.

use containerd_shim_lean::LeanShim;
use containerd_shim_wasm::shim::{Cli as _, Config};

fn main() {
    LeanShim::run(Config {
        default_log_level: "info".to_owned(),
        ..Config::default()
    });
}
