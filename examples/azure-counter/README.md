# azure-counter: Leptos SSR on Azure Container Apps

The [`leptos_wasi`](https://crates.io/crates/leptos-wasi-runtime) `serve`
adapter end to end on Azure: SSR and server functions in a native Rust
binary, a counter persisted in Azure Table Storage, and static assets
embedded in the binary itself. One container image is the whole deploy
artifact.

## How Azure differs

Azure's container story is the same shape as every other container
platform - a port and plain HTTP - so the compute side reuses the generic
`serve` adapter unchanged. The storage side is where Azure gets honest:

- **Table Storage has no atomic increment verb.** The correct shape is
  optimistic concurrency: read the entity with its ETag, write the
  incremented value conditioned on that ETag (`If-Match`), and retry the
  whole read-modify-write when a concurrent increment moved first (412),
  or when two first increments race the insert (409). Correctness comes
  from the ETag, not from the service.
- **There is no maintained first-party Tables crate.** The legacy
  `azure_data_tables` is deprecated upstream and carries a
  production-blocking response-parsing bug; the official Azure SDK for
  Rust ships no Tables client at all. The REST surface is small and
  stable, so `src/table.rs` implements exactly the five operations the
  counter needs - SharedKey signing included - against the documented
  service behavior. Nothing more.

The signing subtlety worth knowing before copying `table.rs`: the
canonicalized resource is `/{account}` plus the request's **full** URL
path, so path-style endpoints (azurite) sign the account segment twice,
and the table service signs the `x-ms-date` value in the Date element
where the blob service blanks it. Both rules are validated here against
azurite, Microsoft's own emulator of the service contract.

## Local validation with azurite

azurite emulates Table Storage - including strict SharedKey verification -
without docker:

```sh
npx azurite --silent --location /tmp/azurite-data --tablePort 10002 --tableHost 127.0.0.1 &
```

```sh
cargo leptos build
export AZURE_STORAGE_CONNECTION_STRING='DefaultEndpointsProtocol=http;AccountName=devstoreaccount1;AccountKey=Eby8vdM02xNOcqFlqUwJPLlmEtlCDXJ1OUzFT50uSRZ6IFsuFq2UVErCz4I6tq/K1SZFPTOtr/KBHBeksoGMGw==;TableEndpoint=http://127.0.0.1:10002/devstoreaccount1;'
export LEPTOS_OUTPUT_NAME=azure_counter
export PORT=8080
./target/debug/azure-counter
```

The account key above is azurite's documented, public development key -
it is not a secret. The server creates the counter table on startup if it
does not exist.

## Deploying to Azure Container Apps

The Dockerfile is the whole artifact: `cargo leptos build` produces the
hydration bundle into `target/site`, the server binary embeds that
directory at compile time through rust-embed, and the distroless runtime
image carries one static binary.

The example depends on the runtime crate by path, so the Docker build
context is the **repository root**, not this directory:

```sh
# from the repository root
docker build -f examples/azure-counter/Dockerfile -t <registry>.azurecr.io/azure-counter .
docker push <registry>.azurecr.io/azure-counter
```

Ingress is explicit: without `--ingress` and `--target-port` the app is
created with no HTTP endpoint at all. The connection string carries the
account key, so it goes in as a **secret reference**, never a plain
environment variable - plain values are readable by anyone with read
access on the Container Apps template:

```sh
az containerapp create \
  --name azure-counter \
  --resource-group <group> \
  --environment <env> \
  --image <registry>.azurecr.io/azure-counter \
  --ingress external --target-port 8080 \
  --secrets storage-conn='<real connection string>' \
  --env-vars AZURE_STORAGE_CONNECTION_STRING=secretref:storage-conn
```

The binary listens on `PORT` with 8080 as the fallback; Container Apps
does not inject `PORT`, so the target port above matches the fallback.
The real connection string uses the cloud endpoints - no `TableEndpoint`
override - and the signing code handles the host-style canonicalization
automatically.
