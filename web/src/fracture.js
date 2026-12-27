// How a bowl breaks and how its pieces fly.
//
// A bowl is the unit disc seen from above; `hgt` in the shaders lifts it to a bowl. One crash makes one pattern:
// cracks run from the point of impact to the lip, cross cracks join them, and a few chips spring off. Pieces move
// along closed curves of time, so a fall can be played, stopped, and run backwards.
import { TAU, clamp01, seeded } from './maths.js';

const RIM = 144;
/** After this many repairs the pattern repeats: more lines would hide the painting. */
export const MAX_SEAMS = 8;
/** Most pieces (with chips) a shader has to take. */
export const MAX_PIECES = 26;

/** Seconds. The crack shows at once, the pieces wait, burst, and lie still at SETTLED; the ink runs on until FALL. */
export const HOLD = 0.1;
export const SETTLED = 0.9;
export const FALL = 1.6;

const wrap = a => ((a % TAU) + TAU) % TAU;

/** The lip: a circle turned by hand. */
function lip(i) {
  const a = (i / RIM) * TAU;
  const r = 1 + 0.0035 * Math.sin(a * 3 + 1) + 0.002 * Math.sin(a * 7);
  return { x: Math.cos(a) * r, y: Math.sin(a) * r };
}

/** A jagged line from p to q, both included. */
function jagged(p, q, roughness, rnd) {
  let points = [p, q];
  let amp = roughness * Math.hypot(q.x - p.x, q.y - p.y);
  const bow = (rnd() - 0.5) * 1.5;
  for (let depth = 0; depth < 4; depth++) {
    const next = [points[0]];
    for (let i = 1; i < points.length; i++) {
      const a = points[i - 1], b = points[i];
      const dx = b.x - a.x, dy = b.y - a.y, l = Math.hypot(dx, dy) || 1;
      const off = amp * (depth ? (rnd() - 0.5) * 2 : bow);
      const m = { x: (a.x + b.x) / 2 - (dy / l) * off, y: (a.y + b.y) / 2 + (dx / l) * off };
      const r = Math.hypot(m.x, m.y);
      if (r > 0.985) { m.x *= 0.985 / r; m.y *= 0.985 / r; }
      next.push(m, b);
    }
    points = next;
    amp *= 0.47;
  }
  return points;
}

/** Cuts a polygon along `line`, whose ends are two of its corners. */
function split(poly, line) {
  const a = poly.indexOf(line[0]), b = poly.indexOf(line.at(-1));
  const walk = (from, to) => {
    const out = [];
    for (let i = from; ; i = (i + 1) % poly.length) {
      out.push(poly[i]);
      if (i === to) return out;
    }
  };
  const inner = line.slice(1, -1);
  return [[...walk(a, b), ...inner.toReversed()], [...walk(b, a), ...inner]];
}

const area = P => P.reduce((s, a, i) => { const b = P[(i + 1) % P.length]; return s + a.x * b.y - b.x * a.y; }, 0) / 2;

function centroid(P) {
  let x = 0, y = 0;
  const A = area(P);
  P.forEach((a, i) => {
    const b = P[(i + 1) % P.length], w = a.x * b.y - b.x * a.y;
    x += (a.x + b.x) * w;
    y += (a.y + b.y) * w;
  });
  return { x: x / (6 * A), y: y / (6 * A) };
}

const gapTo = (lines, p) => Math.min(9, ...lines.flat().map(q => Math.hypot(p.x - q.x, p.y - q.y)));

const patterns = new Map();

/** Pattern of crash number `k` (1, 2, ...) of bowl `node`. Kept: it is asked for every frame. */
export function fracture(node, k) {
  k = ((k - 1) % MAX_SEAMS) + 1;
  const key = node * 16 + k;
  if (!patterns.has(key)) patterns.set(key, shatter(node, k));
  return patterns.get(key);
}

function shatter(node, k) {
  const rnd = seeded(node * 7919 + k * 104729 + 11);
  const rim = Array.from({ length: RIM }, (_, i) => lip(i));
  const at = a => rim[Math.round((wrap(a) / TAU) * RIM) % RIM];

  // The new crack goes where the old ones are not.
  const old = [];
  for (let j = 1; j < k; j++) old.push(...fracture(node, j).lines.filter(l => l.main).map(l => l.points));
  let best = null;
  for (let i = 0; i < 40; i++) {
    // A chord of the bowl through the point of impact, a little crooked.
    const a = rnd() * TAU, rho = 0.14 + rnd() * 0.46, wide = Math.acos(rho), hit = { x: Math.cos(a) * rho, y: Math.sin(a) * rho };
    const ends = [a - wide - rnd() * 0.4, a + wide + rnd() * 0.4];
    const probe = ends.map(at).flatMap(e => [0, 0.35, 0.7, 1].map(t => ({ x: hit.x + (e.x - hit.x) * t, y: hit.y + (e.y - hit.y) * t })));
    const room = probe.reduce((s, p) => s + Math.min(0.5, gapTo(old, p)), 0);
    if (!best || room > best.room) best = { hit, ends, room };
  }

  // Cracks from the impact to the lip: the main line, lip to lip, and four more in the wide spaces beside it.
  const { hit, ends } = best, rays = ends.slice();
  const fill = (from, to, n) => { for (let i = 1; i <= n; i++) rays.push(from + (wrap(to - from) * (i + (rnd() - 0.5) * 0.45)) / (n + 1)); };
  const short = wrap(ends[1] - ends[0]) < 2.4 ? 1 : 2;
  fill(ends[0], ends[1], short);
  fill(ends[1], ends[0], 4 - short);
  const lines = rays.map((angle, i) => ({ angle: wrap(angle), main: i < 2, points: jagged(hit, at(angle), i < 2 ? 0.12 : 0.1, rnd) }));
  const order = lines.toSorted((p, q) => p.angle - q.angle);

  // Wedges between neighbouring cracks, each cut across, the three widest outer parts cut once more.
  const outer = [], pieces = [];
  order.forEach((ray, i) => {
    const next = order[(i + 1) % order.length];
    const from = rim.indexOf(ray.points.at(-1)), arc = [];
    for (let j = (from + 1) % RIM; rim[j] !== next.points.at(-1); j = (j + 1) % RIM) arc.push(rim[j]);
    const wedge = [...ray.points, ...arc, ...next.points.slice(1).toReversed()];
    const p = ray.points[6 + Math.floor(rnd() * 4)], q = next.points[6 + Math.floor(rnd() * 4)];
    const across = jagged(p, q, 0.09, rnd);
    lines.push({ main: false, points: across, fine: true });
    for (const part of split(wedge, across)) {
      if (part.includes(hit)) pieces.push(part);
      else outer.push({ part, across, arc });
    }
  });
  outer.sort((x, y) => y.arc.length - x.arc.length).forEach(({ part, across, arc }, i) => {
    if (i > 2 || arc.length < 12) return void pieces.push(part);
    const along = jagged(across[7 + Math.floor(rnd() * 3)], arc[Math.floor(arc.length * (0.38 + rnd() * 0.24))], 0.08, rnd);
    lines.push({ main: false, points: along, fine: true });
    pieces.push(...split(part, along));
  });

  const chips = [];
  const spots = lines.flatMap(l => [l.points[4], l.points[11]]).toSorted(() => rnd() - 0.5);
  for (const spot of [hit, ...spots]) {
    if (pieces.length + chips.length === MAX_PIECES || chips.length === 10) break;
    const n = 3 + Math.floor(rnd() * 3), turn = rnd() * TAU, size = 0.035 + rnd() * 0.05;
    const chip = Array.from({ length: n }, (_, i) => {
      const b = turn + (i / n) * TAU, r = size * (0.5 + rnd());
      return { x: spot.x + Math.cos(b) * r, y: spot.y + Math.sin(b) * r };
    });
    if (chip.every(p => Math.hypot(p.x, p.y) < 0.97)) chips.push(chip);
  }

  const shards = [...pieces.map(p => fling(p, hit, false, rnd)), ...chips.map(p => fling(p, hit, true, rnd))];
  // Three pieces are thrown up towards the viewer, turn in the air and land across their neighbours.
  const whole = shards.filter(s => !s.chip && s.area > 0.09 && s.area < 0.42 && Math.hypot(s.c.x, s.c.y) > 0.35);
  whole.toSorted(() => rnd() - 0.5).slice(0, 3).forEach((s, i) => {
    const side = i % 2 ? 1 : -1, l = Math.hypot(s.c.x, s.c.y);
    Object.assign(s, { hero: true, fly: 1.15 + rnd() * 0.2, spin: side * (0.6 + rnd() * 0.8), lands: SETTLED - HOLD, lag: 0, bed: 0.16 + i * 0.05 });
    s.go = { x: (-s.c.y / l) * side * 0.36 + s.c.x * 0.1, y: (s.c.x / l) * side * 0.36 + s.c.y * 0.1 };
  });
  for (const s of shards) keepNear(s);
  return { hit, lines, shards, pieces: pieces.length };
}

/** The flight of one piece: where it goes, how high, how it turns. */
function fling(poly, hit, chip, rnd) {
  if (area(poly) < 0) poly = poly.toReversed();
  const c = centroid(poly), size = area(poly);
  const out = { x: c.x - hit.x * 0.6, y: c.y - hit.y * 0.6 };
  const l = Math.hypot(out.x, out.y) || 1;
  const far = chip ? 0.35 + rnd() * 0.8 : 0.15 + rnd() * 0.17 + 0.025 / (size + 0.12);
  const a = chip ? rnd() * TAU : Math.atan2(out.y, out.x) + (rnd() - 0.5) * 0.7;
  return {
    poly, c, chip, area: size, hero: false,
    go: { x: Math.cos(a) * far * Math.min(1, l * 2.2 + 0.25), y: Math.sin(a) * far * Math.min(1, l * 2.2 + 0.25) },
    axis: Math.atan2(out.y, out.x) + Math.PI / 2 + (rnd() - 0.5) * 0.9,
    spin: (rnd() - 0.5) * (chip ? 5 : 1.5),
    lean: chip ? 0.3 : 0.12 + rnd() * 0.3,
    fly: chip ? 0.5 + rnd() * 0.6 : 0.16 + rnd() * 0.3,
    lands: (chip ? 0.35 : 0.4) + rnd() * 0.3,
    lag: rnd() * 0.05,
    bed: 0,
  };
}

/** Shortens the way until the piece lies within 1.3 bowl radii. */
function keepNear(s) {
  const cos = Math.cos(s.spin), sin = Math.sin(s.spin);
  for (let i = 0; i < 12; i++) {
    const reach = Math.max(...s.poly.map(p => {
      const x = p.x - s.c.x, y = p.y - s.c.y;
      return Math.hypot(s.c.x + s.go.x + x * cos - y * sin, s.c.y + s.go.y + x * sin + y * cos);
    }));
    if (reach <= 1.3) return;
    s.go.x *= 0.85;
    s.go.y *= 0.85;
    if (i > 6) s.go.x -= s.c.x * 0.03, s.go.y -= s.c.y * 0.03;
  }
}

/** `t` seconds after the crack: how far along its way a piece is, and how high. */
export function flight(s, t) {
  const u = clamp01((t - HOLD - s.lag) / (s.lands - s.lag));
  const hop = u < 0.8 ? s.fly * 4 * (u / 0.8) * (1 - u / 0.8) : s.fly * 0.28 * ((u - 0.8) / 0.2) * (1 - (u - 0.8) / 0.2);
  const way = 1 - (1 - Math.min(1, u / 0.92)) ** 2.4;
  return { way, turn: way, air: hop, tumble: Math.sin(Math.PI * Math.min(1, u / 0.8)) * Math.min(1, s.fly) };
}

/** Sliding home, `h` from 0 (lying broken) to 1 (whole). */
function homing(s, h) {
  const start = s.chip ? 0 : s.lag * 6, u = clamp01((h - start) / (1 - start));
  const back = u * u * u * (u * (u * 6 - 15) + 10);
  return { way: 1 - back, turn: 1 - back, air: Math.sin(Math.PI * back) * (s.hero ? 0.3 : 0.06), tumble: 0 };
}

const OUT = { turn: new Float32Array(MAX_PIECES * 9), centre: new Float32Array(MAX_PIECES * 4), move: new Float32Array(MAX_PIECES * 4), top: 0 };

/** Fills the arrays the shaders take. `t`: seconds since the crack, `home`: 0..1 of the way back. */
export function poses(pattern, t, home) {
  OUT.top = 0;
  pattern.shards.forEach((s, i) => {
    const f = home > 0 ? homing(s, home) : flight(s, t);
    const a = s.spin * f.turn, tilt = s.lean * f.way + f.tumble * (s.chip ? 1.6 : 0.75);
    const c = Math.cos(a), n = Math.sin(a), ax = Math.cos(s.axis), ay = Math.sin(s.axis);
    const C = Math.cos(tilt), S = Math.sin(tilt), q = 1 - C;
    const lean = [[C + ax * ax * q, ax * ay * q, ay * S], [ax * ay * q, C + ay * ay * q, -ax * S], [-ay * S, ax * S, C]];
    const spin = [[c, n, 0], [-n, c, 0], [0, 0, 1]];
    for (let col = 0; col < 3; col++) for (let row = 0; row < 3; row++) {
      OUT.turn[i * 9 + col * 3 + row] = lean[row][0] * spin[col][0] + lean[row][1] * spin[col][1] + lean[row][2] * spin[col][2];
    }
    const r = Math.hypot(s.c.x, s.c.y), high = 0.6 * r ** 2.5;
    OUT.centre.set([s.c.x, s.c.y, high, s.chip ? 1 : 0], i * 4);
    // A fallen piece rests on the table, not at the height it had in the wall.
    const drop = (0.13 - high * 0.8 + s.bed) * f.way - (s.chip ? 0.03 : 0);
    OUT.move.set([s.go.x * f.way, s.go.y * f.way, drop + f.air, f.air], i * 4);
    OUT.top = Math.max(OUT.top, f.air);
  });
  return OUT;
}

/** Triangles of all pieces in one buffer: x, y, part (0 glaze, 1 upper and 2 lower edge of the raw wall), piece. */
export function mesh(shards) {
  const v = [];
  shards.forEach((s, id) => {
    const P = s.poly;
    P.forEach((a, i) => {
      const b = P[(i + 1) % P.length];
      v.push(a.x, a.y, 1, id, b.x, b.y, 1, id, b.x, b.y, 2, id, a.x, a.y, 1, id, b.x, b.y, 2, id, a.x, a.y, 2, id);
    });
    triangles(P, (...t) => t.forEach(p => v.push(p.x, p.y, 0, id)));
  });
  return new Float32Array(v);
}

/** The unbroken bowl, as rings. */
export function wholeBowl() {
  const v = [], RINGS = 26, at = (j, i) => {
    const p = lip(i % RIM), r = j / RINGS;
    v.push(p.x * r, p.y * r, 0, 0);
  };
  for (let j = 0; j < RINGS; j++) for (let i = 0; i < RIM; i += 2) {
    for (const [dj, di] of [[0, 0], [1, 0], [1, 2], [0, 0], [1, 2], [0, 2]]) at(j + dj, i + di);
  }
  return new Float32Array(v);
}

const cross = (a, b, c) => (b.x - a.x) * (c.y - a.y) - (b.y - a.y) * (c.x - a.x);

/** Even triangles inside an outline, small enough to follow the curve of the wall. Calls `put` for each. */
function triangles(outline, put) {
  // Any triangles at all: clip ears, best shaped first.
  const points = outline.slice(), opposite = new Map(), key = (a, b) => a * 4096 + b;
  const add = (a, b, c) => void opposite.set(key(a, b), c).set(key(b, c), a).set(key(c, a), b);
  const remove = (a, b, c) => [key(a, b), key(b, c), key(c, a)].forEach(k => opposite.delete(k));
  const left = outline.map((_, i) => i);
  while (left.length > 3) {
    let best = -1, score = -1;
    for (let i = 0; i < left.length; i++) {
      const [a, b, c] = [left.at(i - 1), left[i], left[(i + 1) % left.length]].map(j => points[j]), x = cross(a, b, c);
      const q = x / (Math.hypot(a.x - c.x, a.y - c.y) ** 2 + 0.02);
      if (x <= 1e-9 || q <= score) continue;
      const clear = left.every(j => { const p = points[j]; return p === a || p === b || p === c || cross(a, b, p) < 0 || cross(b, c, p) < 0 || cross(c, a, p) < 0; });
      if (clear) (score = q), (best = i);
    }
    if (best < 0) best = 0;
    add(left.at(best - 1), left[best], left[(best + 1) % left.length]);
    left.splice(best, 1);
  }
  add(...left);

  // Then turn the shared edge of two triangles wherever that makes them rounder (Delaunay).
  const legal = (a, b) => {
    const c = opposite.get(key(a, b)), d = opposite.get(key(b, a));
    if (c === undefined || d === undefined) return;
    const [A, B, C, D] = [a, b, c, d].map(i => points[i]);
    if (cross(A, D, C) < 1e-7 || cross(D, B, C) < 1e-7 || !inCircle(A, B, C, D)) return;
    remove(a, b, c);
    remove(b, a, d);
    add(a, d, c);
    add(d, b, c);
    [[a, d], [d, b], [b, c], [c, a]].forEach(e => legal(...e));
  };
  const all = () => [...opposite].map(([k, c]) => [Math.floor(k / 4096), k % 4096, c]).filter(([a, b, c]) => a < b && a < c);
  all().forEach(([a, b, c]) => [[a, b], [b, c], [c, a]].forEach(e => legal(...e)));

  const holding = p => {
    for (const [k, c] of opposite) {
      const a = Math.floor(k / 4096), b = k % 4096;
      if (a < b && a < c && cross(points[a], points[b], p) > 1e-4 && cross(points[b], points[c], p) > 1e-4 && cross(points[c], points[a], p) > 1e-4) return [a, b, c];
    }
    return null;
  };

  // And fill the inside with points on a honeycomb.
  const S = 0.1, [x0, x1, y0, y1] = ['x', 'y'].flatMap(k => [Math.min(...outline.map(p => p[k])), Math.max(...outline.map(p => p[k]))]);
  for (let y = y0, row = 0; y <= y1; y += S * 0.866, row++) for (let x = x0 + (row % 2) * S * 0.5; x <= x1; x += S) {
    const p = { x, y };
    if (outline.some(q => Math.hypot(q.x - x, q.y - y) < 0.045)) continue;
    const around = holding(p);
    if (!around) continue;
    const [a, b, c] = around, n = points.push(p) - 1;
    remove(a, b, c);
    [[a, b], [b, c], [c, a]].forEach(([i, j]) => add(i, j, n));
    [[a, b], [b, c], [c, a]].forEach(e => legal(...e));
  }
  for (const t of all()) put(...t.map(i => points[i]));
}

/** Does `d` lie in the circle through a, b, c (counter-clockwise)? */
function inCircle(a, b, c, d) {
  const [ax, ay, bx, by, cx, cy] = [a.x - d.x, a.y - d.y, b.x - d.x, b.y - d.y, c.x - d.x, c.y - d.y];
  const A = ax * ax + ay * ay, B = bx * bx + by * by, C = cx * cx + cy * cy;
  return ax * (by * C - B * cy) - ay * (bx * C - B * cx) + A * (bx * cy - by * cx) > 1e-9;
}
