use bytes::Bytes;
use http::{HeaderValue, StatusCode, header::SET_COOKIE};
use leptos::prelude::*;
use leptos_router::{
    SsrMode,
    components::{Route, Router, Routes},
    path,
};
use leptos_wasi_lean::{
    App as Lean, Assets, IncomingRequest, Reply, ResponseOutparam, host,
    use_response,
};
use serde::{Deserialize, Serialize};
use server_fn::{
    ContentType, Decodes, Encodes, Format, FormatType,
    codec::{GetUrl, Json as JsonCodec, Post},
};
use std::time::Duration;
use std::{convert::Infallible, string::FromUtf8Error};
use wasi::exports::wasi::http::incoming_handler::Guest;

pub struct PlainEncoding;

impl ContentType for PlainEncoding {
    const CONTENT_TYPE: &'static str = "text/plain; charset=utf-8";
}

impl FormatType for PlainEncoding {
    const FORMAT_TYPE: Format = Format::Text;
}

impl Encodes<String> for PlainEncoding {
    type Error = Infallible;
    fn encode(value: &String) -> Result<Bytes, Self::Error> {
        Ok(Bytes::copy_from_slice(value.as_bytes()))
    }
}

impl Decodes<String> for PlainEncoding {
    type Error = FromUtf8Error;
    fn decode(bytes: Bytes) -> Result<String, Self::Error> {
        String::from_utf8(bytes.to_vec())
    }
}

#[derive(Serialize, Deserialize)]
pub struct Message {
    message: String,
}

#[server(input = GetUrl, output = Post<PlainEncoding>, prefix = "", endpoint = "plain")]
pub async fn plain() -> Result<String, ServerFnError> {
    Ok("Hello, World!".to_owned())
}

#[server(input = GetUrl, output = JsonCodec, prefix = "", endpoint = "json")]
pub async fn json() -> Result<Message, ServerFnError> {
    Ok(Message {
        message: "Hello, World!".to_owned(),
    })
}

/// Waits on the host clock: exercises the host-I/O path.
#[server(input = GetUrl, output = Post<PlainEncoding>, prefix = "", endpoint = "sleep")]
pub async fn sleep() -> Result<String, ServerFnError> {
    host::sleep(Duration::from_millis(20)).await;
    Ok("slept".to_owned())
}

/// Never returns: checks that the host stops a guest stuck on the CPU.
#[server(input = GetUrl, output = Post<PlainEncoding>, prefix = "", endpoint = "spin")]
pub async fn spin() -> Result<String, ServerFnError> {
    let mut n = 0u64;
    loop {
        n = std::hint::black_box(n.wrapping_add(1));
    }
}

/// Calls another HTTP server through `wasi:http/outgoing-handler`.
#[server(input = GetUrl, output = Post<PlainEncoding>, prefix = "", endpoint = "fetch")]
pub async fn fetch(url: String) -> Result<String, ServerFnError> {
    let (status, body) = host::get(&url)
        .await
        .map_err(|error| ServerFnError::new(format!("{error:?}")))?;
    Ok(format!("{status} {}", String::from_utf8_lossy(&body)))
}

#[component]
pub fn App() -> impl IntoView {
    view! {
        <Router>
            <Routes fallback=|| "Not found">
                <Route path=path!("") view=Home />
                <Route path=path!("cached") view=Home />
                <Route path=path!("async") view=Home ssr=SsrMode::Async />
                <Route path=path!("slow") view=Slow />
                <Route path=path!("old") view=Old />
                <Route path=path!("teapot") view=Teapot />
            </Routes>
        </Router>
    }
}

#[component]
fn Home() -> impl IntoView {
    view! {
        <main class="card">
            <p class="eyebrow">"Lean adapter"</p>
            <h1>"Leptos HTTP parity"</h1>
            <p id="ssr-marker">"simple SSR page"</p>
        </main>
    }
}

/// The shell is flushed first; the suspended part follows 50 ms later.
#[component]
fn Slow() -> impl IntoView {
    let late = Resource::new(
        || (),
        |()| async {
            host::sleep(Duration::from_millis(50)).await;
            "late content".to_owned()
        },
    );
    view! {
        <main class="card">
            <p class="eyebrow">"Streaming SSR"</p>
            <p id="early">"early content"</p>
            <Suspense fallback=|| "loading">
                {move || Suspend::new(async move { view! { <p id="late">{late.await}</p> } })}
            </Suspense>
        </main>
    }
}

#[component]
fn Old() -> impl IntoView {
    use_response().redirect("/");
    view! { <p>"moved"</p> }
}

#[component]
fn Teapot() -> impl IntoView {
    let response = use_response();
    response.set_status(StatusCode::IM_A_TEAPOT);
    for cookie in ["a=1", "b=2"] {
        response.append_header(SET_COOKIE, HeaderValue::from_static(cookie));
    }
    view! { <main class="card"><p>"teapot"</p></main> }
}

const APP_CSS: &[u8] = br#"
* { box-sizing: border-box; }
body {
  margin: 0;
  min-height: 100vh;
  display: grid;
  place-items: center;
  padding: 1.5rem;
  font-family: ui-sans-serif, system-ui, -apple-system, "Segoe UI", sans-serif;
  background: #1a2332;
  color: #e2e8f0;
}
.card {
  width: min(28rem, 100%);
  padding: 2rem;
  text-align: center;
  background: #263343;
  border: 1px solid #3a4a5c;
  border-radius: 1rem;
  box-shadow: 0 24px 48px rgba(0, 0, 0, 0.35);
}
.eyebrow {
  margin: 0 0 0.5rem;
  color: #00d4aa;
  font-size: 0.75rem;
  font-weight: 700;
  letter-spacing: 0.14em;
  text-transform: uppercase;
}
h1 { margin: 0 0 0.75rem; color: white; font-size: 2rem; font-weight: 500; }
p { color: #8b9cb8; }
"#;

fn shell() -> impl IntoView {
    view! {
        <!DOCTYPE html>
        <html lang="en">
            <head>
                <meta charset="utf-8" />
                <meta name="viewport" content="width=device-width, initial-scale=1" />
                <link rel="stylesheet" href="/pkg/app.css" />
                <title>"Leptos HTTP parity"</title>
            </head>
            <body>{if option_env!("NO_ROUTER").is_some() { leptos::either::Either::Left(view!{<Home />}) } else { leptos::either::Either::Right(view!{<App />}) }}</body>
        </html>
    }
}

thread_local! {
    static APP: Lean = Lean::new()
        .server_fn::<Plain>()
        .server_fn::<Json>()
        .server_fn::<Sleep>()
        .server_fn::<Fetch>()
        .server_fn::<Spin>()
        .get("/users", |id| {
            (!id.is_empty() && !id.contains('/'))
                .then(|| Reply::text(id.to_owned()))
        })
        .assets(
            "/pkg",
            Assets::embedded(&[
                ("app.js", b"console.log(\"Hello, World!\");\n" as &[u8]),
                ("app.css", APP_CSS),
            ]),
        )
        .cache_ssr(&["/cached"])
        .ssr(shell);
}

struct Parity;

impl Guest for Parity {
    fn handle(request: IncomingRequest, response: ResponseOutparam) {
        APP.with(|app| app.handle(request, response));
    }
}

wasi::http::proxy::export!(Parity with_types_in wasi);
