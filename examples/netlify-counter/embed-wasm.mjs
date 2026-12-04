// Post-processes wasm-bindgen --target web output into a self-contained
// edge module: the wasm bytes are embedded as base64 and instantiation is
// synchronous. This is deliberate on both counts:
//
// - Embedding means no runtime fetch of a .wasm binary, so the module does
//   not depend on how the platform bundler treats binary assets (Netlify's
//   ESZIP path and Vercel's build pipeline both handle plain JS).
// - Synchronous instantiation means the fetch listener is registered
//   during initial evaluation, which is the edge-runtime contract the
//   validation harness proved: listeners registered after evaluation do
//   not exist as far as the isolate is concerned.
//
// Usage: node embed-wasm.mjs <pkg-dir> <name> <netlify|vercel> <out-file>
import { mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { dirname } from 'node:path';

const [pkgDir, name, platform, outFile] = process.argv.slice(2);
const glue = readFileSync(`${pkgDir}/${name}.js`, 'utf8');
const wasmB64 = readFileSync(`${pkgDir}/${name}_bg.wasm`).toString('base64');

const stripped = glue
  .replace(/export \{[^}]*\};?/g, '')
  .replace(/^export /gm, '')
  .replace(/^import .*$/gm, '')
  // import.meta is a parse error outside a module in some evaluation
  // paths, and the bytes are always passed explicitly so the expression
  // is dead either way.
  .replace(/import\.meta\.url/g, 'undefined')
  // The glue computes the wasm URL eagerly at module scope; the embed
  // never uses it (bytes are inline), so neutralize the expression
  // rather than letting it throw on the undefined base.
  .replace(/new URL\('[^']*\.wasm', undefined\)/g, 'undefined');

const bootstrap = `
const wasmBytes = Uint8Array.from(atob(${JSON.stringify(wasmB64)}), c => c.charCodeAt(0));
initSync({ module: new WebAssembly.Module(wasmBytes) });
`;

const tail = platform === 'netlify'
  ? `
export default async function edge(request) {
  return fetch2(request);
}
`
  : `
export default async function edge(request) {
  return fetch2(request);
}

export const config = { runtime: "edge" };
`;

mkdirSync(dirname(outFile), { recursive: true });
writeFileSync(outFile, stripped + bootstrap + tail);
console.log(`embedded ${(wasmB64.length * 3 / 4 / 1024 / 1024).toFixed(1)} MB wasm into ${outFile}`);
