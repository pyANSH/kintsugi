// Rough treatment: phones on their side, huge letters, a graphics process that dies or crawls, fingers that miss.
// node dev/rough.mjs page.html out-dir [name-filter]. Needs PLAYWRIGHT (path of playwright-core). Ends with 1 if anything fails.
import assert from 'node:assert/strict';
import { mkdirSync, readFileSync } from 'node:fs';
import { pack, unpack } from '../src/share.js';
import { Visit, host, launch } from './visit.mjs';

const [file, out, only = ''] = process.argv.slice(2), page = readFileSync(file, 'utf8');
/** Larger letters by the system: every font grows, nothing else does. */
const letters = z => page.replace(/<style>[\s\S]*?<\/style>/, css => css.replace(/(font(?:-size)?:[^;}]*?)(\d+(?:\.\d+)?)px/g, (_, before, n) => `${before}${(n * z).toFixed(2)}px`));
const { url, close } = host({ page, large: letters(1.3), huge: letters(1.5) });
mkdirSync(out, { recursive: true });

const box = (v, selector, n = 0) => v.$(selector).nth(n).boundingBox();
const bottom = b => b.y + b.height;
const cut = async v => (await v.$('#doCut').innerText()).includes('Join');
const canvas = v => v.frame.evaluate(() => { const c = document.getElementById('table'), gl = c.getContext('webgl2'); return gl ? (gl.isContextLost() ? 'lost' : 'webgl') : 'flat'; });
/** The words and the buttons, all of them, lie on the first screen. */
async function firstScreen(v, bowls = true) {
  await v.wait(2500);
  await v.shot('first');
  const dock = (await box(v, '#dock')).y;
  assert.match(await v.words(), /Tap a bowl/);
  for (const what of ['#words', '#acts']) assert.ok(bottom(await box(v, what)) <= dock + 0.5, `${what} ends at ${bottom(await box(v, what))}, the dock begins at ${dock}`);
  if (bowls) for (let i = 0; i < 5; i++) assert.ok(bottom(await box(v, '.bowl', i)) <= dock, `bowl ${i + 1}`);
  for (const what of ['#name a', '#truth']) {
    const w = await v.$(what).evaluate(e => { const r = document.createRange(); r.selectNodeContents(e); return r.getBoundingClientRect().toJSON(); });
    for (let i = 0; i < 5; i++) {
      const b = await box(v, '.bowl', i), r = b.width / 2, dx = Math.max(w.x - b.x - r, 0, b.x + r - w.x - w.width), dy = Math.max(w.y - b.y - r, 0, b.y + r - w.y - w.height);
      assert.ok(Math.hypot(dx, dy) >= r - 1, `${what} lies on bowl ${i + 1}`);
    }
  }
}
const hook = 'const get = HTMLCanvasElement.prototype.getContext; HTMLCanvasElement.prototype.getContext = function (kind, more) { const c = get.call(this, kind, more); if (kind === "webgl2" && c && this.id === "table") (window.gl_ = c), window.slow_?.(c); return c; };';

const CASES = {
  ...Object.fromEntries([[844, 390], [740, 360], [667, 375], [640, 300], [915, 412], [360, 640], [280, 620], [800, 550]].map(size => [`first-${size.join('x')}`, { size, tour: true, run: v => firstScreen(v) }])),
  'letters-large': { page: 'large', tour: true, run: v => firstScreen(v) },
  'letters-huge': { page: 'huge', tour: true, run: v => firstScreen(v) },
  'letters-huge-short': { size: [360, 640], page: 'huge', tour: true, run: v => firstScreen(v) },
  async 'context-lost'(v) {
    // The browser may give the context back, or never.
    for (const back of [true, false]) {
      await v.frame.evaluate(() => (window.lose_ = window.gl_.getExtension('WEBGL_lose_context')).loseContext());
      await v.until('plain shapes', async () => (await canvas(v)) === 'flat', 3000);
      await v.wait(600);
      await v.shot(`lost-${back}`);
      if (back) await v.frame.evaluate(() => lose_.restoreContext()), await v.until('the table', async () => (await canvas(v)) === 'webgl', 3000);
    }
    await v.press(v.$('.bowl').nth(1));
    await v.mend(2);
    const forget = "const l = document.getElementById('line'); l.getContext('2d').reset(); l.dispatchEvent(new Event('contextrestored'));";
    await v.press('#play');
    await v.wait(500);
    const ink = () => v.frame.evaluate(() => { const c = document.getElementById('line'), d = c.getContext('2d').getImageData(0, 0, c.width, c.height).data; let right = 0; for (let i = 3; i < d.length; i += 4) if (d[i]) right = Math.max(right, ((i - 3) / 4) % c.width); return right / c.width; });
    const before = await ink();
    await v.frame.evaluate(forget);
    await v.wait(500);
    assert.ok(Math.abs((await ink()) - before) < 0.02, `the line of time ended at ${before} and ends at ${await ink()} now`);
  },
  'slow-graphics': {
    // Every draw call takes 12 ms, as on a phone without a graphics chip that deserves the name.
    init: 'window.slow_ = c => { const draw = c.drawArrays; c.drawArrays = function (...a) { for (const end = performance.now() + 12; performance.now() < end; ); draw.apply(c, a); }; };',
    async run(v) {
      const speed = async ms => { const [t, at] = [await v.time(), Date.now()]; await v.wait(ms); return ((await v.time()) - t) / ((Date.now() - at) / 1000); };
      await v.until('plain shapes', async () => (await canvas(v)) === 'flat', 15_000);
      const s = await speed(6000);
      assert.ok(s > 0.75, `the lab runs at ${s.toFixed(2)} of its speed`);
      const tap = Date.now();
      await v.press(v.$('.bowl').nth(1));
      await v.until('Mend', () => v.$('.mend').nth(1).isVisible());
      assert.ok(Date.now() - tap < 3000, `Mend came after ${Date.now() - tap} ms`);
      await v.shot('flat');
    },
  },
  async lines(v) {
    // Below all bowls: help, also while a line is awaited.
    await v.press('#doCut');
    await v.says('Draw a line across');
    await v.draw('#plate', [[0.03, 0.985], [0.97, 0.99]]);
    await v.says('Draw between the bowls', 2000);
    await v.shot('help');
    await v.says('Draw a line across', 6000);
    await v.press('#aside');
    const b = await box(v, '#plate');
    // Too short, and from one bowl to another.
    await v.draw('#plate', [[0.4, 0.5], [0.6, 0.5]]);
    await v.says('too short', 2000);
    const [from, to] = [await box(v, '.bowl', 4), await box(v, '.bowl', 1)], at = (q, dx) => [(q.x + q.width / 2 + dx - b.x) / b.width, (q.y + q.height * 0.6 - b.y) / b.height];
    await v.draw('#plate', [at(from, -20), at(to, 20)]);
    await v.until('a cut', () => cut(v), 3000);
    await v.wait(1500);
    await v.shot('cut');
    assert.match((await Promise.all([1, 2, 3, 4, 5].map(n => v.role(n)))).join(), /^(?!.*broken)/, 'a bowl was tapped');
  },
  async 'two-fingers'(v) {
    // They may zoom, but they draw no line.
    const b = await box(v, '#plate'), x = b.x + b.width / 2, y = b.y + b.height * 0.55, touch = (type, ...points) => v.cdp.send('Input.dispatchTouchEvent', { type, touchPoints: points.map(([x, y], id) => ({ x, y, id })) });
    await touch('touchStart', [x - 15, y + 8]);
    await touch('touchStart', [x - 15, y + 8], [x + 15, y - 8]);
    for (let i = 1; i <= 10; i++) await touch('touchMove', [x - 15 - i * 14, y + 8], [x + 15 + i * 14, y - 8]), await v.wait(16);
    await touch('touchEnd');
    await v.wait(600);
    assert.ok(!(await cut(v)), 'two fingers have cut the network');
  },
  // The tour asks for a line, so every line cuts, and the page stays where it is.
  ...Object.fromEntries([[360, 800], [360, 640], [800, 360]].map(size => [`tour-lines-${size.join('x')}`, { size, tour: true, async run(v) {
    await v.says('Tap a bowl', 8000);
    await v.press(v.$('.bowl').nth(1));
    await v.mend(2);
    await v.says('Now break the leader');
    const old = await v.leader();
    await v.press(v.$('.bowl').nth(old - 1));
    await v.until('another leader', async () => (await v.leader()) !== old);
    await v.mend(old);
    await v.says('Now cut the network');
    await v.shot('asks');
    // From corner to corner, over the link under the name.
    await v.draw('#plate', [[0.05, 0.05], [0.95, 0.96]]);
    await v.until('a cut', () => cut(v), 2000);
    assert.equal(await v.frame.evaluate(() => scrollY), 0);
    await v.wait(1500);
    await v.shot('cut');
  } }])),
  ...Object.fromEntries([['down', [[0.5, 0.03], [0.5, 0.97]]], ['up', [[0.05, 0.96], [0.95, 0.04]]]].map(([name, line]) => [`line-${name}-beside`, { size: [800, 360], async run(v) {
    await v.draw('#plate', line);
    await v.until('a cut', () => cut(v), 2000);
  } }])),
  async scroll(v) {
    // A finger that goes up on the table scrolls the page, and a slanted one draws.
    await v.draw('#plate', [[0.5, 0.9], [0.52, 0.1]]);
    await v.wait(400);
    assert.ok((await v.frame.evaluate(() => scrollY)) > 100, 'the page did not scroll');
    assert.ok(!(await cut(v)));
    await v.frame.evaluate(() => scrollTo(0, 0));
    // It begins on the link under the name.
    await v.draw('#plate', [[0.1, 0.12], [0.97, 0.8]]);
    await v.until('a cut', () => cut(v), 2000);
  },
  'tour-answers': { size: [360, 640], tour: true, async run(v) {
    await v.says('Tap a bowl', 8000);
    await v.press('#doSend');
    await v.says('An agent is on its way', 1500);
    await v.shot('sent');
    await v.says('Tap a bowl', 8000);
    await v.until('a busy worker', async () => /Freeze/.test(await v.$('#workers').innerText()));
    await v.press('#doFreeze');
    await v.says('is frozen', 1500);
    await v.shot('frozen');
    await v.says('Tap a bowl', 8000);
    await v.until('what became of it', async () => /goes on|turned away/.test(await v.words()), 40_000);
    await v.shot('told');
    assert.ok(await v.$('#aside').isVisible(), 'the tour is over');
    await v.says('Tap a bowl', 12_000);
  } },
  async 'back-to-now'(v) {
    // Time runs again when the line is back at its end, however it got there, unless somebody stopped it.
    const runs = () => v.$('#play').getAttribute('aria-label').then(a => a === 'Pause'), touch = async (type, ...points) => { const b = await box(v, '#line'); await v.cdp.send('Input.dispatchTouchEvent', { type, touchPoints: points.map((x, id) => ({ x: b.x + b.width * x, y: b.y + 20 + id * 4, id })) }); };
    await v.draw('#line', [[0.4, 0.3], [0.2, 0.3]]);
    await v.says('You can change it', 3000);
    assert.ok(!(await runs()));
    await v.draw('#line', [[0.2, 0.3], [0.99, 0.3]]);
    await v.until('time to run', runs, 2000);
    await touch('touchStart', 0.9);
    await touch('touchStart', 0.9, 0.95);
    await v.wait(100);
    await touch('touchEnd');
    await v.until('time to run after two fingers', runs, 2000);
    await v.$('#line').focus();
    for (const k of ['ArrowLeft', 'ArrowLeft', 'ArrowLeft']) await v.p.keyboard.press(k);
    await v.until('the past', async () => !(await runs()), 2000);
    await v.p.keyboard.press('End');
    await v.until('time to run after End', runs, 2000);
    await v.press('#play');
    await v.draw('#line', [[0.4, 0.3], [0.2, 0.3]]);
    await v.draw('#line', [[0.2, 0.3], [0.99, 0.3]]);
    await v.wait(600);
    assert.ok(!(await runs()), 'it was stopped by hand');
  },
  async 'share-refused'(v) {
    const scenario = { seed: 1, nodes: 5, workers: 3, load: 4, auto_approve: false, timing: 'lab', mutants: [], ops: [] };
    for (const [name, more, said] of [['newer', { ops: [{ at: 1e6, op: 'melt_node', node: 1 }] }, /newer version.*unknown variant `melt_node`\.$/], ['large', { nodes: 200 }, /too large/]]) {
      if (name === 'newer') await v.press('#share');
      await v.$('#in').fill(await pack({ scenario: { ...scenario, ...more }, end: 20e6 }));
      await v.press('[data-replay]');
      await v.until('an answer', async () => said.test(await v.$('#shareNote').innerText()), 3000);
      await v.wait(400);
      await v.shot(name);
      assert.ok(await v.$('#shareNote').isVisible());
      assert.equal(await v.$('#play').getAttribute('aria-label'), 'Pause', 'time stands still');
    }
  },
  async 'share-late'(v) {
    // What is done beside the open panel is in the text as well.
    await v.press('#share');
    await v.until('the text', async () => (await v.$('#out').inputValue()).includes('KZ1.'));
    await v.frame.evaluate(() => scrollTo(0, 0));
    for (const i of [0, 3]) await v.press(v.$('.bowl').nth(i)), await v.wait(1200);
    await v.press('[data-copy]');
    await v.until('a word', async () => /Copied|choose Copy/.test(await v.$('#shareNote').innerText()));
    const text = await v.$('#out').inputValue(), { scenario, end } = await unpack(text);
    // The frame may not use the clipboard, and the browser says so.
    v.wrong.splice(0, v.wrong.length, ...v.wrong.filter(w => !w.includes('Clipboard')));
    assert.match(text, /^I broke the bowls 2 times/);
    assert.deepEqual([scenario.ops.length, (await v.time()) - end / 1e6 < 2], [2, true]);
  },
  panels: {
    size: [360, 640],
    async run(v) {
      for (const [button, last] of [['#doBug', '[data-plant="3"]'], ['#share', '[data-replay]']]) {
        await v.press(button);
        await v.wait(1200);
        await v.shot(button.slice(1));
        const [end, dock] = [bottom(await box(v, last)), (await box(v, '#dock')).y];
        assert.ok(end <= dock, `${last} ends at ${end}, the dock begins at ${dock}`);
      }
      assert.doesNotMatch(await v.$('#out').inputValue(), /0 times/);
      await v.press('[data-replay]');
      await v.until('an answer', async () => /no history/.test(await v.$('#shareNote').innerText()));
      await v.wait(300);
      assert.ok(bottom(await box(v, '#shareNote')) <= (await box(v, '#dock')).y);
    },
  },
  async stillness(v) {
    // Whatever is said, the buttons stay where they are.
    const seen = new Map(), end = Date.now() + 22_000;
    for (let n = 0; Date.now() < end; n++) {
      if (n === 20) await v.press(v.$('.bowl').nth((await v.leader()) - 1));
      const y = Math.round((await box(v, '#acts')).y);
      seen.set(y, seen.get(y) ?? (await v.words()));
      await v.wait(100);
    }
    assert.equal(seen.size, 1, [...seen].join('\n'));
  },
  async nobody(v) {
    for (const i of [0, 1, 3]) await v.press(v.$('.bowl').nth(i)), await v.wait(300);
    await v.wait(4000);
    await v.press('#doSend');
    await v.says('The agent has to wait', 2000);
    await v.shot('waits');
  },
  async agents(v) {
    // More runs than a view holds, and still each kind in turn.
    await v.press('#pace');
    const ids = async () => (await v.$('#log').innerText()).match(/Run \d+ is accepted: .*/g) ?? [], kinds = new Set();
    await v.until('40 runs', async () => (await v.time()) > 170, 80_000);
    for (let i = 0; i < 4; i++) {
      const before = (await ids())[0];
      await v.press('#doSend');
      await v.until('the run', async () => (await ids())[0] !== before, 8000);
      const [text] = await ids();
      kinds.add(/Refund/.test(text) ? 'refund' : / to .* for /.test(text) ? 'trip' : 'research');
    }
    assert.deepEqual([...kinds].sort(), ['refund', 'research', 'trip']);
    await v.shot('late');
  },
  async histories(v) {
    const lines = 5, tap = async (x, y) => { const b = await box(v, '#line'); await v.draw('#line', [[x / b.width, y / b.height], [x / b.width, y / b.height]]); await v.wait(300); };
    for (let k = 1; k < lines; k++) {
      await tap(50, 22);
      await v.press(v.$('.bowl').nth(k));
      await v.says(['second', 'third', 'fourth', 'fifth'][k - 1], 3000);
      await v.wait(5000);
    }
    await v.shot('five');
    const which = async () => { await v.press('#now'); await v.wait(300); return (await v.$('#when').innerText()).match(/History (\d)/)?.[1]; };
    for (let i = 1; i <= lines; i++) {
      await tap(80, 13 + 4.5 * 4);
      assert.equal(await which(), '5');
      await tap(80, 13 + 4.5 * (i - 1));
      assert.equal(await which(), `${i}`);
    }
  },
  async asks(v) {
    await v.until('somebody who asks', () => v.$('[data-answer=yes]').first().isVisible(), 60_000);
    const row = v.$('.run.ask').first(), text = async () => (await row.innerText()).replace(/\n+/g, ' ');
    assert.match(await text(), /run \d+ .*Decide within \d+ s\./);
    // The seconds run, the button stays the same: a finger on it is not lost.
    await row.evaluate(e => { e.querySelector('.solid').mine = true; });
    const before = await text();
    await v.until('the next second', async () => (await text()) !== before, 4000);
    assert.ok(await row.evaluate(e => e.querySelector('.solid').mine));
    await row.scrollIntoViewIfNeeded();
    await v.shot('row');
  },
};
for (const [name, base] of [['asks-narrow', { size: [280, 620] }], ['asks-huge', { page: 'huge' }]]) CASES[name] = { ...base, run: CASES.asks };

const browser = await launch();
let failures = 0;
async function play(name, given) {
  const { size: [width, height] = [360, 800], page: which = 'page', tour = false, init = '', run } = typeof given === 'function' ? { run: given } : given;
  const context = await browser.newContext({ viewport: { width, height }, deviceScaleFactor: 2, hasTouch: true, isMobile: true }), p = await context.newPage(), wrong = [];
  await context.addInitScript(init + hook);
  p.on('pageerror', e => wrong.push(e.stack));
  p.on('console', m => m.type() === 'error' && wrong.push(m.text()));
  try {
    await p.goto(url(`${which}&${tour ? '' : 'skip'}`));
    const frame = p.frames()[1];
    await frame.locator('#play svg').waitFor({ timeout: 30_000 });
    const v = new Visit(p, frame, true, suffix => p.screenshot({ path: `${out}/${name}-${suffix}.png` }));
    Object.assign(v, { wrong, cdp: await context.newCDPSession(p) });
    await run(v);
    const over = await frame.evaluate(() => document.documentElement.scrollWidth - innerWidth);
    assert.ok(over <= 0, `${over} px too wide`);
    assert.deepEqual(wrong, []);
    console.log(`ok      ${name}`);
  } catch (why) {
    failures++;
    console.log(`FAILED  ${name}: ${why.message.split('\n').slice(0, 6).join('\n')}\n${wrong.join('\n')}`);
    await p.screenshot({ path: `${out}/${name}-FAILED.png` }).catch(() => {});
  }
  await context.close();
}
const waiting = Object.entries(CASES).filter(([name]) => name.match(only));
await Promise.all([1, 2, 3, 4].map(async () => { for (let next; (next = waiting.shift()); ) await play(...next); }));
await browser.close();
close();
process.exitCode = failures ? 1 : 0;
