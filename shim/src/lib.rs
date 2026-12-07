//! `containerd-shim-wasm` (`runwasi`) shim for `leptos-wasi-lean` apps.
//!
//! Runs `FROM scratch` Wasm OCI images (containing only `core.wasm` and
//! optional static assets) directly on [`lean_wasmtime_host`], with node-side
//! AOT precompilation cached in containerd's content store for OCI Wasm layers.

use std::fs::File;
use std::hash::Hash;
use std::io::Read;
use std::path::Path;

use anyhow::{Context, Result, bail};
use containerd_shim_wasm::sandbox::Sandbox;
use containerd_shim_wasm::sandbox::context::{
    RuntimeContext, Source, WasmLayer,
};
use containerd_shim_wasm::shim::{Compiler, Shim, Version, version};
use lean_wasmtime_host::{ModuleSource, Options, k8s};

const WASM_MAGIC: [u8; 4] = *b"\0asm";
#[cfg(test)]
const ELF_MAGIC: [u8; 4] = *b"\x7fELF";

/// `containerd-shim-wasm` entrypoint for `io.containerd.lean.v1`.
#[derive(Debug, Default)]
pub struct LeanShim;

/// Per-container sandbox executing a `leptos-wasi-lean` core module on
/// [`lean_wasmtime_host`].
#[derive(Debug, Default)]
pub struct LeanSandbox;

/// Node-side AOT compiler caching precompiled `.cwasm` layers inside
/// containerd's content store (`runwasi.io/precompiled/lean/<cache_key>`).
#[derive(Debug, Default)]
pub struct LeanCompiler;

impl Shim for LeanShim {
    type Sandbox = LeanSandbox;

    fn name() -> &'static str {
        "lean"
    }

    fn version() -> Version {
        version!()
    }

    fn compiler() -> impl Future<Output = Option<impl Compiler>> + Send {
        std::future::ready(Some(LeanCompiler))
    }
}

impl Compiler for LeanCompiler {
    fn cache_key(&self) -> impl Hash {
        (
            "containerd-shim-lean",
            env!("CARGO_PKG_VERSION"),
            "wasmtime-50.0.0",
            std::env::consts::ARCH,
            std::env::consts::OS,
            "epoch-true-pooling-true",
        )
    }

    async fn compile(
        &self,
        layers: &[WasmLayer],
    ) -> Result<Vec<Option<Vec<u8>>>> {
        let layers = layers.to_vec();
        tokio::task::spawn_blocking(move || {
            let options = Options::default();
            let mut out = Vec::with_capacity(layers.len());
            for layer in &layers {
                if layer.precompiled || !layer.layer.starts_with(&WASM_MAGIC) {
                    out.push(None);
                    continue;
                }
                let artifact = lean_wasmtime_host::precompile_bytes(
                    &options,
                    &layer.layer,
                )?;
                out.push(Some(artifact));
            }
            Ok(out)
        })
        .await
        .context("precompile task panicked")?
    }
}

/// Builds host [`Options`] from OCI container `envs` and `args`, defaulting to
/// container-friendly values (`0.0.0.0:8080`, cgroup-aware `--threads auto`)
/// unless explicitly overridden via `LEAN_HOST_*` or CLI flags.
///
/// # Errors
///
/// Returns an error if any environment variable or CLI flag is invalid.
pub fn options_from_oci(envs: &[String], args: &[String]) -> Result<Options> {
    let mut base_envs = vec![
        "LEAN_HOST_ADDR=0.0.0.0:8080".to_owned(),
        "LEAN_HOST_THREADS=auto".to_owned(),
    ];
    base_envs.extend(envs.iter().cloned());

    // In OCI container specs, `args[0]` is typically the Wasm entrypoint path
    // (e.g. `/core.wasm`); pass only trailing flag arguments to the host parser
    // unless `args[0]` itself is a flag (such as `--static`).
    let flag_args: Vec<String> = match args.first() {
        Some(first) if first.starts_with('-') => args.to_vec(),
        Some(_) => args[1..].to_vec(),
        None => Vec::new(),
    };

    let options = Options::parse_from_env_and_args(&base_envs, flag_args)?;
    if !options.tenants.is_empty() {
        bail!(
            "--tenant / LEAN_HOST_TENANTS is not allowed inside containerd-shim-lean; containerd shims only execute validated container Wasm modules"
        );
    }
    Ok(options)
}

fn validate_wasm_file(path: &Path) -> Result<()> {
    if path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("cwasm"))
    {
        bail!(
            "refusing precompiled .cwasm file {} from container image rootfs; only trusted node-side AOT cache artifacts are allowed",
            path.display()
        );
    }
    let mut file = File::open(path)
        .with_context(|| format!("module not found at {}", path.display()))?;
    let mut magic = [0u8; 4];
    file.read_exact(&mut magic).with_context(|| {
        format!("failed to read header of {}", path.display())
    })?;
    if magic == WASM_MAGIC {
        return Ok(());
    }
    bail!(
        "{} is not a valid WebAssembly module (expected \\0asm header)",
        path.display()
    )
}

fn validate_precompiled_options(options: &Options) -> Result<()> {
    if !options.epoch || !options.epoch_paths.is_empty() {
        bail!(
            "precompiled OCI Wasm layers are compiled with epoch interruption enabled and cannot be combined with --no-epoch or --epoch-path"
        );
    }
    Ok(())
}

impl Sandbox for LeanSandbox {
    fn can_handle(
        &self,
        ctx: &impl RuntimeContext,
    ) -> impl Future<Output = Result<()>> + Send {
        let result = match ctx.entrypoint().source {
            Source::Oci(_) => Ok(()),
            Source::File(path) if path.as_os_str().is_empty() => Ok(()),
            Source::File(path) => validate_wasm_file(&path),
        };
        std::future::ready(result)
    }

    async fn run_wasi(&self, ctx: &impl RuntimeContext) -> Result<i32> {
        let options = options_from_oci(ctx.envs(), ctx.args())?;
        let source = if options.static_mode {
            None
        } else {
            match ctx.entrypoint().source {
                Source::Oci(_) => {
                    let bytes =
                        ctx.entrypoint().source.as_bytes()?.into_owned();
                    let precompiled =
                        ctx.entrypoint().source.is_precompiled()?;
                    if precompiled {
                        validate_precompiled_options(&options)?;
                    }
                    Some(ModuleSource::Bytes { bytes, precompiled })
                }
                Source::File(path) => {
                    let resolved = if let Some(explicit) = &options.module {
                        std::path::PathBuf::from(explicit)
                    } else if !path.as_os_str().is_empty() {
                        path
                    } else {
                        std::path::PathBuf::new()
                    };
                    if resolved.as_os_str().is_empty() {
                        None
                    } else {
                        validate_wasm_file(&resolved)?;
                        Some(ModuleSource::File(resolved))
                    }
                }
            }
        };

        let metrics = if options.admin_addr.is_some() {
            k8s::MetricsMode::Enabled
        } else {
            k8s::MetricsMode::Disabled
        };
        let state = k8s::RuntimeState::new(options.threads, metrics);

        tokio::task::spawn_blocking(move || {
            lean_wasmtime_host::run_with_source(
                options,
                source.as_ref(),
                &state,
            )
        })
        .await
        .context("lean host task panicked")??;

        Ok(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_from_oci_applies_container_defaults_and_overrides() {
        let envs = vec![
            "LEAN_HOST_ADMIN_ADDR=0.0.0.0:9090".to_owned(),
            "LEAN_HOST_ASSETS=/pkg=/site/pkg".to_owned(),
        ];
        let args = vec![
            "/core.wasm".to_owned(),
            "--threads".to_owned(),
            "2".to_owned(),
        ];
        let opts = options_from_oci(&envs, &args).expect("valid OCI options");
        assert_eq!(opts.addr.to_string(), "0.0.0.0:8080");
        assert_eq!(
            opts.admin_addr.map(|a| a.to_string()).as_deref(),
            Some("0.0.0.0:9090")
        );
        assert_eq!(opts.threads, 2);
        assert_eq!(opts.assets, vec!["/pkg=/site/pkg"]);
    }

    #[test]
    fn options_from_oci_allows_leading_flag_args() {
        let args = vec![
            "--static".to_owned(),
            "--threads".to_owned(),
            "1".to_owned(),
        ];
        let opts = options_from_oci(&[], &args).expect("valid static flags");
        assert!(opts.static_mode, "static mode should be enabled");
        assert_eq!(opts.threads, 1);
    }

    #[tokio::test]
    async fn compiler_precompiles_core_wasm_layers_and_skips_precompiled() {
        let minimal_wasm = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
        let compiler = LeanCompiler;
        let desc = containerd_shim_wasm::sandbox::context::WasmLayer {
            config: dummy_descriptor(),
            precompiled: false,
            layer: minimal_wasm,
        };
        let already = containerd_shim_wasm::sandbox::context::WasmLayer {
            config: dummy_descriptor(),
            precompiled: true,
            layer: b"\x7fELF".to_vec(),
        };
        let artifacts = compiler
            .compile(&[desc, already])
            .await
            .expect("compile layers");
        assert_eq!(artifacts.len(), 2);
        assert!(
            artifacts[0]
                .as_deref()
                .is_some_and(|b| b.starts_with(&ELF_MAGIC)),
            "raw core wasm layer should compile to ELF .cwasm"
        );
        assert!(
            artifacts[1].is_none(),
            "already-precompiled layer should be skipped"
        );
    }

    #[test]
    fn validate_wasm_file_accepts_wasm_and_rejects_cwasm_and_text() {
        let dir = tempfile::tempdir().expect("tempdir");
        let wasm_path = dir.path().join("app.wasm");
        let cwasm_path = dir.path().join("app.cwasm");
        let elf_as_wasm = dir.path().join("fake.wasm");
        let bad_path = dir.path().join("readme.txt");

        std::fs::write(
            &wasm_path,
            [0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00],
        )
        .expect("write wasm");
        std::fs::write(&cwasm_path, b"\x7fELF\x02\x01\x01\x00")
            .expect("write cwasm");
        std::fs::write(&elf_as_wasm, b"\x7fELF\x02\x01\x01\x00")
            .expect("write elf");
        std::fs::write(&bad_path, b"not wasm").expect("write txt");

        validate_wasm_file(&wasm_path).expect("wasm magic should pass");
        validate_wasm_file(&cwasm_path)
            .expect_err("untrusted .cwasm in image rootfs must be rejected");
        validate_wasm_file(&elf_as_wasm)
            .expect_err("ELF disguised as .wasm must be rejected");
        validate_wasm_file(&bad_path).expect_err("plain text must fail");
    }

    #[test]
    fn precompiled_oci_layer_rejects_conflicting_epoch_flags() {
        let default_opts =
            options_from_oci(&[], &["/core.wasm".to_owned()]).expect("default");
        validate_precompiled_options(&default_opts)
            .expect("default epoch=true should be compatible");

        let no_epoch = options_from_oci(
            &[],
            &["/core.wasm".to_owned(), "--no-epoch".to_owned()],
        )
        .expect("no-epoch");
        validate_precompiled_options(&no_epoch)
            .expect_err("--no-epoch must be rejected for precompiled layer");

        let epoch_path = options_from_oci(
            &[],
            &[
                "/core.wasm".to_owned(),
                "--epoch-path".to_owned(),
                "/api".to_owned(),
            ],
        )
        .expect("epoch-path");
        validate_precompiled_options(&epoch_path)
            .expect_err("--epoch-path must be rejected for precompiled layer");
    }

    #[test]
    fn options_from_oci_rejects_tenant_config() {
        let env_err = options_from_oci(
            &["LEAN_HOST_TENANTS=a.local=/evil.cwasm".to_owned()],
            &["/core.wasm".to_owned()],
        );
        assert!(
            env_err.is_err(),
            "OCI env LEAN_HOST_TENANTS must be rejected by shim"
        );

        let arg_err = options_from_oci(
            &[],
            &[
                "/core.wasm".to_owned(),
                "--tenant".to_owned(),
                "a.local=/evil.cwasm".to_owned(),
            ],
        );
        assert!(
            arg_err.is_err(),
            "OCI arg --tenant must be rejected by shim"
        );
    }

    fn dummy_descriptor() -> oci_spec::image::Descriptor {
        let digest =
            oci_spec::image::Digest::try_from(format!("sha256:{:064x}", 0_u64))
                .expect("valid sha256 digest");
        oci_spec::image::Descriptor::new(
            oci_spec::image::MediaType::Other("application/wasm".to_owned()),
            8,
            digest,
        )
    }
}
