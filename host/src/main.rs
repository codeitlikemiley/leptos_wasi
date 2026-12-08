//! CLI entrypoint for `lean-wasmtime-host`.

fn main() -> anyhow::Result<()> {
    lean_wasmtime_host::run_cli()
}
