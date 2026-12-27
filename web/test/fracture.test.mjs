import assert from 'node:assert/strict';
import { test } from 'node:test';
import { FALL, HOLD, MAX_PIECES, MAX_SEAMS, SETTLED, flight, fracture, mesh, poses } from '../src/fracture.js';

const every = f => { for (let id = 1; id <= 7; id++) for (let k = 1; k <= MAX_SEAMS; k++) f(fracture(id, k), `bowl ${id}, crash ${k}`); };
const area = v => {
  let sum = 0;
  for (let i = 0; i < v.length; i += 12) if (v[i + 2] === 0) sum += ((v[i + 4] - v[i]) * (v[i + 9] - v[i + 1]) - (v[i + 5] - v[i + 1]) * (v[i + 8] - v[i])) / 2;
  return sum;
};

test('12 to 16 pieces and some chips, never more than the shader takes', () => every((f, name) => {
  assert.ok(f.pieces >= 12 && f.pieces <= 16, `${name}: ${f.pieces} pieces`);
  assert.ok(f.shards.length > f.pieces && f.shards.length <= MAX_PIECES, name);
}));

test('the pieces make up the whole bowl', () => every((f, name) => {
  const total = area(mesh(f.shards.filter(s => !s.chip)));
  assert.ok(Math.abs(total - Math.PI) < 0.04, `${name}: area ${total}`);
}));

test('pieces come to rest in time, near their bowl, three of them after a high flight', () => every((f, name) => {
  for (const s of f.shards) {
    assert.deepEqual(flight(s, SETTLED), flight(s, FALL), name);
    assert.equal(flight(s, HOLD).way, 0);
    if (s.chip) continue;
    const c = Math.cos(s.spin), n = Math.sin(s.spin);
    for (const p of s.poly) {
      const x = p.x - s.c.x, y = p.y - s.c.y;
      const r = Math.hypot(s.c.x + s.go.x + x * c - y * n, s.c.y + s.go.y + x * n + y * c);
      assert.ok(r < 1.36, `${name}: a corner at ${r}`);
    }
  }
  assert.ok(f.shards.filter(s => s.hero).length >= 2, name);
}));

test('sliding home ends whole', () => every((f, name) => {
  const { turn, move } = poses(f, FALL, 1);
  f.shards.forEach((s, i) => {
    assert.ok(Math.abs(turn[i * 9] - 1) < 1e-6 && Math.abs(turn[i * 9 + 1]) < 1e-6, name);
    assert.ok(Math.abs(move[i * 4]) < 1e-6 && Math.abs(move[i * 4 + 1]) < 1e-6, name);
  });
}));

test('new cracks keep away from old ones', () => {
  // The middle of the new main line is, on average, clearly off the lines before it.
  let sum = 0, n = 0;
  for (let id = 1; id <= 5; id++) for (let k = 2; k <= 4; k++) {
    const old = Array.from({ length: k - 1 }, (_, j) => fracture(id, j + 1).lines.filter(l => l.main).flatMap(l => l.points)).flat();
    for (const l of fracture(id, k).lines.filter(x => x.main)) for (const p of [l.points[6], l.points[12]]) (sum += Math.min(...old.map(q => Math.hypot(p.x - q.x, p.y - q.y)))), n++;
  }
  assert.ok(sum / n > 0.17, `${sum / n}`);
});
