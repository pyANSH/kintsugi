// Each planted bug, driven by its plan on the real lab: is it caught? Needs the wasm, which `cargo` builds.
import assert from 'node:assert/strict';
import { existsSync, readFileSync } from 'node:fs';
import { test } from 'node:test';
import { BUGS } from '../src/bugs.js';
import { caller } from '../src/transport.js';

const wasm = process.env.LAB_WASM ?? new URL('../../target/wasm32-unknown-unknown/wasm/kintsugi_wasm.wasm', import.meta.url);
const SECOND = 1e6, BEAT = 45_000, SEEDS = Number(process.env.SEEDS ?? 6);

for (const bug of BUGS) test(bug.name, { skip: !existsSync(wasm) && 'no wasm yet' }, async () => {
  const { instance } = await WebAssembly.instantiate(readFileSync(wasm), {}), send = caller(instance.exports);
  const call = (name, args) => {
    const reply = JSON.parse(send(JSON.stringify({ call: name, ...args })));
    if (reply.err) throw new Error(reply.err);
    return reply.ok;
  };
  const caught = [];
  for (let seed = 1; seed <= SEEDS; seed++) {
    call('open', { scenario: { seed, nodes: 5, workers: 3, load: bug.load, auto_approve: false, timing: 'lab', mutants: [bug.id], ops: [] } });
    call('advance', { us: 15 * SECOND });
    const plan = bug.plan();
    for (let step = {}; !step.done; ) {
      call('advance', { us: BEAT });
      const view = call('view');
      if (view.violations.length) {
        caught.push(`${view.violations[0].rule} after ${(view.now / SECOND - 15).toFixed(0)} s`);
        break;
      }
      for (step = plan.next(view); step.value; step = plan.next(call('view'))) call('act', { op: step.value });
    }
  }
  if (process.env.SEEDS) console.log(bug.id, caught.length, 'of', SEEDS, caught.join(' | '));
  assert.ok(caught.length * 3 >= SEEDS * 2, `caught in ${caught.length} of ${SEEDS} histories`);
});
