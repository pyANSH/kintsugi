// Takes pictures of the page: node dev/shots.mjs page.html out-dir [name-filter]. Needs PLAYWRIGHT (path of playwright-core).
import { createRequire } from 'node:module';
import { execSync } from 'node:child_process';
import { mkdirSync } from 'node:fs';
import { resolve } from 'node:path';
import { SCENES } from './scenes.mjs';

const { chromium } = createRequire(import.meta.url)(process.env.PLAYWRIGHT);
const [page, out, only = ''] = process.argv.slice(2);
export const SHELL = execSync('ls ~/.cache/ms-playwright/chromium_headless_shell-*/*/chrome-headless-shell').toString().trim().split('\n').at(-1);
mkdirSync(out, { recursive: true });
const browser = await chromium.launch({ executablePath: SHELL, args: ['--use-angle=gl-egl', '--enable-gpu', '--ignore-gpu-blocklist', '--font-render-hinting=none'] });
const SIZES = { p: [390, 844, 2], s: [360, 740, 2], t: [720, 1000, 1.5], w: [1280, 800, 1.5] };
try {
  for (const { name, sizes, query = 'skip', dark, run, still, flat } of SCENES) {
    if (!name.match(only)) continue;
    for (const size of sizes) {
      const [width, height, deviceScaleFactor] = SIZES[size], phone = 'ps'.includes(size);
      const context = await browser.newContext({ viewport: { width, height }, deviceScaleFactor, hasTouch: phone, isMobile: phone, colorScheme: dark ? 'dark' : 'light', reducedMotion: still ? 'reduce' : 'no-preference' });
      const p = await context.newPage(), label = `${name}-${width}`;
      p.on('pageerror', e => console.log(label, 'ERROR', e.stack));
      p.on('console', m => m.type() !== 'log' && console.log(label, m.type(), m.text()));
      if (flat) await p.addInitScript(() => { const get = HTMLCanvasElement.prototype.getContext; HTMLCanvasElement.prototype.getContext = function (k, ...a) { return k === 'webgl2' ? null : get.call(this, k, ...a); }; });
      await p.goto(`file://${resolve(page)}?${query}`);
      await p.waitForTimeout(900);
      const shot = suffix => p.screenshot({ path: `${out}/${label}${suffix ? `-${suffix}` : ''}.png` });
      await run(p, shot);
      await context.close();
    }
  }
} finally {
  await browser.close();
}
