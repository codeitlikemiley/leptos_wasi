# Azure Container Apps deploy shape: one self-contained binary.
#
# The build context must be the REPOSITORY ROOT, not this directory: the
# example depends on the runtime crate by path (`path = "../.."`), so an
# example-only upload cannot resolve it. The README documents the matching
# deploy command. `.dockerignore` keeps target/ out of the context.
#
# Stage order matters because of how the assets embed: the server binary
# embeds target/site at compile time through rust-embed, so the asset
# pipeline must finish before the server compiles - see the note at the
# build step. LEPTOS_OUTPUT_NAME comes from the project's
# .cargo/config.toml on every platform.

FROM rust:slim-bookworm AS builder
# The Firestore/Tables transport chain compiles openssl-sys; the slim
# builder ships neither the headers nor pkg-config. bookworm keeps the
# builder glibc in step with the bookworm runtime below.
RUN apt-get update \
    && apt-get install -y --no-install-recommends pkg-config libssl-dev \
    && rm -rf /var/lib/apt/lists/* \
    && cargo install cargo-leptos --locked --version 0.3.11 \
    && rustup target add wasm32-unknown-unknown
WORKDIR /app
COPY . .
WORKDIR /app/examples/azure-counter
# Order matters: rust-embed captures target/site when the server crate
# compiles, and a plain `cargo leptos build` compiles the server in
# parallel with asset generation - the embed can capture a partially
# populated site. Sequencing explicitly makes the embedded content
# independent of cargo-leptos' internal scheduling; the server-only pass
# does not wipe target/site and reuses every cached dependency. The
# version pin matters: the server-only pass only preserves the generated
# assets since cargo-leptos 0.3.10 - earlier versions wipe target/site
# unconditionally before the server compile, which would embed nothing.
RUN cargo leptos build --release --frontend-only \
    && cargo leptos build --release --server-only

FROM debian:bookworm-slim
# openssl-sys links libssl dynamically, and the storage backends are
# HTTPS - both the library and the CA roots must exist in the runtime
# image. distroless/cc carries neither reliably.
RUN apt-get update \
    && apt-get install -y --no-install-recommends libssl3 ca-certificates \
    && rm -rf /var/lib/apt/lists/*
COPY --from=builder /app/examples/azure-counter/target/release/azure-counter /server
USER nobody
ENTRYPOINT ["/server"]
