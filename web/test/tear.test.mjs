import assert from 'node:assert/strict';
import { test } from 'node:test';
import { Bowls } from '../src/bowls.js';
import { PLACES, sideOf } from '../src/tear.js';

const WORDS = [{ x: 18, y: 10, w: 118, h: 52 }, { x: 275, y: 15, w: 97, h: 36 }];
const SIZES = [[390, 426], [360, 373], [720, 560], [846, 678]];

/** Cuts the table between `few` and the rest, and gives the tear and where the bowls are. */
function cut(w, h, few, drawn = null) {
  const bowls = new Bowls(5), sides = [0, 1, 2, 3, 4].map(i => (few.includes(i) ? -1 : 1));
  bowls.layout(w, h, WORDS);
  bowls.drawn = drawn;
  bowls.cutAlong(sides);
  return { bowls, sides, tear: bowls.tear };
}
/** How far a point lies from the tear, along its normal. */
function above({ at, normal: [nx, ny], span, curve }, p) {
  const x = p.x - at[0], y = p.y - at[1], u = ((-ny * x + nx * y) / span + 0.5) * (PLACES - 1), i = Math.max(0, Math.min(PLACES - 2, Math.floor(u)));
  return nx * x + ny * y - (curve[i] + (curve[i + 1] - curve[i]) * (u - i));
}

const beside = few => few.length < 2 || [1, 4].includes(Math.abs(few[0] - few[1]));

test('every split leaves every bowl on its side, and whole if neighbours stay together', () => {
  for (const [w, h] of SIZES) for (let mask = 1; mask < 31; mask++) {
    const few = [0, 1, 2, 3, 4].filter(i => mask & (1 << i));
    if (few.length > 2) continue;
    const { bowls, sides, tear } = cut(w, h, few), name = `${w}x${h}, ${few}`;
    bowls.homes.forEach((p, i) => {
      assert.equal(Math.sign(above(tear, p)), sides[i], `${name}: bowl ${i} is on the wrong side`);
      for (let a = 0; beside(few) && a < 6.28; a += 0.4) {
        const edge = { x: p.x + Math.cos(a) * bowls.r * 0.93, y: p.y + Math.sin(a) * bowls.r * 0.93 };
        assert.equal(Math.sign(above(tear, edge)), sides[i], `${name}: the tear goes through bowl ${i}`);
      }
    });
  }
});

test('a tear between neighbours is no staircase', () => {
  for (const [w, h] of SIZES) for (const few of [[0], [1], [2], [3], [4], [0, 1], [1, 2], [2, 3], [3, 4], [4, 0]]) {
    const { tear } = cut(w, h, few), step = tear.span / (PLACES - 1);
    const steepest = Math.max(...tear.curve.slice(1).map((c, i) => Math.abs(c - tear.curve[i]) / step));
    assert.ok(steepest < 4, `${w}x${h}, ${few}: slope ${steepest.toFixed(1)}`);
  }
});

test('a drawn line decides the sides', () => {
  const path = [{ x: 0, y: 200 }, { x: 100, y: 230 }, { x: 390, y: 180 }];
  assert.equal(sideOf(path, { x: 200, y: 20 }), -sideOf(path, { x: 200, y: 400 }));
  assert.equal(sideOf(path, { x: 100, y: 222 }), sideOf(path, { x: 200, y: 20 }));
});
