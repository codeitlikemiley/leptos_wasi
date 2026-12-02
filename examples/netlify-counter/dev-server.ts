// Local validation harness: mimics the Netlify edge split in plain Deno.
// /pkg/* answers from target/site like the CDN would; everything else
// forwards to the wasm module. The import is the generated bundle, not
// the raw wasm-bindgen glue: the glue is --target web and does not
// initialize itself, while the bundle instantiates synchronously at
// module scope and is byte-for-byte the production artifact. Run the
// build pipeline in the README first.
import handle from "./netlify/edge-functions/ssr.js";

const SITE = "target/site";

Deno.serve({ port: 8791 }, async (request) => {
  const url = new URL(request.url);
  if (url.pathname.startsWith("/pkg/")) {
    try {
      const bytes = await Deno.readFile(SITE + url.pathname);
      const type = url.pathname.endsWith(".css")
        ? "text/css"
        : url.pathname.endsWith(".js")
          ? "application/javascript"
          : url.pathname.endsWith(".wasm")
            ? "application/wasm"
            : "application/octet-stream";
      return new Response(bytes, { headers: { "content-type": type } });
    } catch {
      return new Response("not found", { status: 404 });
    }
  }
  return handle(request);
});
