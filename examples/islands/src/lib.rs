//! Islands on the lean adapter: server-rendered pages, a lazy island that
//! calls a server function, and the islands router for client navigation.

use leptos::{config::LeptosOptions, prelude::*};
use leptos_router::{
    components::{A, Route, Router, Routes},
    path,
};

#[server(prefix = "/api", endpoint = "add")]
pub async fn add(value: i32, by: i32) -> Result<i32, ServerFnError> {
    Ok(value + by)
}

/// Hydrated in the browser; its code is split into its own `.wasm` chunk
/// and fetched only when the page has this island.
#[island(lazy)]
pub fn Counter(start: i32) -> impl IntoView {
    let (count, set_count) = signal(start);
    let increment = move |_| {
        leptos::task::spawn_local(async move {
            if let Ok(value) = add(count.get_untracked(), 1).await {
                set_count.set(value);
            }
        });
    };
    view! {
        <button
            id="increment"
            on:click=increment
            class="w-full rounded-lg bg-zinc-950 px-6 py-3 text-sm font-semibold text-white transition hover:opacity-90 active:scale-[0.99] dark:bg-white dark:text-zinc-950 cursor-pointer"
        >
            "Count: " <span id="count" class="font-mono tabular-nums">{count}</span>
        </button>
    }
}

/// In the shared `<nav>`, so the islands router keeps its state across
/// client-side navigations.
#[island]
pub fn Toggle() -> impl IntoView {
    let (on, set_on) = signal(false);
    view! {
        <button
            id="toggle"
            on:click=move |_| set_on.update(|on| *on = !*on)
            class="rounded-md border border-zinc-950/20 bg-zinc-100 px-3 py-1 font-mono text-xs text-zinc-900 transition hover:border-zinc-950/40 dark:border-white/20 dark:bg-zinc-900 dark:text-zinc-100 dark:hover:border-white/40 cursor-pointer"
        >
            {move || if on.get() { "on" } else { "off" }}
        </button>
    }
}

pub fn options() -> LeptosOptions {
    LeptosOptions::builder().output_name("islands").build()
}

pub fn shell(options: LeptosOptions) -> impl IntoView {
    view! {
        <!DOCTYPE html>
        <html lang="en">
            <head>
                <meta charset="utf-8" />
                <title>"Lean islands"</title>
                <meta name="viewport" content="width=device-width, initial-scale=1" />
                <link rel="stylesheet" href="/pkg/islands.css" />
                <HydrationScripts options islands=true islands_router=true />
            </head>
            <body class="min-h-screen bg-white bg-construct-grid font-sans text-zinc-950 antialiased dark:bg-[#060607] dark:text-zinc-50">
                <Router>
                    // Not the last child: Leptos 0.8's page diff skips an
                    // island with `TreeWalker.nextSibling()`, which does not
                    // move when there is no sibling, and then overwrites
                    // the island's text.
                    <nav class="flex items-center justify-center gap-6 border-b border-zinc-950/10 bg-white/95 p-4 text-sm text-zinc-600 backdrop-blur dark:border-white/10 dark:bg-[#0D0D0F]/95 dark:text-zinc-400">
                        <Toggle />
                        " "
                        <A href="/" {..} class="transition hover:text-zinc-950 dark:hover:text-white">"Home"</A>
                        <A href="/about" {..} class="transition hover:text-zinc-950 dark:hover:text-white">"About"</A>
                    </nav>
                    <main class="mx-auto flex min-h-[calc(100vh-65px)] max-w-3xl items-center justify-center p-6">
                        <Routes fallback=|| "Not found">
                            <Route path=path!("") view=Home />
                            <Route path=path!("about") view=About />
                        </Routes>
                    </main>
                </Router>
            </body>
        </html>
    }
}

#[component]
fn Home() -> impl IntoView {
    view! {
        <section class="w-full max-w-md rounded-xl border border-zinc-950/20 bg-white p-8 text-center shadow-xl dark:border-white/20 dark:bg-[#0D0D0F] dark:shadow-2xl">
            <p class="mb-2 inline-flex items-center gap-2 font-mono text-[11px] font-semibold uppercase tracking-widest text-zinc-500 dark:text-zinc-400">
                <span class="h-1.5 w-1.5 rounded-full bg-emerald-600 dark:bg-emerald-400"></span>
                "Islands + lazy WASM"
            </p>
            <h1 class="text-2xl font-bold tracking-tight text-zinc-950 dark:text-white">"Islands on leptos_wasi"</h1>
            <p id="static" class="mb-7 mt-2 text-sm text-zinc-600 dark:text-zinc-400">"Rendered on the server; no JS needed."</p>
            <Counter start=1 />
        </section>
    }
}

#[component]
fn About() -> impl IntoView {
    view! {
        <section class="w-full max-w-md rounded-xl border border-zinc-950/20 bg-white p-8 text-center shadow-xl dark:border-white/20 dark:bg-[#0D0D0F] dark:shadow-2xl">
            <h1 class="text-2xl font-bold tracking-tight text-zinc-950 dark:text-white">"About"</h1>
            <p id="about" class="mt-3 text-sm text-zinc-600 dark:text-zinc-400">"No island on this page, so no island code is fetched."</p>
        </section>
    }
}

#[cfg(feature = "hydrate")]
#[wasm_bindgen::prelude::wasm_bindgen]
pub fn hydrate() {
    console_error_panic_hook::set_once();
    leptos::mount::hydrate_islands();
}

#[cfg(feature = "ssr")]
mod server {
    use super::*;
    use leptos_wasi_lean::{App, Assets, IncomingRequest, ResponseOutparam};
    use wasi::exports::wasi::http::incoming_handler::Guest;

    include!(concat!(env!("OUT_DIR"), "/pkg.rs"));

    const POLICY: &str = "default-src 'self'; \
        script-src 'self' 'nonce-{nonce}' 'wasm-unsafe-eval'; \
        style-src 'self' 'unsafe-inline'";

    fn app() -> App {
        let app = App::new()
            .server_fn::<Add>()
            .assets("/pkg", Assets::embedded(PKG).cache_control("no-cache"))
            .csp(POLICY);
        let manifest = PKG
            .iter()
            .find(|(name, _)| *name == "__wasm_split_manifest.json")
            .and_then(|(_, bytes)| std::str::from_utf8(bytes).ok());
        let app = match manifest {
            Some(manifest) => app.split_manifest("/pkg", manifest),
            None => app,
        };
        app.ssr(|| shell(options()))
    }

    thread_local! {
        static APP: App = app();
    }

    struct Islands;

    impl Guest for Islands {
        fn handle(request: IncomingRequest, response: ResponseOutparam) {
            APP.with(|app| app.handle(request, response));
        }
    }

    wasi::http::proxy::export!(Islands with_types_in wasi);
}
