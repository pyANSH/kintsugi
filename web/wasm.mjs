// Where `cargo` puts the lab: in CARGO_TARGET_DIR, if that is set.
import { join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const target = process.env.CARGO_TARGET_DIR || fileURLToPath(new URL('../target', import.meta.url));
export const built = join(resolve(target), 'wasm32-unknown-unknown/wasm/kintsugi_wasm.wasm');
