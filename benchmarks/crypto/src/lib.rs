//! Stateful auth/session crypto benchmark guest for `lean-wasmtime-host`.
//!
//! Exercises:
//! - `wasi:cli/environment` (`SESSION_SECRET` key derivation)
//! - `wasi:random/random::get-random-bytes` (per-request CSPRNG nonce/IV)
//! - `leptos_wasi_lean::crypto` (pure-Rust Wasm software crypto by default;
//!   native host-accelerated `lean:crypto/v1` with `--features host-crypto`)
//!
//! Endpoints:
//! - `GET /session/gcm`    — 4 KiB session cookie AES-256-GCM seal + open
//! - `GET /session/cbc`    — 4 KiB Laravel-style AES-256-CBC + HMAC-SHA256 seal + verify + open
//! - `GET /session/sha256` — 64 KiB SHA-256 digest

use leptos_wasi_lean::{
    App as Lean, IncomingRequest, Reply, ResponseOutparam, crypto,
};
use std::sync::OnceLock;
use wasi::exports::wasi::http::incoming_handler::Guest;

static SESSION_KEY: OnceLock<[u8; 32]> = OnceLock::new();
static SESSION_PAYLOAD: OnceLock<Vec<u8>> = OnceLock::new();
static HASH_PAYLOAD: OnceLock<Vec<u8>> = OnceLock::new();

fn session_key() -> &'static [u8; 32] {
    SESSION_KEY.get_or_init(|| {
        let secret = wasi::cli::environment::get_environment()
            .into_iter()
            .find_map(|(k, v)| (k == "SESSION_SECRET").then_some(v))
            .unwrap_or_else(|| "dev-session-secret-change-in-prod".to_owned());
        crypto::sha256(secret.as_bytes())
    })
}

fn session_payload() -> &'static [u8] {
    SESSION_PAYLOAD.get_or_init(|| {
        let mut s = String::with_capacity(4096);
        s.push_str(
            "{\"uid\":42,\"roles\":[\"admin\",\"billing\"],\"claims\":\"",
        );
        while s.len() < 4080 {
            s.push_str("leptos-wasi-session-state-");
        }
        s.push_str("\"}");
        s.into_bytes()
    })
}

fn hash_payload() -> &'static [u8] {
    HASH_PAYLOAD.get_or_init(|| vec![0x5a; 65_536])
}

fn hex_string(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn handle_session(sub: &str) -> Option<Reply> {
    let key = session_key();
    match sub {
        "gcm" => {
            let nonce_bytes = wasi::random::random::get_random_bytes(12);
            let mut nonce = [0u8; 12];
            nonce.copy_from_slice(&nonce_bytes);
            let payload = session_payload();
            let aad = b"session:v1";
            let ct = crypto::aes_256_gcm_seal(key, &nonce, aad, payload)
                .expect("gcm seal");
            let pt = crypto::aes_256_gcm_open(key, &nonce, aad, &ct)
                .expect("gcm open");
            assert_eq!(pt.len(), payload.len());
            let json = format!(
                "{{\"mode\":\"gcm\",\"bytes\":{},\"nonce\":\"{}\"}}",
                pt.len(),
                hex_string(&nonce)
            );
            Some(Reply::text(json))
        }
        "cbc" => {
            let iv_bytes = wasi::random::random::get_random_bytes(16);
            let mut iv = [0u8; 16];
            iv.copy_from_slice(&iv_bytes);
            let payload = session_payload();
            let ct = crypto::aes_256_cbc_encrypt(key, &iv, payload)
                .expect("cbc encrypt");
            let mac = crypto::hmac_sha256(key, &ct);
            assert!(crypto::hmac_sha256_verify(key, &ct, &mac));
            let pt = crypto::aes_256_cbc_decrypt(key, &iv, &ct)
                .expect("cbc decrypt");
            assert_eq!(pt.len(), payload.len());
            let json = format!(
                "{{\"mode\":\"cbc\",\"bytes\":{},\"mac\":\"{}\"}}",
                pt.len(),
                hex_string(&mac[..8])
            );
            Some(Reply::text(json))
        }
        "sha256" => {
            let digest = crypto::sha256(hash_payload());
            let json = format!(
                "{{\"mode\":\"sha256\",\"digest\":\"{}\"}}",
                hex_string(&digest)
            );
            Some(Reply::text(json))
        }
        _ => None,
    }
}

thread_local! {
    static APP: Lean = Lean::new().get("/session", handle_session);
}

struct CryptoBench;

impl Guest for CryptoBench {
    fn handle(request: IncomingRequest, response_out: ResponseOutparam) {
        APP.with(|app| app.handle(request, response_out));
    }
}

wasi::http::proxy::export!(CryptoBench with_types_in wasi);
