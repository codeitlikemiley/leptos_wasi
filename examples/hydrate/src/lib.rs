//! Full hydration on the lean adapter with the vendored `leptos_router`:
//! nested routes with params, a query string, relative links and client-side
//! navigation, checked in the browser against the server-rendered HTML.

use leptos::{config::LeptosOptions, prelude::*};
use leptos_router::{
    components::{A, Outlet, ParentRoute, Route, Router, Routes},
    hooks::{use_params_map, use_query_map},
    path,
};

#[server(prefix = "/api", endpoint = "add")]
pub async fn add(value: i32, by: i32) -> Result<i32, ServerFnError> {
    Ok(value + by)
}

pub fn options() -> LeptosOptions {
    LeptosOptions::builder().output_name("hydrate").build()
}

pub fn shell(options: LeptosOptions) -> impl IntoView {
    view! {
        <!DOCTYPE html>
        <html lang="en">
            <head>
                <meta charset="utf-8" />
                <title>"Lean hydrate"</title>
                <meta name="viewport" content="width=device-width, initial-scale=1" />
                <link rel="stylesheet" href="/pkg/hydrate.css" />
                <HydrationScripts options />
            </head>
            <body class="min-h-screen bg-white bg-construct-grid font-sans text-zinc-950 antialiased dark:bg-[#060607] dark:text-zinc-50">
                <App />
            </body>
        </html>
    }
}

#[component]
pub fn App() -> impl IntoView {
    view! {
        <Router>
            <nav class="flex items-center justify-center gap-6 border-b border-zinc-950/10 bg-white/95 p-4 text-sm text-zinc-600 backdrop-blur dark:border-white/10 dark:bg-[#0D0D0F]/95 dark:text-zinc-400">
                <A href="/" {..} class="transition hover:text-zinc-950 dark:hover:text-white">"Home"</A>
                <A href="/teams/red/members/7?tab=info" {..} class="transition hover:text-zinc-950 dark:hover:text-white">"Red 7"</A>
                <A href="/teams/blue/members/3?tab=stats" {..} class="transition hover:text-zinc-950 dark:hover:text-white">"Blue 3"</A>
            </nav>
            <main class="mx-auto flex min-h-[calc(100vh-65px)] max-w-3xl items-center justify-center p-6">
                <Routes fallback=|| view! { <p id="missing">"Not found"</p> }>
                    <Route path=path!("") view=Home />
                    <ParentRoute path=path!("teams/:team") view=Team>
                        <Route path=path!("members/:id") view=Member />
                        <Route path=path!("") view=|| view! { <p id="pick">"Pick a member"</p> } />
                    </ParentRoute>
                </Routes>
            </main>
        </Router>
    }
}

#[component]
fn Home() -> impl IntoView {
    let (count, set_count) = signal(1);
    let increment = move |_| {
        leptos::task::spawn_local(async move {
            if let Ok(value) = add(count.get_untracked(), 1).await {
                set_count.set(value);
            }
        });
    };
    view! {
        <section class="w-full max-w-md rounded-xl border border-zinc-950/20 bg-white p-8 text-center shadow-xl dark:border-white/20 dark:bg-[#0D0D0F] dark:shadow-2xl">
            <p class="mb-2 inline-flex items-center gap-2 font-mono text-[11px] font-semibold uppercase tracking-widest text-zinc-500 dark:text-zinc-400">
                <span class="h-1.5 w-1.5 rounded-full bg-emerald-600 dark:bg-emerald-400"></span>
                "Full hydration"
            </p>
            <h1 class="mb-7 text-2xl font-bold tracking-tight text-zinc-950 dark:text-white">"Hydrated on leptos_wasi"</h1>
            <button
                id="increment"
                on:click=increment
                class="w-full rounded-lg bg-zinc-950 px-6 py-3 text-sm font-semibold text-white transition hover:opacity-90 active:scale-[0.99] dark:bg-white dark:text-zinc-950 cursor-pointer"
            >
                "Count: " <span id="count" class="font-mono tabular-nums">{count}</span>
            </button>
        </section>
    }
}

#[component]
fn Team() -> impl IntoView {
    let params = use_params_map();
    let team = move || params.read().get("team").unwrap_or_default();
    view! {
        <section class="w-full max-w-md rounded-xl border border-zinc-950/20 bg-white p-8 text-center shadow-xl dark:border-white/20 dark:bg-[#0D0D0F] dark:shadow-2xl">
            <p class="mb-2 inline-flex items-center gap-2 font-mono text-[11px] font-semibold uppercase tracking-widest text-zinc-500 dark:text-zinc-400">
                <span class="h-1.5 w-1.5 rounded-full bg-emerald-600 dark:bg-emerald-400"></span>
                "Nested routing"
            </p>
            <h2 id="team" class="text-2xl font-bold capitalize tracking-tight text-zinc-950 dark:text-white">"Team " {team}</h2>
            // Relative to the matched `/teams/:team`.
            <A href="members/1" {..} class="mt-3 inline-block font-mono text-xs underline text-zinc-600 transition hover:text-zinc-950 dark:text-zinc-400 dark:hover:text-white">"First member"</A>
            <div class="mt-6 space-y-3 border-t border-zinc-950/10 pt-6 dark:border-white/10">
                <Outlet />
            </div>
        </section>
    }
}

#[component]
fn Member() -> impl IntoView {
    let params = use_params_map();
    let query = use_query_map();
    let id = move || params.read().get("id").unwrap_or_default();
    let tab = move || query.read().get("tab").unwrap_or_default();
    let (clicks, set_clicks) = signal(0);
    view! {
        <p id="member" class="font-mono text-sm">"Member " {id}</p>
        <p id="tab" class="font-mono text-xs text-zinc-500 dark:text-zinc-400">"Tab " {tab}</p>
        <button
            id="local"
            on:click=move |_| set_clicks.update(|n| *n += 1)
            class="mt-2 w-full rounded-lg bg-zinc-950 px-6 py-3 text-sm font-semibold text-white transition hover:opacity-90 active:scale-[0.99] dark:bg-white dark:text-zinc-950 cursor-pointer"
        >
            "Clicks: " <span id="clicks" class="font-mono tabular-nums">{clicks}</span>
        </button>
    }
}

#[cfg(feature = "hydrate")]
#[wasm_bindgen::prelude::wasm_bindgen]
pub fn hydrate() {
    console_error_panic_hook::set_once();
    leptos::mount::hydrate_body(App);
}

#[cfg(feature = "ssr")]
mod server {
    use super::*;
    use leptos_wasi_lean::{
        App as Lean, Assets, IncomingRequest, ResponseOutparam,
    };
    use wasi::exports::wasi::http::incoming_handler::Guest;

    include!(concat!(env!("OUT_DIR"), "/pkg.rs"));

    fn app() -> Lean {
        Lean::new()
            .server_fn::<Add>()
            .assets("/pkg", Assets::embedded(PKG).cache_control("no-cache"))
            .ssr(|| shell(options()))
    }

    thread_local! {
        static APP: Lean = app();
    }

    struct Hydrate;

    impl Guest for Hydrate {
        fn handle(request: IncomingRequest, response: ResponseOutparam) {
            APP.with(|app| app.handle(request, response));
        }
    }

    wasi::http::proxy::export!(Hydrate with_types_in wasi);
}
