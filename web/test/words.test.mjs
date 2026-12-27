// What the page says and shows for a given `View`: every case here was once wrong.
import assert from 'node:assert/strict';
import { test } from 'node:test';
import { Bowls, leadersOf } from '../src/bowls.js';
import { plantedIn } from '../src/bugs.js';
import { Guide } from '../src/guide.js';
import { lineAt } from '../src/timeline.js';
import { answered, boast, canDecide, forked, note, rowsOf, story, truth, workerRows } from '../src/words.js';

const node = (id, more = {}) => ({ id, up: true, role: id === 2 ? 'leader' : 'follower', term: 3, last_index: 30, applied: 30, commit: 30, tail_terms: Array(24).fill(3), crashes: 0, ...more });
const view = (nodes = {}, more = {}) => ({ now: 20e6, nodes: [0, 1, 2, 3, 4].map(id => node(id, nodes[id])), cuts: [], runs: [], workers: [], events: [], violations: [], messages: [], totals: { crashes: 0 }, headline: { title: 'Engine title', detail: 'Engine detail' }, ...more });
const down = { up: false, role: 'follower', crashes: 1 };
const table = v => {
  const b = new Bowls(5);
  b.layout(360, 404, [{ x: 18, y: 10, w: 122, h: 34 }, { x: 250, y: 15, w: 92, h: 35 }]);
  b.follow(v, 0.016);
  return b;
};

test('the tour speaks of a table that works, and leaves the rest to the lab', () => {
  const said = (broken, totals = { crashes: 1 }) => {
    const v = view(Object.fromEntries(broken.map(i => [i, down])), { totals });
    const guide = new Guide(false);
    guide.next(view(), table(view()), 0.1);
    return guide.next(v, table(v), 0.1).say.join(' ');
  };
  assert.match(said([0]), /^Bowl 1 is broken\. The others carry on\. Three of five are enough\. Now mend it\.$/);
  assert.match(said([0, 1]), /^Bowls 1 and 2 are broken\. The others carry on\. .* mend them\.$/);
  assert.match(said([2]), /^Bowl 3 is broken\. The others choose a new leader\./);
  assert.equal(said([0, 1, 3]), 'Engine title Engine detail');
});

test('two leaders of one term both have ink and a ring, an old one has not', () => {
  const v = view({ 0: { role: 'leader' } }), b = table(v);
  assert.deepEqual(b.all.map(x => x.ink), [1, 0, 1, 0, 0]);
  assert.deepEqual(b.hoops.map(h => h.a), [1, 1]);
  assert.deepEqual(new Set(b.hoops.map(h => h.on.id)), new Set([1, 3]));
  // The second hoop comes where its bowl is and goes without moving the first one.
  const one = table(view()), first = one.hoops[0];
  const x = first.x;
  for (let i = 0; i < 99; i++) one.follow(v, 0.05);
  assert.deepEqual([first.on.id, one.hoops[1].on.id, one.hoops[1].a], [3, 1, 1]);
  assert.ok(Math.abs(first.x - x) < 0.5 && Math.abs(one.hoops[1].x - one.all[0].x) < 0.5);
  for (let i = 0; i < 99; i++) one.follow(view(), 0.05);
  assert.deepEqual(one.hoops.map(h => h.a), [1, 0]);
  assert.deepEqual(leadersOf(view({ 0: { role: 'leader', term: 2 } })).map(n => n.id), [2]);
});

test('no bowl lies under the words, however large the letters are', () => {
  for (const [w, h, z] of [[360, 404, 1], [360, 404, 1.3], [360, 404, 1.5], [277, 350, 1], [350, 238, 1], [390, 426, 1], [830, 678, 1]]) {
    const b = new Bowls(5), words = [{ x: 18, y: 10, w: 110 * z, h: 47 * z }, { x: w - 18 - 95 * z, y: 15, w: 95 * z, h: 35 * z }];
    b.layout(w, h, words);
    for (const p of b.homes) for (const t of words) assert.ok(Math.hypot(Math.max(t.x - p.x, 0, p.x - t.x - t.w), Math.max(t.y - p.y, 0, p.y - t.y - t.h)) > b.r, `${w} x ${h}, letters ${z}`);
    assert.ok(b.r > 24, `${w} x ${h}, letters ${z}: ${b.r}`);
  }
});

test('a tap on a line of time takes that line, a near miss the one at hand', () => {
  const near = [13, 17.5, 22, 26.5, 31], all = () => true;
  for (const mine of near.keys()) near.forEach((y, i) => assert.equal(lineAt(near, y, mine, all), i));
  assert.equal(lineAt([15, 32], 20, 1, all), 0);
  assert.equal(lineAt([15, 32], 27, 0, all), 1);
  assert.equal(lineAt([15, 32], 24, 0, all), 0);
  assert.equal(lineAt([15, 32], 15, 1, i => i === 1), 1, 'there is no line at that time');
  assert.equal(lineAt([20], 40, 0, all), 0);
});

test('histories are counted', () => {
  assert.match(forked(2).join(' '), /second history.*The first one/);
  assert.match(forked(4)[0], /fourth/);
  assert.match(forked(12)[0], /number 12/);
});

test('nobody sends anything to itself', () => {
  const about = id => view({}, { events: [{ id: 1, at: 19e6, kind: 'restart', about: [`n${id}`] }] });
  const say = v => story(v, table(v), { colours: 1, explained: true }).join(' ');
  assert.match(say(about(0)), /^Bowl 1 is whole again.* Bowl 3 is sending it/);
  assert.match(say(about(2)), /^Bowl 3 is whole again.* chose it to lead/);
});

test('rows: a frozen worker, a deadline, a failure, and the run that the headline speaks of', () => {
  const worker = { id: 1, state: 'paused', run: null, doing: '' };
  assert.doesNotMatch(workerRows(view({}, { workers: [worker] })), /middle of its work/);
  assert.match(workerRows(view({}, { workers: [{ ...worker, run: 4 }] })), /middle of its work/);
  const run = (id, more) => ({ id, title: `Run ${id}`, steps: [], status: 'ready', parent: null, needs_approval: false, note: null, ...more });
  assert.match(note(run(1, { needs_approval: true, note: 'Decide within 118 s.' }), view()), /within 118 s\.$/);
  assert.equal(note(run(1, { status: 'failed', result: 'nobody approved $312.00 in time' }), view()), 'Stopped. Nobody approved $312.00 in time.');
  const runs = Array.from({ length: 12 }, (_, i) => run(12 - i)), ids = title => rowsOf(view({}, { runs, headline: { title, detail: '' } })).map(r => r.id);
  assert.deepEqual(ids('All is calm.'), [12, 11, 10, 9, 8, 7, 6]);
  assert.deepEqual(ids('Run 2 goes on.'), [12, 11, 10, 9, 8, 7, 2]);
});

test('a wish needs a leader who reaches a majority', () => {
  assert.ok(canDecide(view({ 0: down, 1: down })));
  assert.ok(!canDecide(view({ 0: down, 1: down, 3: down })));
  assert.ok(!canDecide(view({ 2: down })));
  assert.ok(!canDecide(view({}, { cuts: [[2, 0], [0, 2], [1, 2], [2, 4]] })));
});

test('the first line of a shared history claims only what was done', () => {
  const ops = (...names) => names.map(op => ({ op }));
  assert.equal(boast(view(), ops('crash_node', 'crash_node'), false), 'I broke the bowls 2 times and nothing was lost.');
  assert.match(boast(view(), ops('partition', 'heal'), false), /^I cut the network/);
  assert.match(boast(view(), ops('submit', 'pause_worker'), false), /^I froze a worker/);
  assert.doesNotMatch(boast(view(), [], false), /^I |0 times/);
  assert.doesNotMatch(boast(view(), ops('crash_node'), true), /nothing was lost/);
});

test('a planted bug is named, whoever planted it', () => {
  assert.equal(plantedIn([]), null);
  const bug = plantedIn(['BlindRetry']), bad = { violations: [{ rule: 'effect_once', text: 'run 1, step 1 happened twice' }] }, runs = [{ id: 1, steps: [{ name: 'mail:receipt' }] }];
  assert.equal(bug.name, 'Retry the mail without asking');
  assert.equal(boast(view({}, { runs, ...bad }), [], true, bug), 'I planted a bug on this table: retry the mail without asking. A mail went out twice.');
  assert.match(boast(view(), [{ op: 'crash_node' }], false, bug), /^I planted a bug on this table: .* no harm yet\.$/);
  // Not every bug that the lab knows is offered on the page.
  assert.equal(plantedIn(['StaleReads']).name, 'Stale Reads');
  assert.equal(plantedIn(['NoDedup', 'NoFencing']).name, 'No Dedup, and Trust workers that lost their job');
});

test('only a worker that slept has woken up', () => {
  const late = text => { const v = view({}, { events: [{ id: 1, at: 19e6, kind: 'fenced', text, about: ['r1', 'w1'] }] }); return story(v, table(v), { colours: 1, explained: true })[0]; };
  assert.equal(late('Worker 1 wakes up too late: run 1 belongs to worker 2 now.'), 'The worker woke up and was turned away.');
  assert.equal(late('Worker 1 comes too late: run 1 belongs to worker 2 now.'), 'A request came too late and was turned away.');
});

test('the tour answers when an agent is sent or a worker freezes', () => {
  const at = (...states) => view({}, { workers: states.map((state, i) => ({ id: i + 1, state, run: i ? null : 7 })) }), freeze = worker => ({ op: 'pause_worker', worker });
  assert.match(answered({ op: 'submit' }, view())[0], /on its way/);
  assert.match(answered(freeze(1), at('busy', 'idle')).join(' '), /^Worker 1 is frozen\. .*another worker takes over/);
  assert.match(answered(freeze(2), at('busy', 'idle'))[1], /others do the work/);
  assert.match(answered(freeze(1), at('busy', 'paused'))[1], /Nobody is left/);
  assert.equal(answered({ op: 'crash_node' }, view()), null);
});

test('the corner explains bowls that lie in pieces though none broke', () => {
  const all = more => Object.fromEntries([0, 1, 2, 3, 4].map(i => [i, more])), said = nodes => truth(view(nodes, { real: true })).lines.join(' ');
  assert.equal(said({}), 'Nothing broken. Nothing lost.');
  assert.equal(said(all({ up: false, role: 'stopped' })), '5 of 5 stopped. Nobody leads.');
  assert.equal(said({ 1: { up: false, role: 'silent' } }), '1 of 5 silent. Nothing lost.');
  assert.equal(said({ 1: down }), 'Broken once. Nothing lost.');
});
