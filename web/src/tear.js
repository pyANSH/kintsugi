// Where the table tears when the network is cut.
//
// A tear is a curve over a straight chord: `curve[i]` is the distance from the chord, along `normal`, at 33 even
// places. It behaves like a rubber band: it takes the shortest way that leaves every bowl on its own side.
export const PLACES = 33;

export const noTear = () => ({ at: [0, 0], normal: [0, 1], span: 1, curve: new Float32Array(PLACES), gap: 0 });

/**
 * `discs`: [{x, y, r, side}], what has to stay whole. `side` is 1 or -1, or 0 when either will do (words).
 * `drawn`: the way a finger took, or null. `blocked` says how far it had to go through something, in pixels.
 */
export function findTear(w, h, discs, drawn) {
  const words = [...new Set(discs.filter(d => !d.side).map(d => d.group))];
  let best = null;
  for (const angle of drawn ? [chordOf(drawn)] : Array.from({ length: 24 }, (_, i) => (i / 24) * Math.PI * 2)) {
    for (let mask = 0; mask < 1 << words.length; mask++) {
      const sided = discs.map(d => (d.side ? d : { ...d, side: (mask >> words.indexOf(d.group)) & 1 ? 1 : -1 }));
      const t = band(w, h, sided, angle, drawn);
      if (!best || t.cost < best.cost) best = t;
    }
  }
  return best;
}

const chordOf = path => {
  const a = path[0], b = path.at(-1);
  return Math.atan2(b.y - a.y, b.x - a.x) + Math.PI / 2;
};

function band(w, h, discs, angle, drawn) {
  const normal = [Math.cos(angle), Math.sin(angle)], along = [-normal[1], normal[0]];
  const at = drawn ? [(drawn[0].x + drawn.at(-1).x) / 2, (drawn[0].y + drawn.at(-1).y) / 2] : [w / 2, h / 2];
  const flat = p => [(p.x - at[0]) * along[0] + (p.y - at[1]) * along[1], (p.x - at[0]) * normal[0] + (p.y - at[1]) * normal[1]];
  const span = 1.05 * 2 * Math.max(...[[0, 0], [w, 0], [0, h], [w, h]].map(([x, y]) => Math.abs(flat({ x, y })[0])));
  const low = new Float32Array(PLACES).fill(-1e4), high = new Float32Array(PLACES).fill(1e4);
  const place = i => (i / (PLACES - 1) - 0.5) * span;
  for (const d of discs) {
    const [a, s] = flat(d);
    for (let i = 0; i < PLACES; i++) {
      // Between two places the curve is straight, so each answers for a little of its neighbourhood.
      const x = Math.max(0, Math.abs(place(i) - a) - (span / PLACES) * 0.4);
      if (x >= d.r) continue;
      const half = Math.sqrt(d.r * d.r - x * x);
      if (d.side > 0) high[i] = Math.min(high[i], s - half);
      else low[i] = Math.max(low[i], s + half);
    }
  }
  const wish = drawn && traced(drawn.map(flat), place), curve = new Float32Array(PLACES);
  let blocked = 0;
  for (let i = 0; i < PLACES; i++) {
    if (low[i] > high[i]) {
      blocked += low[i] - high[i];
      low[i] = high[i] = (low[i] + high[i]) / 2;
    }
    curve[i] = Math.max(low[i], Math.min(high[i], wish ? wish[i] : 0));
  }
  for (let round = 0; round < 160; round++) for (let i = 0; i < PLACES; i++) {
    const left = curve[i ? i - 1 : 1], right = curve[i < PLACES - 1 ? i + 1 : PLACES - 2];
    let c = (left + right) / 2;
    if (wish) c += (wish[i] - c) * 0.3;
    curve[i] = Math.max(low[i], Math.min(high[i], c));
  }
  // Steep places look like stairs: a way through a tight gap is better than a way around it.
  let steep = 0;
  for (let i = 1; i < PLACES; i++) steep += ((curve[i] - curve[i - 1]) / (span / (PLACES - 1))) ** 2;
  const middle = curve.reduce((a, b) => a + Math.abs(b), 0) / PLACES;
  return { at, normal, span, curve, blocked, cost: blocked * 8 + steep * 8 + middle * 0.3 };
}

/** The finger's way as a height for each place; the ends run on straight. */
function traced(points, place) {
  points = points.toSorted((a, b) => a[0] - b[0]);
  return Float32Array.from({ length: PLACES }, (_, i) => {
    const x = place(i), j = points.findIndex(p => p[0] >= x);
    if (j <= 0) return points[j ? points.length - 1 : 0][1];
    const [a, b] = [points[j - 1], points[j]];
    return a[1] + ((b[1] - a[1]) * (x - a[0])) / (b[0] - a[0] || 1);
  });
}

/** On which side of a drawn line a point lies: 1 or -1. */
export function sideOf(path, p) {
  const angle = chordOf(path), n = [Math.cos(angle), Math.sin(angle)], a = [-n[1], n[0]];
  const points = path.map(q => [q.x * a[0] + q.y * a[1], q.x * n[0] + q.y * n[1]]);
  const [height] = traced(points, () => p.x * a[0] + p.y * a[1]);
  return p.x * n[0] + p.y * n[1] > height ? 1 : -1;
}
