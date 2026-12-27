const wait = (p, ms) => p.waitForTimeout(ms);
const bowl = (p, n) => p.locator('.bowl').nth(n - 1).click({ position: { x: 50, y: 20 } });
const leader = p => p.locator('.tag', { hasText: 'leads' }).first().innerText().then(t => parseInt(t, 10));
const breakLeader = async p => { const n = await leader(p); await bowl(p, n); return n; };
const mend = (p, n) => p.locator('.mend').nth(n - 1).click();
const draw = async (p, path) => {
  const b = await p.locator('#plate').boundingBox(), at = ([x, y]) => [b.x + b.width * x, b.y + b.height * y];
  await p.mouse.move(...at(path[0]));
  await p.mouse.down();
  for (const q of path.slice(1)) await p.mouse.move(...at(q), { steps: 8 });
};

export const SCENES = [
  { name: 'calm', sizes: ['p', 's', 't', 'w'], query: '', run: async (p, shot) => { await shot(); await wait(p, 3200); await shot('tap'); } },
  { name: 'break', sizes: ['p', 'w'], run: async (p, shot) => { await breakLeader(p); for (const t of [60, 160, 260, 380, 700, 1700]) { await wait(p, t > 1000 ? 1300 : 90); await shot(`${t}`); } } },
  { name: 'mend', sizes: ['p'], run: async (p, shot) => { const n = await breakLeader(p); await wait(p, 4500); await mend(p, n); for (let i = 0; i < 9; i++) { await wait(p, 330); await shot(`${i}`); } await wait(p, 2500); await shot('done'); } },
  { name: 'cut', sizes: ['p', 's', 't', 'w'], run: async (p, shot) => { await draw(p, [[0.02, 0.62], [0.35, 0.55], [0.6, 0.45], [0.97, 0.3]]); await shot('drawing'); await p.mouse.up(); await wait(p, 5500); await shot(); } },
  { name: 'night', sizes: ['p', 'w'], dark: true, run: async (p, shot) => { await shot(); const n = await breakLeader(p); await wait(p, 5200); await shot('broken'); await mend(p, n); await wait(p, 4600); await draw(p, [[0.05, 0.5], [0.95, 0.5]]); await p.mouse.up(); await wait(p, 2500); await shot('cut'); } },
  { name: 'tour', sizes: ['p'], query: '', run: async (p, shot) => {
    await wait(p, 2400); await shot('1-tap'); await bowl(p, 2); await wait(p, 1700); await shot('2-mend'); await mend(p, 2); await wait(p, 5000); await shot('3-leader');
    const n = await breakLeader(p); await wait(p, 5500); await shot('4-chosen'); if (await p.locator('.mend').nth(n - 1).isVisible()) await mend(p, n); await wait(p, 6000); await shot('5-cut'); await p.locator('#doCut').click(); await wait(p, 300); await shot('6-arm'); await p.locator('#doCut').click(); await wait(p, 1800); await shot('7-done'); } },
  { name: 'many', sizes: ['p', 'w'], run: async (p, shot) => {
    for (let k = 1; k <= 10; k++) { await bowl(p, 2); await wait(p, 250); await p.locator('.bowl').nth(1).press('Enter'); await wait(p, 5000); if ([1, 2, 3, 5, 8, 10].includes(k)) await shot(`${k}`); } } },
  { name: 'time', sizes: ['p', 'w'], run: async (p, shot) => {
    await bowl(p, 2); await wait(p, 3000); await mend(p, 2); await wait(p, 5500); await bowl(p, 4); await wait(p, 4000);
    const b = await p.locator('#line').boundingBox(), y = b.y + b.height * 0.35, at = f => b.x + 20 + (b.width - 40) * f; await p.mouse.move(at(0.5), y); await p.mouse.down(); await p.mouse.move(at(0.3), y, { steps: 12 }); await wait(p, 350); await shot('drag'); await wait(p, 1500); await p.mouse.up(); await wait(p, 300); await shot('past');
    await bowl(p, 1); await wait(p, 1500); await shot('second'); await wait(p, 6000); await shot('grown'); } },
  { name: 'bugs', sizes: ['p', 'w'], run: async (p, shot) => { await p.locator('#doBug').click(); await wait(p, 700); await shot('list'); } },
  ...[0, 1, 2, 3].map(i => ({ name: `bug${i}`, sizes: i ? ['p'] : ['p', 'w'], run: async (p, shot) => {
    await p.locator('#doBug').click(); await p.locator('[data-plant]').nth(i).click(); await wait(p, 900); await shot('planted'); await p.locator('[data-do=try]').click(); await wait(p, 1500); await shot('trying');
    try { await p.locator('[data-do=moment]').waitFor({ timeout: 100_000 }); } catch { await shot('MISSED'); console.log('bug', i, 'did not break within 100 s'); return; }
    await wait(p, 600); await shot('caught'); await p.locator('[data-do=moment]').click(); await wait(p, 2500); await shot('moment'); await p.locator('[data-do=moment]').waitFor({ timeout: 30_000 }); await shot('again'); } })),
  { name: 'share', sizes: ['p'], run: async (p, shot) => {
    await bowl(p, 3); await wait(p, 2500); await p.locator('#share').click(); await wait(p, 900); await shot('open'); const text = await p.locator('#out').inputValue(); console.log('share text', text.length, 'characters'); await p.locator('[data-copy]').click(); await wait(p, 200); console.log('copy says', await p.locator('#shareNote').innerText());
    await p.locator('#in').fill(text); await p.locator('[data-replay]').click(); await wait(p, 2500); await shot('replay'); } },
  { name: 'page', sizes: ['p', 'w'], run: async (p, shot) => { await wait(p, 4000); for (const [i, y] of [600, 1200, 1800].entries()) { await p.evaluate(y => { scrollTo(0, y); document.querySelector('#leaf').scrollTop = y; }, y); await wait(p, 200); await shot(`${i}`); } } },
  { name: 'flat', sizes: ['p', 'w'], flat: true, run: async (p, shot) => { await shot(); const n = await breakLeader(p); await wait(p, 330); await shot('burst'); await wait(p, 4600); await shot('broken'); await mend(p, n); await wait(p, 5000); await draw(p, [[0.02, 0.62], [0.97, 0.3]]); await p.mouse.up(); await wait(p, 2500); await shot('cut'); } },
  { name: 'still', sizes: ['p'], still: true, run: async (p, shot) => { const n = await breakLeader(p); await wait(p, 5000); await shot('broken'); await mend(p, n); await wait(p, 700); await shot('mended'); } },
];
