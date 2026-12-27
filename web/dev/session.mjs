// Plays with the finished page the way a visitor does, with real touches, in a sandboxed frame that may load nothing:
// node dev/session.mjs page.html out-dir [name-filter]. Needs PLAYWRIGHT (path of playwright-core). Ends with 1 if anything fails.
import assert from 'node:assert/strict';
import { mkdirSync, readFileSync } from 'node:fs';
import { Visit, host, launch } from './visit.mjs';

const [file, out, only = ''] = process.argv.slice(2), { foreign, close, url } = host({ page: readFileSync(file) });
mkdirSync(out, { recursive: true });

const BUGS = ['NoFencing', 'AckBeforeFsync', 'BlindRetry', 'ForgetVote'];
const SCENES = {
  async tour(v) {
    await v.says('Tap a bowl', 8000);
    await v.shot('1-tap');
    await v.press(v.$('.bowl').nth(1));
    await v.says('Bowl 2 is broken');
    await v.wait(1500);
    await v.shot('2-broken');
    await v.mend(2);
    await v.says('Now break the leader');
    await v.shot('3-mended');
    const old = await v.leader();
    await v.press(v.$('.bowl').nth(old - 1));
    await v.until('another leader', async () => (await v.leader()) !== old);
    await v.shot('4-chosen');
    await v.mend(old);
    await v.says('Now cut the network');
    await v.draw('#plate', [[0.02, 0.62], [0.35, 0.55], [0.6, 0.45], [0.97, 0.3]]);
    await v.until('a cut', async () => (await v.$('#doCut').innerText()).includes('Join'));
    await v.wait(4000);
    await v.shot('5-cut');
    await v.press('#doCut');
    await v.until('one network', async () => (await v.$('#doCut').innerText()).includes('Cut'));
    await v.wait(2500);
    await v.shot('6-joined');
    assert.match(await v.$('#truth').innerText(), /Nothing lost/);
  },
  async work(v) {
    const runs = async () => (await v.$('#log').innerText()).match(/Run \d+ is accepted/g)?.length ?? 0, before = await runs();
    await v.press('#doSend');
    await v.until('a new run', async () => (await runs()) > before);
    await v.press('#doFreeze');
    await v.until('a frozen worker', async () => (await v.$('#workers').innerText()).includes('Frozen'));
    await v.shot('frozen');
    await v.until('somebody who asks', () => v.$('[data-answer=yes]').first().isVisible(), 60_000);
    const id = await v.$('[data-answer=yes]').first().getAttribute('data-run');
    await v.shot('asks');
    await v.press(v.$(`[data-answer=yes][data-run="${id}"]`));
    await v.until('the answer to arrive', async () => (await v.$(`[data-answer=yes][data-run="${id}"]`).count()) === 0);
    await v.until('the frozen worker to be told', async () => /too late|wakes up/.test(await v.$('#log').innerText()), 40_000);
    await v.shot('after');
  },
  async time(v) {
    await v.press(v.$('.bowl').nth(3));
    await v.mend(4);
    await v.wait(6000);
    const end = await v.time();
    await v.draw('#line', [[0.45, 0.4], [0.3, 0.4], [0.18, 0.4]], async () => { await v.wait(300); await v.shot('drag'); });
    await v.until('the past', async () => (await v.time()) < end - 5);
    await v.says('You can change it');
    await v.shot('past');
    await v.press(v.$('.bowl').nth(0));
    await v.says('second history');
    await v.wait(5000);
    await v.shot('second');
    assert.equal(await v.$('#when').innerText(), 'History 2 of 2');
    assert.match(await v.role(1), /broken/);
    // The first history again: its line is the upper one.
    const h = (await v.$('#line').boundingBox()).height;
    await v.draw('#line', [[0.25, (h - 37) / 2 / h], [0.26, (h - 37) / 2 / h]]);
    await v.wait(400);
    await v.shot('first');
    assert.match(await v.$('#when').innerText(), / of 0:/);
    assert.doesNotMatch(await v.role(1), /broken/);
    await v.press('#now');
    await v.until('the first history', async () => (await v.$('#when').innerText()) === 'History 1 of 2');
  },
  async share(v) {
    const log = () => v.$('#log').innerText();
    await v.press(v.$('.bowl').nth(2));
    await v.wait(3000);
    await v.press('#play');
    await v.wait(200);
    const mine = { log: await log(), when: await v.time() };
    await v.press('#share');
    await v.until('the text', async () => (await v.$('#out').inputValue()).includes('KZ1.'));
    const text = await v.$('#out').inputValue();
    await v.shot('open');
    await v.frame.goto(v.frame.url());
    await v.$('#play svg').waitFor();
    await v.press('#share');
    await v.$('#in').fill(`Look at this!\n${text}`);
    await v.press('[data-replay]');
    await v.says('This is what happened there');
    await v.shot('replay');
    await v.press('#now');
    await v.press('#play');
    await v.wait(200);
    const theirs = await log();
    assert.ok(theirs.includes(mine.log.split('\n').slice(0, 2).join('\n')), `${mine.log}\n---\n${theirs}`);
    await v.press('#share');
    await v.$('#in').fill('KZ1.nonsense');
    await v.press('[data-replay]');
    await v.until('a kind answer', async () => /missing/.test(await v.$('#shareNote').innerText()));
  },
  async sharebug(v) {
    // Somebody else gets to know that a bug was planted, and can take it out.
    await v.press('#doBug');
    await v.press(v.$('[data-plant]').nth(2));
    await v.press('[data-do=try]');
    await v.until('harm', () => v.$('[data-do=moment]').isVisible(), 110_000);
    await v.press('#share');
    await v.until('the text', async () => (await v.$('#out').inputValue()).includes('KZ1.'));
    const text = await v.$('#out').inputValue();
    assert.match(text, /^I planted a bug on this table: retry the mail without asking\. A mail went out twice\./);
    await v.frame.goto(v.frame.url());
    await v.$('#play svg').waitFor();
    await v.press('#share');
    await v.$('#in').fill(text);
    await v.press('[data-replay]');
    await v.says('with the bug that was planted there: retry the mail without asking');
    await v.shot('replay');
    await v.until('harm', () => v.$('[data-do=moment]').isVisible(), 60_000);
    assert.match(await v.words(), /The planted bug: retry the mail/);
    await v.shot('caught');
    await v.press('#play');
    await v.says('A bug is planted here');
    await v.press('[data-do=unplant]');
    await v.until('a sound world', async () => /Nothing lost/.test(await v.$('#truth').innerText()));
    assert.match(await v.$('#doBug').innerText(), /Plant a bug/);
  },
  ...Object.fromEntries(BUGS.map((bug, i) => [`bug-${bug}`, async v => {
    await v.press('#doBug');
    await v.press(v.$('[data-plant]').nth(i));
    await v.says('Planted');
    await v.shot('planted');
    await v.press('[data-do=try]');
    await v.until('harm', () => v.$('[data-do=moment]').isVisible(), 110_000);
    await v.wait(500);
    await v.shot('caught');
    console.log('   ', await v.words());
    assert.ok(await v.$('#truth.bad').count());
    await v.press('[data-do=moment]');
    await v.wait(1500);
    await v.shot('moment');
    await v.until('harm again', () => v.$('[data-do=moment]').isVisible(), 30_000);
    await v.press('[data-do=unplant]');
    await v.until('a sound world', async () => /Nothing lost/.test(await v.$('#truth').innerText()));
  }])),
  async noworker(v) {
    await v.press(v.$('.bowl').nth(3));
    await v.mend(4);
    await v.shot('mended');
  },
};

const browser = await launch();
let failures = 0;
try {
  for (const [width, height] of [[390, 844], [1280, 800]]) for (const [name, play] of Object.entries(SCENES)) {
    const label = `${name}-${width}`, touch = width < 600;
    if (!label.match(only)) continue;
    const context = await browser.newContext({ viewport: { width, height }, deviceScaleFactor: touch ? 2 : 1.5, hasTouch: touch, isMobile: touch }), p = await context.newPage(), wrong = [];
    p.on('pageerror', e => wrong.push(e.stack));
    p.on('console', m => (m.type() === 'error' && name !== 'noworker' ? wrong.push(m.text()) : m.type() === 'info' && console.log('   ', m.text())));
    try {
      await p.goto(url(`${name === 'tour' ? '' : 'skip'}&${name}`));
      const frame = p.frames()[1];
      await frame.locator('#play svg').waitFor({ timeout: 20_000 });
      await play(new Visit(p, frame, touch, suffix => p.screenshot({ path: `${out}/${label}-${suffix}.png` })));
      const over = await frame.evaluate(() => document.documentElement.scrollWidth - innerWidth);
      assert.ok(over <= 0, `${over} px too wide`);
      assert.deepEqual(wrong, []);
      console.log(`ok      ${label}`);
    } catch (why) {
      failures++;
      console.log(`FAILED  ${label}: ${why.message}\n${wrong.join('\n')}`);
      await p.screenshot({ path: `${out}/${label}-FAILED.png` });
    }
    await context.close();
  }
  assert.deepEqual(foreign.filter(url => url !== '/favicon.ico'), [], 'the page asked for something');
} finally {
  await browser.close();
  close();
}
process.exitCode = failures ? 1 : 0;
