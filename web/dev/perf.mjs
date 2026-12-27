// Frame times while a phone would work hardest: node dev/perf.mjs page.html [throttle]. Needs PLAYWRIGHT.
import { execSync } from 'node:child_process';
import { createRequire } from 'node:module';
import { resolve } from 'node:path';

const { chromium } = createRequire(import.meta.url)(process.env.PLAYWRIGHT);
const [page, throttle = '4'] = process.argv.slice(2);
const executablePath = execSync('ls ~/.cache/ms-playwright/chromium_headless_shell-*/*/chrome-headless-shell').toString().trim().split('\n').at(-1);
const browser = await chromium.launch({ executablePath, args: ['--use-angle=gl-egl', '--enable-gpu', '--ignore-gpu-blocklist'] });
try {
  const context = await browser.newContext({ viewport: { width: 390, height: 844 }, deviceScaleFactor: 2.6, hasTouch: true, isMobile: true });
  const p = await context.newPage();
  p.on('pageerror', e => console.log('ERROR', e.stack));
  await p.goto(`file://${resolve(page)}?skip`);
  await p.waitForTimeout(1000);
  console.log(await p.evaluate(() => { const gl = document.createElement('canvas').getContext('webgl2'), x = gl.getExtension('WEBGL_debug_renderer_info'); return gl.getParameter(x.UNMASKED_RENDERER_WEBGL); }), `| CPU slowed ${throttle} times`);
  await (await context.newCDPSession(p)).send('Emulation.setCPUThrottlingRate', { rate: Number(throttle) });
  await p.waitForTimeout(4000);
  const measure = async (name, ms, act) => {
    await p.evaluate(() => { const f = (window.frames_ = []); let last = performance.now(); const id = (window.run_ = {}); (function tick(t) { if (window.run_ !== id) return; if (t > last) f.push(t - last); last = t; requestAnimationFrame(tick); })(last); });
    await act();
    await p.waitForTimeout(ms);
    const f = (await p.evaluate(() => { window.run_ = null; return window.frames_; })).slice(1).sort((a, b) => a - b), at = q => f[Math.min(f.length - 1, Math.floor(f.length * q))].toFixed(1);
    console.log(`${name.padEnd(14)} ${String(f.length).padStart(4)} frames  median ${at(0.5)}  p95 ${at(0.95)}  p99 ${at(0.99)}  worst ${f.at(-1).toFixed(1)} ms  over 50 ms: ${f.filter(x => x > 50).length}`);
  };
  const tap = n => p.evaluate(n => document.querySelectorAll('.bowl')[n].click(), n);
  await measure('rest', 5000, async () => {});
  for (const n of [0, 1]) {
    await measure(`tap, break ${n + 1}`, 1800, () => tap(n));
    await measure(`mend ${n + 1}`, 4200, () => tap(n));
    await p.waitForTimeout(2500);
  }
  await measure('cut', 2500, () => p.evaluate(() => { const c = document.getElementById('doCut'); c.click(); c.click(); }));
  await measure('join', 2000, () => p.evaluate(() => document.getElementById('doCut').click()));
  await measure('drag time', 2500, async () => {
    const b = await p.locator('#line').boundingBox();
    await p.mouse.move(b.x + 200, b.y + 20);
    await p.mouse.down();
    await p.mouse.move(b.x + 60, b.y + 20, { steps: 60 });
    await p.mouse.up();
  });
} finally {
  await browser.close();
}
