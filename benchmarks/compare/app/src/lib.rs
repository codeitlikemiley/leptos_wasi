//! Shared Leptos starter & counter app (Construct Minimal theme, Light/Dark
//! mode, lazy counter island, runtime guides, `/about`, and JSON endpoints),
//! served by every runtime in `benchmarks/compare`.

use leptos::prelude::*;
use leptos_meta::*;
use leptos_router::{
    components::{A, Route, Router, Routes},
    path,
};
use serde::{Deserialize, Serialize};

pub fn options() -> LeptosOptions {
    LeptosOptions::builder()
        .output_name("counter")
        .site_root(option_env!("COMPARE_SITE_ROOT").unwrap_or("target/site"))
        .build()
}

pub fn shell(options: LeptosOptions) -> impl IntoView {
    view! {
        <!DOCTYPE html>
        <html lang="en">
            <head>
                <meta charset="utf-8" />
                <meta name="viewport" content="width=device-width, initial-scale=1" />
                <link rel="icon" href="data:," />
                <HydrationScripts options islands=true islands_router=true />
                <MetaTags />
            </head>
            <body class="min-h-screen bg-white text-zinc-950 dark:bg-[#060607] dark:text-zinc-50 antialiased selection:bg-emerald-500/20">
                <App />
            </body>
        </html>
    }
}

#[component]
pub fn App() -> impl IntoView {
    provide_meta_context();
    view! {
        <Stylesheet id="leptos" href="/pkg/counter.css" />
        <Meta name="description" content="Fastest full-stack Rust framework with Leptos on WebAssembly" />
        <Title text="leptos_wasi — Fastest full-stack Rust framework with Leptos" />
        <Router>
            <div class="min-h-screen bg-construct-grid flex flex-col">
                <header class="sticky top-0 z-20 h-16 border-b border-zinc-950/10 dark:border-white/10 bg-white/95 dark:bg-[#0D0D0F]/95 backdrop-blur">
                    <div class="max-w-6xl mx-auto h-full px-6 flex items-center justify-between gap-4">
                        <A href="/" {..} class="flex items-center gap-2.5 font-bold tracking-tight text-zinc-950 dark:text-white">
                            <span class="w-7 h-7 rounded-md bg-zinc-950 text-white dark:bg-white dark:text-zinc-950 grid place-items-center font-mono text-xs font-bold">
                                "lw"
                            </span>
                            <span>"leptos_wasi"</span>
                            <span class="font-mono text-[11px] font-medium px-2 py-0.5 rounded bg-zinc-100 text-zinc-600 border border-zinc-950/10 dark:bg-zinc-900 dark:text-zinc-400 dark:border-white/10">
                                "0.1.0"
                            </span>
                        </A>

                        // Not the last child: Leptos 0.8's islands-router page diff
                        // skips an island with `nextSibling()`.
                        <nav class="flex items-center gap-5 sm:gap-7 text-sm text-zinc-600 dark:text-zinc-400">
                            <A href="/" {..} class="hover:text-zinc-950 dark:hover:text-white transition-colors">"Home"</A>
                            <A href="/counter" {..} class="hover:text-zinc-950 dark:hover:text-white transition-colors">"Counter"</A>
                            <A href="/runtimes/custom-host" {..} class="hover:text-zinc-950 dark:hover:text-white transition-colors">"Runtimes"</A>
                            <A href="/about" {..} class="hover:text-zinc-950 dark:hover:text-white transition-colors">"About"</A>
                            <ThemeToggle />
                            <span class="sr-only">"Navigation end"</span>
                        </nav>
                    </div>
                </header>

                <main class="flex-1 flex flex-col">
                    <Routes fallback=|| view! {
                        <div class="flex-1 grid place-items-center p-8">
                            <div class="text-center space-y-3">
                                <p class="font-mono text-xs uppercase tracking-widest text-zinc-500">"404"</p>
                                <h1 class="text-2xl font-bold">"Page not found."</h1>
                                <A href="/" {..} class="inline-block text-sm underline text-zinc-600 dark:text-zinc-400">"Back to Home"</A>
                            </div>
                        </div>
                    }>
                        <Route path=path!("") view=HomePage />
                        <Route path=path!("counter") view=CounterPage />
                        <Route path=path!("runtimes") view=|| view! { <RuntimeGuidePage slug="custom-host" /> } />
                        <Route path=path!("runtimes/custom-host") view=|| view! { <RuntimeGuidePage slug="custom-host" /> } />
                        <Route path=path!("runtimes/containerd-shim") view=|| view! { <RuntimeGuidePage slug="containerd-shim" /> } />
                        <Route path=path!("runtimes/wasmtime") view=|| view! { <RuntimeGuidePage slug="wasmtime" /> } />
                        <Route path=path!("runtimes/spin-wasip3") view=|| view! { <RuntimeGuidePage slug="spin-wasip3" /> } />
                        <Route path=path!("runtimes/wasix") view=|| view! { <RuntimeGuidePage slug="wasix" /> } />
                        <Route path=path!("runtimes/cloudflare-workers") view=|| view! { <RuntimeGuidePage slug="cloudflare-workers" /> } />
                        <Route path=path!("about") view=About />
                    </Routes>
                </main>
            </div>
        </Router>
    }
}

#[island]
fn ThemeToggle() -> impl IntoView {
    let (is_dark, set_is_dark) = signal(true);

    #[cfg(feature = "hydrate")]
    Effect::new(move |_| {
        if let Some(el) = document().document_element() {
            let is_light =
                el.get_attribute("data-theme").as_deref() == Some("light");
            set_is_dark.set(!is_light);
        }
    });

    let toggle = move |_| {
        let next = !is_dark.get_untracked();
        set_is_dark.set(next);
        #[cfg(feature = "hydrate")]
        if let Some(el) = document().document_element() {
            if next {
                let _ = el.remove_attribute("data-theme");
            } else {
                let _ = el.set_attribute("data-theme", "light");
            }
        }
    };

    view! {
        <button
            type="button"
            data-testid="theme-toggle"
            on:click=toggle
            aria-label="Toggle color theme"
            class="inline-flex items-center gap-2 px-3 py-1.5 rounded-md border border-zinc-950/20 dark:border-white/20 bg-zinc-100 dark:bg-zinc-900 font-mono text-[11px] font-medium text-zinc-900 dark:text-zinc-100 hover:border-zinc-950/40 dark:hover:border-white/40 transition-colors cursor-pointer"
        >
            <span class="w-1.5 h-1.5 rounded-full bg-emerald-600 dark:bg-emerald-400"></span>
            <span>{move || if is_dark.get() { "LIGHT" } else { "DARK" }}</span>
        </button>
    }
}

#[component]
fn HomePage() -> impl IntoView {
    view! {
        <div class="max-w-6xl w-full mx-auto px-6 py-10 sm:py-12 flex flex-col gap-8">
            <section class="grid grid-cols-1 lg:grid-cols-[1.22fr_0.86fr] gap-10 items-center">
                <div class="space-y-5">
                    <div class="inline-flex items-center gap-2 px-3 py-1.5 rounded border border-zinc-950/10 dark:border-white/10 bg-zinc-100 dark:bg-zinc-900 font-mono text-[11px] font-semibold uppercase tracking-widest text-zinc-600 dark:text-zinc-400">
                        <span class="w-1.5 h-1.5 rounded-full bg-emerald-600 dark:bg-emerald-400"></span>
                        "WebAssembly SSR · Multi-Runtime"
                    </div>

                    <h1 class="text-4xl sm:text-5xl font-extrabold tracking-tight leading-[1.05] text-zinc-950 dark:text-white">
                        "Fastest full-stack Rust framework with Leptos."
                    </h1>

                    <p class="text-base sm:text-lg leading-relaxed text-zinc-600 dark:text-zinc-400 max-w-xl">
                        "Run at native speed or faster, with competitive runtime throughput across Kubernetes AOT, Wasmtime, Spin WASIp3, WASIX, and Cloudflare Workers."
                    </p>

                    <div class="flex flex-wrap items-center gap-3 pt-1">
                        <A
                            href="/counter"
                            {..}
                            class="inline-flex items-center gap-2 px-5 py-3 rounded-lg bg-zinc-950 text-white dark:bg-white dark:text-zinc-950 text-sm font-semibold hover:opacity-90 transition-opacity"
                        >
                            "Open Counter Demo →"
                        </A>
                        <A
                            href="/runtimes/custom-host"
                            {..}
                            class="inline-flex items-center gap-2 px-5 py-3 rounded-lg border border-zinc-950/20 dark:border-white/20 bg-white dark:bg-[#0D0D0F] text-sm font-semibold text-zinc-900 dark:text-zinc-100 hover:border-zinc-950/40 dark:hover:border-white/40 transition-colors"
                        >
                            "Explore Runtimes"
                        </A>
                    </div>

                    <div class="max-w-lg rounded-lg border border-zinc-950/10 dark:border-white/10 bg-zinc-100 dark:bg-zinc-900/90 px-4 py-3 font-mono text-xs sm:text-sm flex items-center justify-between gap-3">
                        <div class="truncate">
                            <span class="text-emerald-600 dark:text-emerald-400 font-bold mr-2.5">"$"</span>
                            <span>"./scripts/run-counter-demo.sh"</span>
                        </div>
                        <span class="text-[10px] font-semibold tracking-wider text-zinc-500 border border-zinc-950/10 dark:border-white/10 px-2 py-0.5 rounded">
                            "QUICKSTART"
                        </span>
                    </div>
                </div>

                <section class="rounded-xl border border-zinc-950/20 dark:border-white/20 bg-white dark:bg-[#0D0D0F] p-7 shadow-xl dark:shadow-2xl">
                    <div class="flex items-center justify-between gap-3 mb-5">
                        <div class="flex items-center gap-3">
                            <div class="w-8 h-8 rounded-md bg-zinc-950 text-white dark:bg-white dark:text-zinc-950 grid place-items-center font-mono text-sm font-bold">
                                "C"
                            </div>
                            <div>
                                <h2 class="text-base font-bold tracking-tight">"Counter App"</h2>
                                <p class="text-xs text-zinc-500 dark:text-zinc-400">"Leptos #[island(lazy)] + server fn"</p>
                            </div>
                        </div>
                        <span class="font-mono text-[11px] font-semibold px-2.5 py-1 rounded bg-emerald-500/10 text-emerald-700 dark:text-emerald-400">
                            "HTTP/3 · AOT"
                        </span>
                    </div>

                    <CounterIsland />

                    <div class="mt-5 pt-3.5 border-t border-zinc-950/10 dark:border-white/10 flex items-center justify-between font-mono text-[11px] text-zinc-500 dark:text-zinc-400">
                        <span>"Zero-JS shell · lazy island"</span>
                        <A href="/runtimes/custom-host" {..} class="hover:text-zinc-950 dark:hover:text-white transition-colors">
                            "lean-wasmtime-host ↗"
                        </A>
                    </div>
                </section>
            </section>

            <section class="grid grid-cols-2 lg:grid-cols-4 border border-zinc-950/10 dark:border-white/10 rounded-xl overflow-hidden bg-white dark:bg-[#0D0D0F] divide-y lg:divide-y-0 lg:divide-x divide-zinc-950/10 dark:divide-white/10">
                <div class="p-5">
                    <div class="font-mono text-2xl font-bold tracking-tight">"62,371/s"</div>
                    <div class="text-xs font-semibold mt-1">"SSR Counter Page"</div>
                    <div class="text-xs text-zinc-500 dark:text-zinc-400 mt-0.5">"1.90× Axum · 1.96× ntex"</div>
                </div>
                <div class="p-5">
                    <div class="font-mono text-2xl font-bold tracking-tight">"2.9 ms"</div>
                    <div class="text-xs font-semibold mt-1">"AOT Cold Start"</div>
                    <div class="text-xs text-zinc-500 dark:text-zinc-400 mt-0.5">"4.5 ms first HTTP 200 on K8s"</div>
                </div>
                <div class="p-5">
                    <div class="font-mono text-2xl font-bold tracking-tight">"3.52 MB"</div>
                    <div class="text-xs font-semibold mt-1">"Wasm OCI Image"</div>
                    <div class="text-xs text-zinc-500 dark:text-zinc-400 mt-0.5">"FROM scratch via containerd shim"</div>
                </div>
                <div class="p-5">
                    <div class="font-mono text-2xl font-bold tracking-tight">"−32% TTFB"</div>
                    <div class="text-xs font-semibold mt-1">"Native HTTP/3 QUIC"</div>
                    <div class="text-xs text-zinc-500 dark:text-zinc-400 mt-0.5">"Up to 1.66× over H2 under loss"</div>
                </div>
            </section>

            <section class="rounded-xl border border-zinc-950/10 dark:border-white/10 bg-white dark:bg-[#0D0D0F] px-5 py-3.5 flex flex-col sm:flex-row sm:items-center justify-between gap-3">
                <span class="font-mono text-[11px] uppercase tracking-widest text-zinc-500 dark:text-zinc-400 shrink-0">
                    "Runtimes"
                </span>
                <div class="flex flex-wrap gap-2">
                    {RUNTIMES.iter().map(|rt| {
                        let href = rt.href;
                        let short = rt.short_name;
                        let primary = rt.slug == "custom-host";
                        let cls = if primary {
                            "font-mono text-xs px-3 py-1.5 rounded-md bg-zinc-100 dark:bg-zinc-900 border border-zinc-950/25 dark:border-white/25 font-semibold text-zinc-950 dark:text-white hover:border-zinc-950 dark:hover:border-white transition-colors"
                        } else {
                            "font-mono text-xs px-3 py-1.5 rounded-md bg-zinc-50 dark:bg-zinc-900/70 border border-zinc-950/10 dark:border-white/10 text-zinc-700 dark:text-zinc-300 hover:border-zinc-950/30 dark:hover:border-white/30 transition-colors"
                        };
                        view! {
                            <A href=href attr:class=cls>{short}</A>
                        }
                    }).collect_view()}
                </div>
            </section>
        </div>
    }
}

#[component]
fn CounterPage() -> impl IntoView {
    view! {
        <div class="flex-1 flex items-center justify-center p-6">
            <section class="w-full max-w-md rounded-xl border border-zinc-950/20 dark:border-white/20 bg-white dark:bg-[#0D0D0F] p-8 sm:p-9 shadow-xl dark:shadow-2xl">
                <header class="text-center space-y-2 mb-6">
                    <div class="inline-flex items-center justify-center gap-3">
                        <div class="w-8 h-8 rounded-md bg-zinc-950 text-white dark:bg-white dark:text-zinc-950 grid place-items-center font-mono text-sm font-bold">
                            "C"
                        </div>
                        <h1 class="text-2xl font-bold tracking-tight">"counter"</h1>
                    </div>
                    <p class="text-xs text-zinc-500 dark:text-zinc-400">
                        "Powered by leptos_wasi · Leptos + WebAssembly"
                    </p>
                </header>

                <CounterIsland />

                <footer class="pt-5 mt-6 border-t border-zinc-950/10 dark:border-white/10 flex flex-col items-center gap-2">
                    <A
                        href="/runtimes/custom-host"
                        {..}
                        class="inline-flex items-center gap-2 px-3 py-1 rounded-md bg-zinc-100 dark:bg-zinc-900 border border-zinc-950/10 dark:border-white/10 font-mono text-[11px] text-zinc-600 dark:text-zinc-400 hover:text-zinc-950 dark:hover:text-white transition-colors"
                    >
                        "Runtime: lean-wasmtime-host · AOT .cwasm ↗"
                    </A>
                </footer>
            </section>
        </div>
    }
}

#[island(lazy)]
fn CounterIsland() -> impl IntoView {
    let load_action = ServerAction::<GetCount>::new();
    let increment_action = ServerAction::<IncrementCount>::new();
    let (count, set_count) = signal(0_u32);
    let (load_finished, set_load_finished) = signal(false);
    let (operation_id, set_operation_id) = signal(None::<String>);
    let load_value = load_action.value();
    let action_value = increment_action.value();

    Effect::new(move |_| {
        load_action.dispatch(GetCount {});
    });

    Effect::new(move |_| {
        load_value.with(|result| {
            if let Some(Ok(stored_count)) = result {
                set_count.set(*stored_count);
            }
            if result.is_some() {
                set_load_finished.set(true);
            }
        });
    });

    Effect::new(move |_| {
        action_value.with(|result| {
            if let Some(Ok(next_count)) = result {
                set_count.set(*next_count);
                set_operation_id.set(None);
            }
        });
    });

    let increment = move |_| {
        let operation_id = operation_id
            .get_untracked()
            .unwrap_or_else(new_operation_id);
        set_operation_id.set(Some(operation_id.clone()));
        increment_action.dispatch(IncrementCount {
            current: count.get_untracked(),
            operation_id,
        });
    };

    let decrement = move |_| {
        set_count.update(|n| *n = n.saturating_sub(1));
    };

    let reset = move |_| {
        set_count.set(0);
    };

    let action_failed = move || {
        load_action
            .value()
            .with(|result| matches!(result, Some(Err(_))))
            || increment_action
                .value()
                .with(|result| matches!(result, Some(Err(_))))
    };

    let pending =
        move || load_action.pending().get() || increment_action.pending().get();

    view! {
        <div class="text-center space-y-5">
            <div class="relative">
                <div class="rounded-lg bg-zinc-100 dark:bg-zinc-900 p-7 border border-zinc-950/10 dark:border-white/10">
                    <div class="font-mono text-6xl font-bold tracking-tight text-zinc-950 dark:text-white tabular-nums">
                        {move || count.get()}
                    </div>
                    <div class="font-mono text-[11px] text-zinc-500 dark:text-zinc-400 mt-2.5 uppercase tracking-[0.16em]">
                        "COUNT VALUE"
                    </div>
                </div>

                <Show when=pending>
                    <div class="absolute inset-0 flex items-center justify-center bg-white/60 dark:bg-zinc-950/60 rounded-lg">
                        <div class="animate-spin rounded-full h-7 w-7 border-2 border-transparent border-t-emerald-600 dark:border-t-emerald-400"></div>
                    </div>
                </Show>
            </div>

            <div class="grid grid-cols-[1fr_auto_auto] gap-2.5">
                <button
                    type="button"
                    on:click=increment
                    disabled=pending
                    class="rounded-lg bg-zinc-950 text-white dark:bg-white dark:text-zinc-950 px-5 py-3 text-sm font-semibold transition-all duration-150 hover:opacity-90 active:scale-[0.99] disabled:opacity-50 disabled:cursor-not-allowed cursor-pointer"
                >
                    {move || if increment_action.pending().get() {
                        "Updating..."
                    } else {
                        "Increment Counter"
                    }}
                </button>
                <button
                    type="button"
                    on:click=decrement
                    disabled=pending
                    aria-label="Decrement counter"
                    class="rounded-lg border border-zinc-950/15 dark:border-white/15 bg-zinc-100 dark:bg-zinc-900 px-3.5 font-mono text-xs font-semibold text-zinc-800 dark:text-zinc-200 hover:border-zinc-950/35 dark:hover:border-white/35 transition-colors disabled:opacity-50 cursor-pointer"
                >
                    "−1"
                </button>
                <button
                    type="button"
                    on:click=reset
                    disabled=pending
                    aria-label="Reset counter"
                    class="rounded-lg border border-zinc-950/15 dark:border-white/15 bg-zinc-100 dark:bg-zinc-900 px-3.5 font-mono text-xs font-semibold text-zinc-800 dark:text-zinc-200 hover:border-zinc-950/35 dark:hover:border-white/35 transition-colors disabled:opacity-50 cursor-pointer"
                >
                    "↺"
                </button>
            </div>

            <div class="flex items-center justify-center gap-2 font-mono text-[11px]">
                <div class={move || {
                    if pending() {
                        "w-2 h-2 rounded-full bg-emerald-500 animate-pulse"
                    } else if action_failed() {
                        "w-2 h-2 rounded-full bg-red-500"
                    } else {
                        "w-2 h-2 rounded-full bg-emerald-600 dark:bg-emerald-400"
                    }
                }}>
                </div>
                <span
                    data-testid="counter-status"
                    class="text-zinc-600 dark:text-zinc-400 uppercase tracking-wider font-semibold"
                >
                    {move || {
                        if !load_finished.get() || load_action.pending().get() {
                            "Loading saved count"
                        } else if increment_action.pending().get() {
                            "Saving"
                        } else if action_failed() {
                            "Update failed"
                        } else {
                            "Ready"
                        }
                    }}
                </span>
            </div>
        </div>
    }
}

struct RuntimeSpec {
    slug: &'static str,
    href: &'static str,
    short_name: &'static str,
    title: &'static str,
    summary: &'static str,
    feature: &'static str,
    throughput: &'static str,
    cold_start: &'static str,
    transport: &'static str,
    cargo_snippet: &'static str,
    build_snippet: &'static str,
    run_snippet: &'static str,
    notes: &'static str,
}

const RUNTIMES: &[RuntimeSpec] = &[
    RuntimeSpec {
        slug: "custom-host",
        href: "/runtimes/custom-host",
        short_name: "Custom Host (K8s AOT)",
        title: "Custom Wasmtime Host (K8s AOT)",
        summary: "Zero-overhead shared memory mailbox, AOT .cwasm precompilation, direct TLS/H2/HTTP/3, SNI hot-reload, and Prometheus metrics.",
        feature: "wasi (default)",
        throughput: "62,371 req/s (4 CPU)",
        cold_start: "2.9 ms /readyz",
        transport: "HTTP/1.1, HTTPS H2, HTTP/3",
        cargo_snippet: "[dependencies]\nleptos = { version = \"=0.8.22\", features = [\"ssr\"] }\nleptos-wasi-lean = { git = \"https://github.com/codeitlikemiley/leptos_wasi\", branch = \"main\" }\nwasi = \"=0.14.7\"",
        build_snippet: "cargo build --release --target wasm32-wasip2\nwasm-tools component unbundle target/wasm32-wasip2/release/my_app.wasm \\\n  --module-dir core -o core/shell.wasm",
        run_snippet: "lean-wasmtime-host --precompile core/app.cwasm core/unbundled-module0.wasm\nlean-wasmtime-host --addr 0.0.0.0:8443 --admin-addr 127.0.0.1:9090 \\\n  --tls-cert tls.crt --tls-key tls.key --http3 core/app.cwasm",
        notes: "Includes distroless Dockerfile, Deployment, TCP+UDP Service, PDB, HPA, and KEDA manifests in deploy/k8s/.",
    },
    RuntimeSpec {
        slug: "containerd-shim",
        href: "/runtimes/containerd-shim",
        short_name: "containerd Shim",
        title: "Kubernetes RuntimeClass: lean (containerd Shim)",
        summary: "Run a 3.52 MB FROM scratch Wasm OCI image directly inside containerd with containerd-shim-lean-v1.",
        feature: "wasi (default)",
        throughput: "58,750 req/s (4 CPU)",
        cold_start: "< 5 ms AOT",
        transport: "HTTP/1.1, HTTPS H2, HTTP/3",
        cargo_snippet: "# Same crate as Custom Host (default `wasi` feature)\n# Build the slim Wasm OCI image with deploy/k8s/shim/Dockerfile.wasm",
        build_snippet: "docker build -f deploy/k8s/shim/Dockerfile.wasm -t leptos-app:wasm .\n# Image size: 820.9 KiB compressed / 3.52 MB uncompressed",
        run_snippet: "kubectl apply -f deploy/k8s/shim/runtimeclass.yaml\nkubectl apply -f deploy/k8s/shim/deployment.yaml",
        notes: "Uses runtimeClassName: lean on pods; rejects --tenant to guarantee strict single-OCI-module isolation.",
    },
    RuntimeSpec {
        slug: "wasmtime",
        href: "/runtimes/wasmtime",
        short_name: "Wasmtime (P2)",
        title: "Standard wasi:http Preview 2 (wasmtime serve)",
        summary: "Portable WASI Preview 2 component that runs unmodified on stock wasmtime serve and any standard wasi:http host.",
        feature: "wasi (default)",
        throughput: "35,620 req/s (4 CPU)",
        cold_start: "Standard P2",
        transport: "wasi:http/incoming-handler@0.2",
        cargo_snippet: "[dependencies]\nleptos = { version = \"=0.8.22\", features = [\"ssr\"] }\nleptos-wasi-lean = { git = \"https://github.com/codeitlikemiley/leptos_wasi\", branch = \"main\" }\nwasi = \"=0.14.7\"",
        build_snippet: "cargo build --release --target wasm32-wasip2",
        run_snippet: "wasmtime serve -S cli --addr 127.0.0.1:8080 \\\n  target/wasm32-wasip2/release/my_app.wasm",
        notes: "Uses only 9 host calls per request; beats original leptos_wasi across all 7 endpoints on stock wasmtime serve.",
    },
    RuntimeSpec {
        slug: "spin-wasip3",
        href: "/runtimes/spin-wasip3",
        short_name: "Spin 4.x (WASIp3)",
        title: "Spin 4.x / SpinKube (WASI Preview 3)",
        summary: "Native async WASI Preview 3 component targeting wasi:http/handler@0.3.2 (4.9×–20.2× faster than WASIp2 on Spin 4.3).",
        feature: "wasip3",
        throughput: "4,933–8,002 req/s (1 CPU)",
        cold_start: "Spin 4.x P3",
        transport: "wasi:http/handler@0.3.2",
        cargo_snippet: "[dependencies]\nleptos-wasi-lean = {\n  git = \"https://github.com/codeitlikemiley/leptos_wasi\",\n  branch = \"main\", default-features = false, features = [\"wasip3\"]\n}",
        build_snippet: "cargo build --release --target wasm32-wasip2",
        run_snippet: "spin up --listen 127.0.0.1:3000",
        notes: "See benchmarks/compare/spin-p3 for a complete spin.toml and Spin 4.x / SpinKube setup.",
    },
    RuntimeSpec {
        slug: "wasix",
        href: "/runtimes/wasix",
        short_name: "WASIX / Wasmer",
        title: "WASIX / Wasmer Edge (Direct POSIX TCP)",
        summary: "Single-process WASIX HTTP/1.1 server with per-thread sharded talc allocator and reusable worker pool.",
        feature: "wasix",
        throughput: "28.6k–113.1k req/s (4 CPU)",
        cold_start: "Wasmer --llvm",
        transport: "Direct POSIX TCP HTTP/1.1",
        cargo_snippet: "[dependencies]\nleptos-wasi-lean = {\n  git = \"https://github.com/codeitlikemiley/leptos_wasi\",\n  branch = \"main\", default-features = false, features = [\"wasix\"]\n}",
        build_snippet: "cargo wasix build --release",
        run_snippet: "wasmer run --llvm --net target/wasm32-wasmer-wasi/release/my_app.wasm",
        notes: "Outperforms native Axum and ntex on /about, islands-router nav, and static assets on 4 CPUs.",
    },
    RuntimeSpec {
        slug: "cloudflare-workers",
        href: "/runtimes/cloudflare-workers",
        short_name: "Cloudflare Workers",
        title: "Cloudflare Workers (Direct Web API)",
        summary: "Zero-overhead direct Web Fetch API fast path on wasm32-unknown-unknown with precompressed asset negotiation and Durable Objects.",
        feature: "workers",
        throughput: "6,172–13,609 req/s (1 CPU)",
        cold_start: "Edge isolate",
        transport: "Web Fetch API + ReadableStream",
        cargo_snippet: "[dependencies]\nleptos-wasi-lean = {\n  git = \"https://github.com/codeitlikemiley/leptos_wasi\",\n  branch = \"main\", default-features = false, features = [\"workers\"]\n}",
        build_snippet: "worker-build --release",
        run_snippet: "npx wrangler dev\n# Deploy to edge:\nnpx wrangler deploy",
        notes: "See examples/cf-counter for a complete Cloudflare Workers app with wrangler.toml and static assets.",
    },
];

#[component]
fn RuntimeGuidePage(slug: &'static str) -> impl IntoView {
    let spec = RUNTIMES
        .iter()
        .find(|rt| rt.slug == slug)
        .unwrap_or(&RUNTIMES[0]);

    view! {
        <div class="max-w-6xl w-full mx-auto px-6 py-8 sm:py-10 flex flex-col gap-6">
            <div class="flex flex-col sm:flex-row sm:items-end justify-between gap-4">
                <div class="space-y-2">
                    <div class="inline-flex items-center gap-2 px-3 py-1 rounded border border-zinc-950/10 dark:border-white/10 bg-zinc-100 dark:bg-zinc-900 font-mono text-[11px] font-semibold uppercase tracking-widest text-zinc-600 dark:text-zinc-400">
                        <span class="w-1.5 h-1.5 rounded-full bg-emerald-600 dark:bg-emerald-400"></span>
                        {format!("Runtime Guide · {}", spec.href)}
                    </div>
                    <h1 class="text-3xl sm:text-4xl font-extrabold tracking-tight text-zinc-950 dark:text-white">
                        {spec.title}
                    </h1>
                    <p class="text-sm sm:text-base text-zinc-600 dark:text-zinc-400 max-w-2xl">
                        {spec.summary}
                    </p>
                </div>
                <A
                    href="/counter"
                    {..}
                    class="inline-flex items-center justify-center px-4 py-2.5 rounded-lg bg-zinc-950 text-white dark:bg-white dark:text-zinc-950 text-sm font-semibold hover:opacity-90 transition-opacity shrink-0"
                >
                    "Open Live Counter →"
                </A>
            </div>

            <div class="flex flex-wrap gap-2">
                {RUNTIMES.iter().map(|rt| {
                    let active = rt.slug == spec.slug;
                    let cls = if active {
                        "font-mono text-xs px-3.5 py-2 rounded-md bg-zinc-950 text-white dark:bg-white dark:text-zinc-950 font-semibold"
                    } else {
                        "font-mono text-xs px-3.5 py-2 rounded-md bg-white dark:bg-[#0D0D0F] border border-zinc-950/10 dark:border-white/10 text-zinc-600 dark:text-zinc-400 hover:border-zinc-950/30 dark:hover:border-white/30 transition-colors"
                    };
                    view! {
                        <A href=rt.href attr:class=cls>{rt.short_name}</A>
                    }
                }).collect_view()}
            </div>

            <div class="grid grid-cols-1 lg:grid-cols-[1.3fr_0.75fr] gap-6 items-start">
                <section class="min-w-0 rounded-xl border border-zinc-950/15 dark:border-white/15 bg-white dark:bg-[#0D0D0F] p-6 space-y-5">
                    <div class="space-y-2">
                        <div class="font-mono text-[11px] font-semibold uppercase tracking-widest text-zinc-500 dark:text-zinc-400">
                            "1. Cargo.toml"
                        </div>
                        <pre class="rounded-lg border border-zinc-950/10 dark:border-white/10 bg-zinc-100 dark:bg-zinc-900 p-4 font-mono text-xs leading-relaxed overflow-x-auto text-zinc-900 dark:text-zinc-100">
                            <code>{spec.cargo_snippet}</code>
                        </pre>
                    </div>

                    <div class="space-y-2">
                        <div class="font-mono text-[11px] font-semibold uppercase tracking-widest text-zinc-500 dark:text-zinc-400">
                            "2. Build"
                        </div>
                        <pre class="rounded-lg border border-zinc-950/10 dark:border-white/10 bg-zinc-100 dark:bg-zinc-900 p-4 font-mono text-xs leading-relaxed overflow-x-auto text-zinc-900 dark:text-zinc-100">
                            <code>{spec.build_snippet}</code>
                        </pre>
                    </div>

                    <div class="space-y-2">
                        <div class="font-mono text-[11px] font-semibold uppercase tracking-widest text-zinc-500 dark:text-zinc-400">
                            "3. Run / Deploy"
                        </div>
                        <pre class="rounded-lg border border-zinc-950/10 dark:border-white/10 bg-zinc-100 dark:bg-zinc-900 p-4 font-mono text-xs leading-relaxed overflow-x-auto text-zinc-900 dark:text-zinc-100">
                            <code>{spec.run_snippet}</code>
                        </pre>
                    </div>
                </section>

                <aside class="rounded-xl border border-zinc-950/15 dark:border-white/15 bg-white dark:bg-[#0D0D0F] p-6 space-y-5">
                    <div class="space-y-3">
                        <div class="font-mono text-[11px] font-semibold uppercase tracking-widest text-zinc-500 dark:text-zinc-400">
                            "Target Profile"
                        </div>
                        <dl class="divide-y divide-zinc-950/10 dark:divide-white/10 text-xs">
                            <div class="py-2.5 flex items-center justify-between gap-3">
                                <dt class="text-zinc-500 dark:text-zinc-400">"Cargo Feature"</dt>
                                <dd class="font-mono font-semibold text-emerald-700 dark:text-emerald-400">{spec.feature}</dd>
                            </div>
                            <div class="py-2.5 flex items-center justify-between gap-3">
                                <dt class="text-zinc-500 dark:text-zinc-400">"SSR Throughput"</dt>
                                <dd class="font-mono font-semibold">{spec.throughput}</dd>
                            </div>
                            <div class="py-2.5 flex items-center justify-between gap-3">
                                <dt class="text-zinc-500 dark:text-zinc-400">"Cold Start"</dt>
                                <dd class="font-mono font-semibold">{spec.cold_start}</dd>
                            </div>
                            <div class="py-2.5 flex items-center justify-between gap-3">
                                <dt class="text-zinc-500 dark:text-zinc-400">"Transport"</dt>
                                <dd class="font-mono font-semibold text-right">{spec.transport}</dd>
                            </div>
                        </dl>
                    </div>

                    <div class="pt-4 border-t border-zinc-950/10 dark:border-white/10 space-y-1.5">
                        <div class="font-mono text-[11px] font-semibold uppercase tracking-widest text-zinc-500 dark:text-zinc-400">
                            "Notes"
                        </div>
                        <p class="text-xs leading-relaxed text-zinc-600 dark:text-zinc-400">
                            {spec.notes}
                        </p>
                    </div>
                </aside>
            </div>
        </div>
    }
}

#[component]
fn About() -> impl IntoView {
    view! {
        <div class="flex-1 flex items-center justify-center p-6">
            <section class="rounded-xl border border-zinc-950/20 dark:border-white/20 bg-white dark:bg-[#0D0D0F] p-8 max-w-md w-full space-y-4 shadow-xl dark:shadow-2xl">
                <div class="inline-flex items-center gap-2 font-mono text-[11px] uppercase tracking-widest text-zinc-500 dark:text-zinc-400">
                    <span class="w-1.5 h-1.5 rounded-full bg-emerald-600 dark:bg-emerald-400"></span>
                    "Islands Router · Zero-JS Route"
                </div>
                <h1 id="about" class="text-3xl font-bold tracking-tight">"About"</h1>
                <p class="text-sm leading-relaxed text-zinc-600 dark:text-zinc-400">
                    "No counter island on this page, so the lazy counter WASM chunk is never fetched. Client navigation between Home, Counter, Runtimes, and About uses Leptos's islands router."
                </p>
                <div class="pt-2 flex gap-3">
                    <A href="/" {..} class="text-xs font-mono underline text-zinc-700 dark:text-zinc-300">"← Home"</A>
                    <A href="/counter" {..} class="text-xs font-mono underline text-zinc-700 dark:text-zinc-300">"Counter →"</A>
                </div>
            </section>
        </div>
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Message {
    pub message: String,
}

#[cfg_attr(
    not(feature = "ntex"),
    server(prefix = "/api", endpoint = "get_count")
)]
#[cfg_attr(
    feature = "ntex",
    server(prefix = "/api", endpoint = "get_count", server = leptos_ntex_unofficial::NtexServerFnBackend)
)]
pub async fn get_count() -> Result<u32, ServerFnError<String>> {
    Ok(0)
}

#[cfg_attr(
    not(feature = "ntex"),
    server(prefix = "/api", endpoint = "increment_count")
)]
#[cfg_attr(
    feature = "ntex",
    server(prefix = "/api", endpoint = "increment_count", server = leptos_ntex_unofficial::NtexServerFnBackend)
)]
pub async fn increment_count(
    current: u32,
    operation_id: String,
) -> Result<u32, ServerFnError<String>> {
    let _ = operation_id;
    current.checked_add(1).ok_or_else(|| {
        ServerFnError::ServerError("counter reached its maximum value".into())
    })
}

/// `GET /api/hello`: a JSON server function with no input.
#[cfg_attr(
    not(feature = "ntex"),
    server(input = server_fn::codec::GetUrl, prefix = "/api", endpoint = "hello")
)]
#[cfg_attr(
    feature = "ntex",
    server(input = server_fn::codec::GetUrl, prefix = "/api", endpoint = "hello", server = leptos_ntex_unofficial::NtexServerFnBackend)
)]
pub async fn hello() -> Result<Message, ServerFnError<String>> {
    Ok(Message {
        message: "Hello, World!".into(),
    })
}

fn new_operation_id() -> String {
    #[cfg(feature = "hydrate")]
    {
        return uuid::Uuid::new_v4().simple().to_string();
    }
    #[cfg(not(feature = "hydrate"))]
    {
        String::new()
    }
}

#[cfg(feature = "hydrate")]
#[wasm_bindgen::prelude::wasm_bindgen]
pub fn hydrate() {
    console_error_panic_hook::set_once();
    leptos::mount::hydrate_islands();
}
