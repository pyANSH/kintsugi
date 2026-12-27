import assert from 'node:assert/strict';
import { test } from 'node:test';
import { pack, unpack } from '../src/share.js';

const history = { scenario: { seed: 7, nodes: 5, workers: 3, load: 2, auto_approve: false, timing: 'lab', mutants: [], ops: [{ at: 1, op: 'crash_node', node: 0, torn: false }] }, end: 9 };

test('a history survives the trip, also inside a message and broken into lines', async () => {
  const code = await pack(history);
  assert.deepEqual(await unpack(code), history);
  assert.deepEqual(await unpack(`Look at this!\n${code}\nBye.`), history);
  assert.deepEqual(await unpack(`Look: ${code.slice(0, 30)}\n${code.slice(30, 70)}\n${code.slice(70)}`), history);
});

test('anything else is refused with a sentence', async () => {
  const code = await pack(history);
  await assert.rejects(unpack('hello'), /no history/);
  await assert.rejects(unpack(code.slice(0, 40)), /missing/);
  await assert.rejects(unpack(await pack({ scenario: {}, end: 1 })), /not a history/);
});
