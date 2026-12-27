// The picture of a real cluster may be late, but never wrong: every piece shows a state that did exist, in order.
import assert from 'node:assert/strict';
import { test } from 'node:test';
import { Bowls } from '../src/bowls.js';
import { Live, unfold } from '../src/live.js';

const node = (id, last_index, more = {}) => ({ id, up: true, role: id ? 'follower' : 'leader', term: 3, last_index, commit: last_index, applied: last_index, tail_terms: Array.from({ length: Math.min(24, last_index) }, (_, i) => (last_index - i > 95 ? 3 : 2)).reverse(), crashes: 0, ...more });
const steps = n => Array.from({ length: n }, (_, i) => ({ name: `s${i}`, state: 'done' }));
const view = (now, last, more = {}) => ({ now, nodes: [0, 1, 2].map(i => node(i, last)), cuts: [], runs: [], events: [], messages: [], headline: { title: `at ${now}` }, ...more });
const run = (n, more) => ({ id: 1, steps: steps(n), status: 'leased', worker: 2, result: null, needs_approval: false, ...more });

test('a burst comes in pieces, each a true prefix of the end', () => {
  const a = view(1e6, 90, { runs: [run(1)], events: [{ id: 1 }] });
  const b = view(1.25e6, 100, { runs: [run(6, { status: 'done', worker: null, result: 'fine' })], events: [{ id: 1 }, { id: 2 }, { id: 3 }] });
  const pieces = unfold(a, b);
  assert.equal(pieces.length, 10);
  assert.equal(pieces.at(-1), b);
  let before = a;
  for (const p of pieces) {
    const [n, o] = [p.nodes[1], before.nodes[1]];
    assert.ok(p.now > before.now && n.last_index >= o.last_index && n.commit <= n.last_index && n.commit >= o.commit && n.applied <= n.commit);
    assert.deepEqual(n.tail_terms, node(1, n.last_index).tail_terms, 'the strokes are those of the log');
    assert.deepEqual(p.events, b.events.slice(0, p.events.length));
    assert.deepEqual(p.runs[0].steps, b.runs[0].steps.slice(0, p.runs[0].steps.length));
    assert.equal(p.runs[0].result != null, p.runs[0].steps.length === 6, 'no result before the last step');
    before = p;
  }
});

test('who is up and who leads is told first, and a small or an old change at once', () => {
  const a = view(1e6, 90), b = view(1.2e6, 99);
  b.nodes[2] = node(2, 80, { up: false, crashes: 1 });
  const [first] = unfold(a, b);
  assert.deepEqual([first.nodes[2], first.headline], [b.nodes[2], b.headline]);
  assert.deepEqual(unfold(a, view(1.2e6, 91)).length, 1);
  assert.deepEqual(unfold(a, view(60e6, 200)).length, 1, 'after a pause');
});

test('a gap in what was seen of a log is filled only if there is one way to fill it', () => {
  // Both ends are of term 2, so all of it is.
  const old = Array(24).fill(2), at = (now, last, terms) => view(now, last, { nodes: [0, 1, 2].map(i => node(i, last, { tail_terms: terms })) });
  const [first] = unfold(at(1e6, 40, old), at(1.2e6, 110, old));
  assert.deepEqual([first.nodes[0].last_index, first.nodes[0].tail_terms], [45, old]);
  // Here some entry in between is the first of term 3, and nobody saw which.
  const [later] = unfold(at(1e6, 40, old), at(1.2e6, 110, Array(24).fill(3)));
  assert.deepEqual([later.nodes[0].last_index, later.nodes[0].tail_terms], [87, [3]]);
});

test('it says how late it is, and catches up', async () => {
  const live = Object.assign(new Live(), { view: null, newest: null, seen: 0, here: { marks: [] } });
  live.hear(view(1e6, 90));
  assert.equal(live.when(true), 'Live');
  live.hear(view(3.4e6, 100, { events: [{ id: 1, at: 3e6, kind: 'crash', about: ['n1'] }] }));
  await live.advance(45_000);
  assert.deepEqual([live.past, live.view.nodes[0].last_index], [true, 91]);
  assert.match(live.when(true), /^Slowed down to follow, 2 s behind$/);
  assert.deepEqual(live.view.messages.map(m => [m.from, m.to, m.kind]), [['n0', 'n1', 'append'], ['n0', 'n2', 'append']]);
  for (let i = 0; i < 40 && live.view !== live.newest; i++) await live.advance(45_000);
  assert.deepEqual([live.past, live.when(true), live.here.marks], [false, 'Live', [{ at: 3e6, kind: 'crash' }]]);
  live.heard -= 5000;
  assert.match(live.when(true), /^Last seen 5 s ago$/);
  assert.match(live.lost[1], /5 s ago/);
});

test('a cluster of one has its bowl in the middle', () => {
  const bowls = new Bowls(1);
  bowls.layout(390, 420, []);
  assert.deepEqual(bowls.homes.map(p => [p.x, Math.abs(p.y - 200) < 30]), [[195, true]]);
});

test('a look that was given up does not end the next one, and a page whose key is of no use any more reloads', async t => {
  t.mock.timers.enable({ apis: ['setTimeout'] });
  const streams = [], says = (stream, view) => stream.onmessage({ data: JSON.stringify(view) });
  let reloads = 0;
  globalThis.EventSource = class { static CLOSED = 2; constructor(url) { this.url = url; streams.push(this); } close() { this.closed = true; } };
  globalThis.location = { reload: () => reloads++ };
  globalThis.document = { querySelector: () => ({ content: 'abc' }) };
  const { Live } = await import('../src/live.js?served'), live = new Live();
  live.open();
  t.mock.timers.tick(1500);
  const second = live.open();
  says(streams[1], view(1e6, 90));
  await second;
  t.mock.timers.tick(20_000);
  assert.deepEqual([streams[0].closed, streams[1].closed, streams[1].url, reloads], [true, undefined, '/v1/live?key=abc', 0]);
  // The stream breaks and will be back by itself.
  Object.assign(streams[1], { readyState: 0 }).onerror();
  assert.deepEqual([streams[1].closed, reloads], [undefined, 0]);
  // It was turned away: another `kin lab` has another key.
  Object.assign(streams[1], { readyState: 2 }).onerror();
  assert.deepEqual([streams[1].closed, reloads], [true, 1]);
});

test('no answer is not a no', async () => {
  const live = new Live(), op = { op: 'submit', agent: 'trip', input: '' }, says = async (status, error) => {
    globalThis.fetch = async () => ({ ok: status === 200, status, json: async () => ({ error }) });
    return (await live.act(op))?.join(' ');
  };
  assert.equal(await says(200), undefined);
  assert.equal(await says(409, 'run 4 is over'), 'That did not work. Run 4 is over.');
  assert.match(await says(504, 'the cluster does not answer: 127.0.0.1:1: Connection refused'), /^Nobody can say yet .* may still happen/);
});
