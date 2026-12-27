// What the page tests share: a browser, a host that shows the page in a sandboxed frame which may load nothing, and a
// visitor with real touches. Needs PLAYWRIGHT (path of playwright-core) and its browser:
// npm install playwright-core && npx playwright-core install chromium-headless-shell
import { execSync } from 'node:child_process';
import { createServer } from 'node:http';
import { createRequire } from 'node:module';

const { chromium } = createRequire(import.meta.url)(process.env.PLAYWRIGHT);
const executablePath = execSync('ls ~/.cache/ms-playwright/chromium_headless_shell-*/*/chrome-headless-shell').toString().trim().split('\n').at(-1);
export const launch = (args = ['--use-angle=gl-egl', '--enable-gpu', '--ignore-gpu-blocklist']) => chromium.launch({ executablePath, args: [...args, '--font-render-hinting=none'] });

// `noworker`: a host that allows no workers.
const csp = q => `default-src 'none'; script-src 'unsafe-inline' 'wasm-unsafe-eval'; worker-src ${q.includes('noworker') ? "'none'" : 'blob:'}; style-src 'unsafe-inline'; font-src data:; img-src data: blob:; connect-src 'none'`;
/** Serves pages by name: `/?name&query` shows `pages[name]`, or else `pages.page`. `foreign` lists what else was asked for. */
export function host(pages) {
  const foreign = [], server = createServer(({ url }, reply) => {
    reply.setHeader('content-type', 'text/html');
    if (url.startsWith('/page')) reply.setHeader('content-security-policy', csp(url)), reply.end(pages[url.match(/\?(\w*)/)?.[1]] ?? pages.page);
    else if (url.startsWith('/?')) reply.end(`<!doctype html><meta name="viewport" content="width=device-width"><body style="margin:0"><iframe sandbox="allow-scripts" src="/page${url.slice(1)}" style="border:0;display:block;width:100vw;height:100vh"></iframe>`);
    else foreign.push(url), reply.writeHead(404).end();
  }).listen(0);
  return { foreign, close: () => server.close(), url: query => `http://localhost:${server.address().port}/?${query}` };
}

/** What a visitor can do and see. */
export class Visit {
  constructor(p, frame, touch, shot) { Object.assign(this, { p, frame, touch, shot }); }
  $(selector) { return this.frame.locator(selector); }
  wait(ms) { return this.p.waitForTimeout(ms); }
  /** Playwright's own tap is a real touch where the browser has a touch screen. */
  press(what) { return (typeof what === 'string' ? this.$(what) : what)[this.touch ? 'tap' : 'click'](); }
  async words() { return (await this.$('#words').innerText()).replace(/\s*\n+\s*/g, ' '); }
  async until(what, test, ms = 20_000) {
    const end = Date.now() + ms;
    while (!(await test())) {
      if (Date.now() > end) throw new Error(`waited in vain: ${what}. The page says: ${await this.words()}`);
      await this.wait(120);
    }
  }
  says(text, ms) { return this.until(`"${text}"`, async () => (await this.words()).includes(text), ms); }
  role(n) { return this.$('.bowl').nth(n - 1).getAttribute('aria-label'); }
  async leader() {
    let n = 0;
    await this.until('a leader', async () => { for (n = 5; n && !/ leads/.test(await this.role(n)); ) n--; return n; });
    return n;
  }
  async mend(n) {
    await this.until(`bowl ${n} in pieces`, () => this.$('.mend').nth(n - 1).isVisible());
    await this.press(this.$('.mend').nth(n - 1));
    await this.until(`bowl ${n} whole`, async () => !/broken/.test(await this.role(n)));
  }
  /** Draws with the finger through points given as parts of an element. */
  async draw(selector, points, hold = async () => {}) {
    const box = await this.$(selector).boundingBox(), at = points.map(([x, y]) => ({ x: box.x + box.width * x, y: box.y + box.height * y }));
    const path = at.flatMap((b, i) => (i ? Array.from({ length: 10 }, (_, k) => ({ x: at[i - 1].x + ((b.x - at[i - 1].x) * (k + 1)) / 10, y: at[i - 1].y + ((b.y - at[i - 1].y) * (k + 1)) / 10 })) : [b]));
    this.cdp ??= await this.p.context().newCDPSession(this.p);
    const send = (type, p) => (this.touch ? this.cdp.send('Input.dispatchTouchEvent', { type: { down: 'touchStart', move: 'touchMove', up: 'touchEnd' }[type], touchPoints: type === 'up' ? [] : [p] }) : type === 'move' ? this.p.mouse.move(p.x, p.y) : this.p.mouse[type]());
    if (!this.touch) await this.p.mouse.move(path[0].x, path[0].y);
    await send('down', path[0]);
    for (const p of path.slice(1)) {
      await send('move', p);
      await this.wait(16);
    }
    await hold();
    await send('up');
  }
  async time() { return Number(await this.$('#line').getAttribute('aria-valuenow')); }
}
