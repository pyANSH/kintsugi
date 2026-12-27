// The page's side of the lab, over the real wasm: changes come one after the other, whatever the order of the answers.
import assert from 'node:assert/strict';
import { existsSync, readFileSync } from 'node:fs';
import { test } from 'node:test';
import { Bowls } from '../src/bowls.js';
import { Lab } from '../src/engine.js';
import { caller } from '../src/transport.js';

const wasm = process.env.LAB_WASM ?? new URL('../../target/wasm32-unknown-unknown/wasm/kintsugi_wasm.wasm', import.meta.url), skip = !existsSync(wasm) && 'no wasm yet';
const SCENARIO = { seed: 7, nodes: 5, workers: 3, load: 6, auto_approve: false, timing: 'lab', mutants: [], ops: [] };
async function lab() {
  const { instance } = await WebAssembly.instantiate(readFileSync(wasm), {}), call = caller(instance.exports);
  return new Lab(calls => new Promise(done => setTimeout(() => done(calls.map(call)), 1)));
}

test('a tap in the middle of an advance and a drag', { skip }, async () => {
  const l = await lab();
  l.open(SCENARIO, 9e6);
  l.advance(3e6);
  const [first, , second] = await Promise.all([l.act({ op: 'crash_node', node: 1, torn: false }), l.seek(5.5e6), l.act({ op: 'crash_node', node: 2, torn: false }), l.advance(2e6)]);
  assert.deepEqual([first, second], [false, true]);
  assert.deepEqual(l.tree.map(u => [u.parent, u.forked_at, u.end]), [[null, 0, 12e6], [0, 5.5e6, 7.5e6]]);
  assert.equal(l.here, l.tree[1]);
  assert.deepEqual(l.view.nodes.map(n => n.up), [true, true, false, true, true]);
  await l.show(0);
  assert.deepEqual([l.view.now, l.past, l.here.id], [7.5e6, true, 0]);
  await l.seek(1e9);
  assert.deepEqual([l.view.now, l.past, l.view.nodes[1].up], [12e6, false, false]);

  const { scenario, end } = await l.export(), { nodes } = l.view, other = await lab();
  await other.open(scenario, end);
  assert.deepEqual(other.view.nodes, nodes);
});

test('a refused call hurts nobody else', { skip }, async () => {
  const l = await lab(), ok = l.open(SCENARIO), bad = l.act({ op: 'sing' });
  await ok;
  await assert.rejects(bad, /act: /);
  await l.advance(1e6);
  assert.equal(l.view.now, 1e6);
});

test('a hunt in slices, and one that nobody waits for', { skip }, async () => {
  const l = await lab(), { scenario, violation } = await l.hunt('BlindRetry', 1, 400, () => true);
  await l.open(scenario, violation.at);
  assert.deepEqual(l.view.violations[0], violation);
  assert.equal(await l.hunt('BlindRetry', 1, 400, () => false), null);
  assert.equal(await l.hunt('BlindRetry', 1, 1, () => true), null);
});

test('the paint stays in the bowls when they fold their journals', { skip }, async () => {
  const l = await lab(), bowls = new Bowls(5);
  await l.open({ ...SCENARIO, load: 24 }, 25e6);
  bowls.layout(360, 404, []);
  for (let least = 24; l.view.now < 60e6; ) {
    await l.advance(1e5);
    bowls.follow(l.view, 0.1);
    for (const b of bowls.all) least = Math.min(least, b.strokes.filter((x, i) => i % 4 === 1 && x > 0.05).length);
    assert.ok(least > 18, `${least} strokes at ${l.view.now / 1e6} s`);
  }
  assert.ok(l.view.events.some(e => e.kind === 'snapshot'), 'nothing was folded');
});
