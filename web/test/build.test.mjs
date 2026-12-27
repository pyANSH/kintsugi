// What `node web/build.mjs` says if the lab is not there. That it builds the page is seen by whoever opens the page.
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { join } from 'node:path';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';

test('without the lab, one line says where it should be and which command makes it', () => {
  const nowhere = fileURLToPath(new URL('./no-such-folder', import.meta.url));
  const { status, stderr } = spawnSync(process.execPath, [fileURLToPath(new URL('../build.mjs', import.meta.url))], { env: { ...process.env, CARGO_TARGET_DIR: nowhere }, encoding: 'utf8' });
  assert.equal(status, 1);
  assert.ok(stderr.includes(join(nowhere, 'wasm32-unknown-unknown/wasm/kintsugi_wasm.wasm')), stderr);
  assert.match(stderr, /^[^\n]*cargo build -p kintsugi-wasm --profile wasm --target wasm32-unknown-unknown\n$/);
});
