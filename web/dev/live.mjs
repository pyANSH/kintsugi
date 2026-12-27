// Plays with a real cluster through the page that `kin lab` serves, and looks at the processes and the books behind it:
// node dev/live.mjs path/to/kin page.html out-dir [filter: 390, 1280 or trouble]. Needs PLAYWRIGHT (path of playwright-core). Ends with
// 1 if anything fails. Starts clusters of its own in a temporary folder and leaves nothing behind.
import assert from 'node:assert/strict';
import { execFileSync, execSync, spawn } from 'node:child_process';
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { createRequire } from 'node:module';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';

const { chromium } = createRequire(import.meta.url)(process.env.PLAYWRIGHT);
const [binary, page, out, only = ''] = process.argv.slice(2), KIN = resolve(binary);
const executablePath = execSync('ls ~/.cache/ms-playwright/chromium_headless_shell-*/*/chrome-headless-shell').toString().trim().split('\n').at(-1);
mkdirSync(out, { recursive: true });
const pause = ms => new Promise(done => setTimeout(done, ms));
async function until(what, test, ms = 25_000) {
  for (const end = Date.now() + ms; ; await pause(60)) {
    const found = await test();
    if (found) return found;
    if (Date.now() > end) throw new Error(`waited in vain for ${what}`);
  }
}

class Cluster {
  constructor(port, nodes) {
    this.home = mkdtempSync(join(tmpdir(), 'kin-live-'));
    this.port = port;
    this.kin('up', '--nodes', nodes, '--workers', 3, '--port', port + 1);
    this.lab();
  }
  kin(...args) { return execFileSync(KIN, ['--home', this.home, ...args.map(String)], { stdio: ['ignore', 'pipe', 'pipe'] }).toString(); }
  lab() {
    this.server = spawn(KIN, ['--home', this.home, 'lab', '--page', resolve(page), '--port', this.port], { stdio: ['ignore', 'pipe', 'ignore'] });
    let text = '';
    /** What it prints when it is ready, with the key of this start. */
    this.address = new Promise((done, fail) => {
      this.server.stdout.on('data', piece => { const found = (text += piece).match(/^(http:.*)\n/m); if (found) done(found[1]); });
      this.server.on('exit', () => fail(new Error(`kin lab ended: ${text}`)));
    });
    this.address.catch(() => {});
  }
  /** The letter the system gives the state of a process of ours, or null if there is none. */
  state(name) {
    try {
      const stat = readFileSync(`/proc/${parseInt(readFileSync(join(this.home, `${name}.pid`), 'utf8'))}/stat`, 'utf8'), letter = stat.slice(stat.lastIndexOf(')') + 2)[0];
      return letter === 'Z' ? null : letter;
    } catch { return null; }
  }
  /** Every effect in the ledger belongs to one finished step, and every such step has one effect. */
  audit() {
    const seen = new Map(), due = new Set(), runs = this.kin('runs', '--limit', 100).trim().split('\n').map(l => JSON.parse(this.kin('show', l.trim().split(/\s+/)[0], '--json')));
    for (const text of readFileSync(join(this.home, 'ledger.txt'), 'utf8').trim().split('\n')) {
      const { event, key, result } = JSON.parse(text.slice(9));
      if (event === 'mailed' || result?.Ok) seen.set(key, (seen.get(key) ?? 0) + 1);
    }
    for (const r of runs) for (const s of r.journal) if (/^(bank|mail):/.test(s.name) && s.state.Done?.Ok != null) due.add(`r${r.id}/s${s.seq}`);
    assert.ok(due.size > 0, 'nothing to audit');
    // One payment is several transfers, r5/s2/0 and so on.
    assert.deepEqual([...new Set([...seen.keys()].map(key => key.split('/', 2).join('/')))].sort(), [...due].sort());
    assert.ok([...seen.values()].every(n => n === 1), 'something happened twice');
    return `${due.size} effects in ${runs.length} runs, each once`;
  }
  end() {
    this.server.kill();
    this.kin('down');
    rmSync(this.home, { recursive: true });
  }
}

const browser = await chromium.launch({ executablePath, args: ['--use-angle=gl-egl', '--enable-gpu', '--ignore-gpu-blocklist', '--font-render-hinting=none'] });

async function visit(width, height, port) {
  const cluster = new Cluster(port, 5), touch = width < 600, wrong = [], asked = [];
  const context = await browser.newContext({ viewport: { width, height }, deviceScaleFactor: touch ? 2 : 1.5, hasTouch: touch, isMobile: touch }), p = await context.newPage();
  p.on('pageerror', e => wrong.push(e.stack));
  // The lab's own worker is a blob out of the page itself.
  p.on('request', r => r.url().startsWith('blob:') || asked.push(new URL(r.url()).pathname));
  const $ = s => p.locator(s), press = what => (typeof what === 'string' ? $(what) : what)[touch ? 'tap' : 'click']();
  const words = async () => (await $('#words').innerText()).replace(/\s*\n+\s*/g, ' '), role = n => $('.bowl').nth(n - 1).getAttribute('aria-label');
  const says = (text, ms) => until(`"${text}"`, async () => (await words()).includes(text), ms), log = () => $('#log').innerText();
  let shots = 0;
  const shot = name => p.screenshot({ path: `${out}/${width}-${++shots}-${name}.png` });
  const leader = () => until('a leader', async () => { for (let n = 5; n; n--) if (/ leads/.test(await role(n))) return n; });
  const mend = async n => {
    await until(`bowl ${n} in pieces`, () => $('.mend').nth(n - 1).isVisible());
    await press($('.mend').nth(n - 1));
    await until(`bowl ${n} whole`, async () => !/broken/.test(await role(n)));
  };
  try {
    await p.goto(await cluster.address);
    await $('#sign').waitFor();
    assert.match(await $('#sign').innerText(), /The real cluster/);
    for (const id of ['#doBug', '#share', '#pace']) assert.ok(!(await $(id).isVisible()), `${id} is offered`);
    assert.equal(await $('#when').innerText(), 'Live');
    await says('Tap a bowl');
    await shot('open');

    // A tap is kill -9, and mending starts the process again.
    await press($('.bowl').nth(1));
    await until('node2 to die', () => cluster.state('node2') === null, 1500);
    await says('Bowl 2 is broken');
    await p.waitForTimeout(1300);
    await shot('broken');
    await mend(2);
    assert.ok(cluster.state('node2'));
    await says('Now break the leader');
    await shot('gold');
    const old = await leader();
    await press($('.bowl').nth(old - 1));
    await until('another leader', async () => (await leader()) !== old);
    assert.equal(cluster.state(`node${old}`), null);
    await mend(old);
    await p.waitForTimeout(3500);
    await shot('mended');
    assert.match(await $('#truth').innerText(), /Broken 2 times.\s*Nothing lost./);

    // Cut, with an agent at work meanwhile.
    await press('#doCut');
    await press('#doCut');
    await until('a cut', async () => /Join/.test(await $('#doCut').innerText()));
    for (let i = 0; i < 4; i++) await press('#doSend'), await p.waitForTimeout(250);
    await says('leads the bigger side');
    await shot('cut');
    await press('#doCut');
    await until('one network', async () => /Cut/.test(await $('#doCut').innerText()));
    await p.waitForTimeout(500);
    await shot('joined');

    // Freeze a worker. It is still in line for work, so one of the next runs is stuck until its lease is over.
    await press('#doFreeze');
    const cold = await until('a frozen worker', async () => (await $('#doFreeze').innerText()).match(/Wake worker (\d)/)?.[1]);
    assert.equal(cluster.state(`worker${cold}`), 'T');
    for (let i = 0; i < 3; i++) await press('#doSend'), await p.waitForTimeout(150);
    await says('As soon as its lease runs out');
    await shot('frozen');
    await until('the lease to run out', async () => /went silent/.test(await log()));
    await shot('takeover');
    await press('#doFreeze');
    await until('a worker that is awake', async () => /Freeze a worker/.test(await $('#doFreeze').innerText()));
    assert.notEqual(cluster.state(`worker${cold}`), 'T');

    // Say yes to all that ask, until all is done.
    for (let answered = 0; ; await pause(150)) {
      const yes = $('[data-answer=yes]').first();
      if (await yes.isVisible()) {
        if (!answered++) await shot('asks');
        const id = await yes.getAttribute('data-run');
        await press(yes);
        await until('the answer to arrive', async () => (await $(`[data-answer=yes][data-run="${id}"]`).count()) === 0);
        continue;
      }
      if (!/ (ready|running|waiting) /.test(cluster.kin('runs'))) {
        if (answered) break;
        await press('#doSend');
      }
    }
    await says('All is calm');
    await shot('calm');
    console.log(`    ${cluster.audit()}`);

    // Too much at once to follow: the picture takes its time, and says so.
    const many = Array.from({ length: 6 }, () => spawn(KIN, ['--home', cluster.home, 'submit', 'trip'], { stdio: 'ignore' }));
    await until('a picture that lags behind', async () => /^Slowed down to follow, \d+ s behind$/.test(await $('#when').innerText()));
    await shot('behind');
    await until('all trips to end', () => many.every(c => c.exitCode === 0) && !/ (ready|running|waiting) /.test(cluster.kin('runs')));
    await until('now', async () => (await $('#when').innerText()) === 'Live');

    // Holding the picture is fine, but it must not claim to be now.
    await press('#play');
    await p.waitForTimeout(2200);
    assert.match(await $('#when').innerText(), /^Held, \d+ s behind$/);
    await press('#play');
    await until('now', async () => (await $('#when').innerText()) === 'Live');

    // Over to the simulation, where nothing reaches the real cluster, and back.
    await press('#sign button');
    await until('the simulation', async () => /A simulation/.test(await $('#sign').innerText()));
    assert.ok(await $('#doBug').isVisible());
    const before = asked.length;
    await press($('.bowl').nth(2));
    await until('a break', async () => /broken/.test(await role(3)));
    await p.waitForTimeout(600);
    await shot('simulation');
    assert.equal(asked.length, before, 'the simulation asked for something');
    assert.ok([1, 2, 3, 4, 5].every(n => cluster.state(`node${n}`)));
    await press('#sign button');
    await until('the real one', async () => /The real cluster/.test(await $('#sign').innerText()));
    assert.doesNotMatch(await role(3), /broken/);

    // Without `kin lab` the page must not go on as if it knew.
    cluster.server.kill();
    await says('No word from the real cluster', 10_000);
    assert.match(await $('#when').innerText(), /^Last seen \d+ s ago$/);
    await shot('lost');
    const over = await p.evaluate(() => document.documentElement.scrollWidth - innerWidth);
    assert.ok(over <= 0, `${over} px too wide`);
    assert.deepEqual(wrong, []);
    assert.deepEqual([...new Set(asked)].sort(), ['/', '/v1/act', '/v1/live'], 'the page asked for something else');
    console.log(`ok      ${width}`);
  } catch (why) {
    process.exitCode = 1;
    console.log(`FAILED  ${width}: ${why.stack}\n${wrong.join('\n')}\nThe page says: ${await words().catch(() => '')}\n${await log().catch(() => '')}`);
    await shot('FAILED');
  } finally {
    await context.close();
    cluster.end();
    assert.ok(!existsSync(cluster.home));
  }
}

/** What a page has to say while the cluster cannot decide, and after `kin lab` was started again. */
async function trouble(port) {
  const cluster = new Cluster(port, 5), context = await browser.newContext({ viewport: { width: 390, height: 844 }, deviceScaleFactor: 2, hasTouch: true, isMobile: true }), p = await context.newPage(), wrong = [];
  p.on('pageerror', e => wrong.push(e.stack));
  const $ = s => p.locator(s), words = async () => (await $('#words').innerText()).replace(/\s*\n+\s*/g, ' '), says = (text, ms) => until(`"${text}"`, async () => (await words()).includes(text), ms);
  const accepted = async () => (await $('#log').innerText()).match(/is accepted/g)?.length ?? 0, sign = text => until(text, async () => (await $('#sign').innerText()).includes(text)), shot = name => p.screenshot({ path: `${out}/trouble-${name}.png` });
  const again = async () => { cluster.server.kill(); await pause(400); cluster.lab(); await cluster.address; };
  /** The page of an earlier `kin lab` makes room for the word where to find the new one. */
  const follow = async () => {
    await until('where to go', async () => /Open the address that kin lab printed/.test(await $('body').innerText().catch(() => '')));
    await p.goto(`${await cluster.address}&skip`);
    await sign('The real cluster');
  };
  /** Is it this `kin lab` that the page can act through? */
  const acts = async () => {
    const before = await accepted();
    await $('#doSend').tap();
    await until('a run', async () => (await accepted()) > before, 6000);
    assert.doesNotMatch(await words(), /did not work/);
  };
  try {
    await p.goto(`${await cluster.address}&skip`);
    await $('#sign').waitFor();

    // A refund waits for a person, and three of five nodes die. The answer may still count, so nobody says that it does not.
    const yes = $('[data-answer=yes]').first();
    for (let n = 0; !(await yes.isVisible()); await pause(150)) if (n++ % 10 === 0) cluster.kin('submit', 'refund');
    assert.match(await $('.run.ask .note').first().innerText(), /^Decide within \d+ s\.$/);
    const id = await yes.getAttribute('data-run'), lead = await until('a leader', async () => { for (let n = 5; n; n--) if (/ leads/.test(await $('.bowl').nth(n - 1).getAttribute('aria-label'))) return n; });
    const three = [1, 2, 3, 4, 5].filter(n => n !== lead).slice(0, 3);
    for (const n of three) await $('.bowl').nth(n - 1).tap();
    await $(`[data-answer=yes][data-run="${id}"]`).tap();
    await says('Nobody can say yet whether that was done', 12_000);
    await p.evaluate(() => scrollTo(0, 0));
    await shot('unsure');
    for (const n of three) await until('Mend', () => $('.mend').nth(n - 1).isVisible()), await $('.mend').nth(n - 1).tap();
    await until('a leader', async () => /Nothing lost/.test(await $('#truth').innerText()));

    // The address goes on to work when the page is loaded again.
    await p.reload();
    await sign('The real cluster');

    // Another `kin lab` has another key. The old page has to notice, whether it looked at the cluster meanwhile or not.
    await again();
    await follow();
    await acts();
    await $('#sign button').tap();
    await sign('A simulation');
    await again();
    await $('#sign button').tap();
    await follow();
    await acts();

    // Two looks for a cluster while `kin lab` says nothing: the first one is given up, and must not end the second.
    await $('#sign button').tap();
    await sign('A simulation');
    cluster.server.kill('SIGSTOP');
    await $('#sign button').tap();
    await pause(1500);
    await $('#sign button').tap();
    cluster.server.kill('SIGCONT');
    await sign('The real cluster');
    await p.waitForTimeout(9000);
    assert.equal(await $('#when').innerText(), 'Live');

    cluster.kin('down');
    await until('a word for it', async () => /^5 of 5 stopped\.\s*Nobody leads\.$/.test((await $('#truth').innerText()).trim()), 6000);
    await pause(1500);
    await shot('down');
    cluster.kin('up');
    assert.deepEqual(wrong, []);
    console.log('ok      trouble');
  } catch (why) {
    process.exitCode = 1;
    console.log(`FAILED  trouble: ${why.stack}\n${wrong.join('\n')}\nThe page says: ${await words().catch(() => '')}`);
    await shot('FAILED');
  } finally {
    await context.close();
    cluster.end();
  }
}

try {
  const base = 21_000 + Math.floor(Math.random() * 6_000);
  await Promise.all([...[[390, 844], [1280, 800]].filter(([w]) => String(w).match(only)).map(([w, h], i) => visit(w, h, base + 20 * i)), ...('trouble'.match(only) ? [trouble(base + 40)] : [])]);
} finally {
  await browser.close();
}
