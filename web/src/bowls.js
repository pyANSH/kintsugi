// The bowls between what is true and what is seen: places, how far each fall or repair has got, strokes, ink.
//
// Everything a crash and its repair show hangs on one number a bowl: `clock`, seconds along all its breaks and
// repairs in a row, CYCLE seconds for each. The truth gives the end; the picture walks there, forwards when
// time runs, backwards when somebody drags it back. So a bowl can un-break.
import { FALL, HOLD } from './fracture.js';
import { clamp01, smooth } from './maths.js';
import { findTear, noTear } from './tear.js';

const SLIDE = 1.15, LACQUER = 0.5, POUR = 1.15, SHINE = 0.55;
/** Seconds of a break and its repair. */
export const CYCLE = FALL + SLIDE + LACQUER + POUR + SHINE;

/** Log entries a bowl has room for: three rings of twelve. */
export const STROKES = 36;
const TINTS = [[0.93, 0.945, 0.905], [0.90, 0.94, 0.905], [0.92, 0.935, 0.93], [0.95, 0.935, 0.89], [0.91, 0.935, 0.915], [0.93, 0.93, 0.90], [0.90, 0.93, 0.93]];
const POOLS = [[0.66, 0.77, 0.74], [0.58, 0.73, 0.67], [0.62, 0.73, 0.81], [0.73, 0.77, 0.71], [0.61, 0.73, 0.74], [0.70, 0.75, 0.68], [0.60, 0.72, 0.78]];

/** Those that lead in the newest term. More than one is a broken rule, and has to be seen. */
export function leadersOf(view) {
  const all = view.nodes.filter(n => n.up && n.role === 'leader'), newest = Math.max(...all.map(n => n.term));
  return all.filter(n => n.term === newest);
}
export const leaderOf = view => leadersOf(view)[0];

export class Bowls {
  constructor(count) {
    this.all = Array.from({ length: count }, (_, i) => ({
      id: i + 1, x: 0, y: 0, r: 60, size: 1, tint: TINTS[i], pool: POOLS[i], strokes: new Float32Array(STROKES * 4), index: new Int32Array(STROKES),
      clock: 0, k: 0, inkLevel: 0, inkTerm: 0, ripple: 1, dim: 0, side: 0, spillTerm: 0, last: 0,
    }));
    this.fresh = true;
    this.tear = noTear();
    /** Lacquer hoops: one for the leader, one for a second leader, which a sound build never has. */
    this.hoops = [0, 1].map(() => ({ x: 0, y: 0, r: 60, a: 0, on: null }));
    this.sides = '';
    this.drawn = null;
    this.shrink = 1;
    this.mark = null;
    /** Called with ('crack' | 'burst' | 'gold' | 'tear' | 'join', bowl) when it is seen to happen. */
    this.heard = () => {};
    for (const b of this.all) pose(b);
  }

  /** `words`: boxes on the table no tear may cross, [{x, y, w, h}]. `below`: room for the label under a bowl. */
  layout(w, h, words) {
    const wide = w > 560, clear = ({ homes, r }) => homes.every(p => words.every(t => Math.hypot(Math.max(t.x - p.x, 0, p.x - t.x - t.w), Math.max(t.y - p.y, 0, p.y - t.y - t.h)) > r * 1.1));
    // With large letters or on a narrow page the words need more room: then the bowls move down and get smaller.
    let places = this.places(w, h, wide, 0);
    for (let down = 4; !clear(places) && down < h * 0.35; down += 4) places = this.places(w, h, wide, down);
    Object.assign(this, { w, h, wide, words, sides: '', ...places });
    this.fresh = true;
  }

  /** The circle of bowls, `down` pixels lower than usual. */
  places(w, h, wide, down) {
    const n = this.all.length, edge = wide ? 34 : 8, below = wide ? 40 : 28;
    const r = Math.min(w * 0.163, (h - below - down) * 0.147) * (n > 5 ? 0.8 : n < 5 ? 1.12 : 1), big = 1.2;
    const top = down + (wide ? 24 : 6) + r * big, bottom = h - below - r * (big + 0.04), low = Math.cos(Math.PI / n);
    const ry = (bottom - top) / (1 + (n % 2 ? low : 1)), rx = Math.min((w / 2 - edge - r * big) / Math.sin(Math.PI * 2 * Math.round(n / 4) / n), ry * 1.35);
    const homes = this.all.map((_, i) => {
      const a = (i / n) * Math.PI * 2;
      return { x: w / 2 + Math.sin(a) * rx, y: top + ry - Math.cos(a) * ry };
    });
    // A real cluster can be a single node.
    if (n === 1) homes[0] = { x: w / 2, y: (top + bottom) / 2 };
    return { r, homes };
  }

  get scale() { return this.r / 60; }

  /** Splits the bowls by who can still talk to whom. All 0 when nobody is cut off. */
  sidesOf(view) {
    const cut = new Set(view.cuts.map(([a, b]) => `${a}-${b}`)), ids = view.nodes.map(n => n.id);
    const apart = (a, b) => cut.has(`${a}-${b}`) && cut.has(`${b}-${a}`);
    const groups = [];
    for (const id of ids) {
      const near = groups.filter(g => g.some(o => !apart(id, o)));
      for (const g of near) groups.splice(groups.indexOf(g), 1);
      groups.push([id, ...near.flat()]);
    }
    if (groups.length < 2) return ids.map(() => 0);
    const most = groups.toSorted((a, b) => b.length - a.length)[0];
    return ids.map(id => (most.includes(id) ? 1 : -1));
  }

  /** Walks towards the truth. Returns what has to be drawn again. `scrub`: time is being dragged. */
  follow(view, dt, { calm = false, scrub = false, drops = null } = {}) {
    const still = calm || this.fresh, changed = { ground: this.fresh, shadows: this.fresh, all: false, bowls: new Set() };
    const leaders = leadersOf(view);
    this.place(view, dt, still, leaders, changed);
    this.all.forEach((b, i) => {
      const n = view.nodes[i];
      if (this.walk(b, n, view, dt, still, scrub)) (changed.shadows = true), changed.bowls.add(b);
      if (this.paint(b, n, leaders.includes(n), dt, still, scrub, drops)) changed.bowls.add(b);
    });
    this.fresh = false;
    return changed;
  }

  place(view, dt, still, leaders, changed) {
    const sides = this.sidesOf(view), key = sides.join();
    if (key !== this.sides) {
      const was = this.sides;
      this.sides = key;
      if (sides[0]) {
        this.cutAlong(sides);
        if (was) this.heard('tear');
      } else if (was && this.tear.gap > 1) this.heard('join');
      changed.ground = true;
    }
    const cut = sides[0] !== 0, near = rate => (still ? 1 : 1 - Math.exp(-dt * rate));
    const ease = (o, k, to, rate, close) => {
      if (o[k] === to) return false;
      const v = o[k] + (to - o[k]) * near(rate);
      o[k] = Math.abs(v - to) < close ? to : v;
      return true;
    };
    if (ease(this.tear, 'gap', cut ? this.r * 0.46 : 0, cut ? 5 : 3.4, 0.15)) changed.ground = true;
    ease(this, 'shrink', cut ? 0.94 : 1, 4, 0.0005);
    const half = this.tear.gap / 2, [nx, ny] = this.tear.normal, squeeze = 1 - (1 - this.shrink) * 0.8;
    this.all.forEach((b, i) => {
      if (cut) b.side = sides[i];
      ease(b, 'size', leaders.includes(view.nodes[i]) ? 1.1 : 1, 4, 0.001);
      const r = this.r * b.size * this.shrink, home = this.homes[i];
      const x = this.w / 2 + (home.x - this.w / 2) * squeeze + nx * b.side * half, y = this.h / 2 + (home.y - this.h / 2) * squeeze + ny * b.side * half;
      if (Math.abs(x - b.x) + Math.abs(y - b.y) + Math.abs(r - b.r) > 0.04) {
        Object.assign(b, { x, y, r });
        changed.shadows = true;
      }
    });
    // A lacquer hoop lies around the leader. When it breaks the hoop waits there, faint, until a new one is chosen.
    const [first] = this.hoops, led = leaders.map(n => this.all[view.nodes.indexOf(n)]).sort((a, b) => (b === first.on) - (a === first.on));
    this.hoops.forEach((h, i) => {
      const to = led[i], appears = h.a === 0;
      if (to) h.on = to;
      let moved = ease(h, 'a', to ? 1 : i ? 0 : h.a && 0.4, 5, 0.01);
      if (to) for (const k of ['x', 'y', 'r']) moved = ease(h, k, to[k], appears ? 1e3 : 6, 0.1) || moved;
      if (moved) changed.all = true;
    });
  }

  cutAlong(sides) {
    const drawn = this.drawn;
    this.drawn = null;
    const solve = (path, labels = true) => {
      const room = 5 * this.scale, open = this.r * 0.23, discs = this.homes.map((p, i) => ({ ...p, y: p.y + this.r * 0.06, r: this.r * 1.06 + room, side: sides[i] }));
      if (labels) for (const dx of [-32, 0, 32]) this.homes.forEach((p, i) => discs.push({ x: p.x + dx, y: p.y + this.r * 1.16 + (this.wide ? 19 : 13), r: this.wide ? 20 : 15, side: sides[i] }));
      this.words.forEach((t, group) => {
        const n = Math.max(1, Math.round(t.w / t.h));
        for (let i = 0; i < n; i++) discs.push({ x: t.x + (t.w * (i + 0.5)) / n, y: t.y + t.h / 2, r: t.h * 0.5 + room + open, side: 0, group });
      });
      return findTear(this.w, this.h, discs, path);
    };
    // A drawn line keeps its shape if it can; otherwise the table tears where it likes, with the same split.
    // Where it is too tight for the labels, the bowls count.
    let found = drawn && solve(drawn);
    if (!found || found.blocked > 150) found = solve(null);
    if (found.blocked > 40) found = solve(null, false);
    Object.assign(this.tear, { at: found.at, normal: found.normal, span: found.span, curve: found.curve });
  }

  walk(b, node, view, dt, still, scrub) {
    const to = node.up ? node.crashes * CYCLE : (Math.max(1, node.crashes) - 1) * CYCLE + FALL, from = b.clock;
    if (still || Math.abs(to - b.clock) > CYCLE * 1.6) b.clock = to;
    else if (to > b.clock) {
      // Broken again in the middle of a repair: the new crack does not wait.
      if (!node.up && to - b.clock > FALL) b.clock = to - FALL;
      b.clock = Math.min(to, b.clock + dt * (scrub ? 3 : 1));
    } else if (to < b.clock) b.clock = Math.max(to, b.clock - dt * (6 + (9 * (b.clock - to)) / CYCLE));
    if (b.clock === from && !this.fresh) return false;
    const past = s => { const at = Math.floor(from / CYCLE) * CYCLE + s; return from <= at && b.clock > at && !still && !scrub; };
    if (past(0) && !node.up) this.heard('crack', b);
    if (past(HOLD)) this.heard('burst', b);
    if (past(FALL + SLIDE + LACQUER)) this.heard('gold', b);
    pose(b);
    b.spillTerm = this.spilled(b, view);
    if (b.spillTerm < 0) b.spill = 0;
    return true;
  }

  /** Colour of the ink a broken bowl lost, or -1 if it did not lead. Read from the events, so rewinding agrees. */
  spilled(b, view) {
    if (b.spill <= 0) return -1;
    const me = view.nodes[b.id - 1], name = `n${me.id}`, events = view.events;
    const crash = events.findLastIndex(e => e.kind === 'crash' && e.about.includes(name));
    const chosen = events.slice(0, Math.max(0, crash)).findLast(e => e.kind === 'leader');
    if (b.spillFor !== b.k) Object.assign(b, { spillFor: b.k, ledWith: b.inkLevel > 0.4 || chosen?.about.includes(name) ? b.inkTerm : -1 });
    return b.ledWith;
  }

  paint(b, node, leads, dt, still, scrub, drops) {
    let changed = false;
    const set = (k, v) => { if (b[k] !== v) (b[k] = v), (changed = true); };
    const ease = (k, to, rate) => {
      if (b[k] === to) return;
      const v = b[k] + (to - b[k]) * (still ? 1 : 1 - Math.exp(-dt * rate));
      set(k, Math.abs(v - to) < 0.004 ? to : v);
    };
    if (leads) set('inkTerm', this.colour(node.term));
    ease('inkLevel', leads ? 1 : 0, b.whole ? 3 : 40);
    set('ink', b.whole ? b.inkLevel : 0);
    ease('dim', node.up ? (b.side && this.tear.gap > 1 && this.minority(b.side) ? 0.5 : 0) : 0.4, 3);
    if (leads && node.last_index > b.last && b.ripple >= 0.6 && !still) set('ripple', 0);
    b.last = node.last_index;
    if (b.ripple < 1) set('ripple', still ? 1 : Math.min(1, b.ripple + dt * 1.1));

    // A broken bowl keeps the paint it had; what is on its disk is read again when it is mended.
    if (!node.up && !this.fresh) return changed;
    const low = node.last_index - node.tail_terms.length + 1, S = b.strokes, arrives = drops?.landing(node.id) ?? 0;
    for (let s = 0; s < STROKES; s++) {
      const at = s * 4, i = node.last_index - ((((node.last_index - 1 - s) % STROKES) + STROKES) % STROKES), here = i >= low && i > 0;
      const strength = !here ? 0 : (i <= node.applied ? 1 : i <= node.commit ? 0.88 : 0.27) * Math.min(1, (i - low + 1.5) / 6) * (this.mark && !this.mark.has(i) ? 0.22 : 1);
      if (here) {
        const colour = this.colour(node.tail_terms[i - low]);
        if (b.index[s] !== i || S[at] !== colour) {
          b.index[s] = i;
          S[at] = colour;
          S[at + 1] = strength;
          S[at + 2] = still || scrub ? 1 : -arrives * 3.4;
          S[at + 3] = ((i * 2654435761) >>> 0) % 997 / 997;
          changed = true;
        }
      }
      if (S[at + 1] !== strength) {
        const v = S[at + 1] + (strength - S[at + 1]) * (still ? 1 : 1 - Math.exp(-dt * 7));
        S[at + 1] = Math.abs(v - strength) < 0.012 ? strength : v;
        changed = true;
      }
      if (S[at + 2] < 1) {
        S[at + 2] = Math.min(1, S[at + 2] + dt * 3.4);
        changed = true;
      }
    }
    return changed;
  }

  minority(side) { return this.all.filter(b => b.side === side).length * 2 < this.all.length; }

  /** Each term has a colour. The first leader of a history paints in cobalt. */
  colour(term) { return (((term - (this.firstTerm ??= term)) % 5) + 5) % 5; }
}

/** What the renderer needs to know, from the clock alone. */
function pose(b) {
  const k = Math.ceil(b.clock / CYCLE - 1e-9), s = b.clock - (k - 1) * CYCLE;
  Object.assign(b, { k, whole: true, t: 0, home: 0, wall: 1, open: 0, crack: 0, lacquer: 0, gold: 1, shine: 0, spill: 0, spillFade: 1 });
  if (!k || s >= CYCLE - 1e-6) return;
  const home = (s - FALL) / SLIDE, wet = s - FALL - SLIDE;
  b.gold = clamp01((wet - LACQUER) / POUR);
  b.spill = s < HOLD ? 0 : 0.35 + 0.65 * (1 - (1 - clamp01((s - HOLD) / (FALL - HOLD))) ** 3);
  if (s < HOLD) b.crack = clamp01((s + 0.016) / 0.05);
  else if (home < 1) {
    Object.assign(b, { whole: false, t: Math.min(s, FALL), home: clamp01(home), wall: smooth(0.9, 1, home), crack: smooth(0.6, 1, home) });
    b.open = smooth(HOLD, HOLD + 0.2, s) * (1 - smooth(0.25, 1, home));
    b.spillFade = 1 - smooth(0.1, 0.8, home);
  } else {
    b.crack = 1;
    b.lacquer = clamp01(wet / (LACQUER * 0.7));
    b.shine = clamp01((wet - LACQUER - POUR * 0.8) / (SHINE + POUR * 0.2));
    b.spill = 0;
  }
}

/** The messages on their way. A flight lasts at least long enough to be seen, however fast the network is. */
export class Drops {
  constructor() { Object.assign(this, { flying: new Map(), seen: 0 }); }
  /** For a jump in time: messages seen later may be on their way again. */
  clear() {
    this.flying.clear();
    this.seen = 0;
  }

  /** Seconds until paint now on its way to this bowl arrives. */
  landing(node) {
    let t = 0;
    for (const d of this.flying.values()) if (d.to === `n${node}` && d.kind === 'append') t = Math.max(t, (1 - d.p) * d.lasts);
    return t;
  }

  update(view, dt, pace, colour) {
    for (const [id, d] of this.flying) if ((d.p += dt / d.lasts) >= 1) this.flying.delete(id), (this.seen = Math.max(this.seen, id));
    const weight = { vote: 5, append: 4, snapshot: 4, request: 3, ack: 2, reply: 1, heartbeat: 1 };
    const fresh = view.messages.filter(m => weight[m.kind] && !this.flying.has(m.id) && m.id > this.seen && (view.now - m.sent) / pace < 0.5);
    for (const m of fresh.sort((a, b) => weight[b.kind] - weight[a.kind])) {
      if (this.flying.size >= 14) break;
      const from = m.from[0] === 'n' ? view.nodes.find(n => `n${n.id}` === m.from) : leaderOf(view);
      const lasts = Math.max(0.45, Math.min(1.2, (m.arrives - m.sent) / pace));
      this.flying.set(m.id, { ...m, p: 0, lasts, colour: m.kind === 'vote' ? 4 : from ? colour(from.term) : 0 });
    }
  }

  /** Where they are, for the renderer. Paint fades near words. */
  shapes(table, view, words, calm) {
    const spot = name => {
      const i = view.nodes.findIndex(n => `n${n.id}` === name);
      if (i >= 0) return table.all[i];
      const n = parseInt(name.slice(1), 10) || 1;
      return { x: table.w * (0.2 + 0.3 * ((n - 1) % 3)), y: table.h + 14, r: 0 };
    };
    const out = [];
    for (const m of this.flying.values()) {
      const a = spot(m.from), b = spot(m.to), dx = b.x - a.x, dy = b.y - a.y, far = Math.hypot(dx, dy);
      if (far < 1 || !('ink' in a || 'ink' in b)) continue;
      const answer = m.kind === 'ack' || m.kind === 'reply', bend = far * (answer ? -0.1 : 0.1), start = a.r * 1.03, end = far - b.r * 0.96;
      const at = q => {
        const s = start + (end - start) * q, off = 4 * bend * (s / far) * (1 - s / far);
        return [a.x + (dx * s - dy * off) / far, a.y + (dy * s + dx * off) / far];
      };
      const p = calm ? 0.5 : m.p * m.p * (3 - 2 * m.p), q = m.lost ? Math.min(p, 0.46) : p;
      let fade = m.lost ? 1 - clamp01((p - 0.4) / 0.16) : Math.min(1, (1 - m.p) * 9, m.p * 9 + 0.1);
      const [x, y] = at(q), [x0, y0] = at(Math.max(0, q - 0.02)), [x1, y1] = at(q + 0.02), l = Math.hypot(x1 - x0, y1 - y0) || 1;
      for (const w of words) {
        const gap = Math.hypot(Math.max(w.x - x, 0, x - w.x - w.w), Math.max(w.y - y, 0, y - w.y - w.h));
        fade *= clamp01((gap - 1) / 11);
      }
      if (fade <= 0.01) continue;
      const size = { append: 4.6, snapshot: 5.5, vote: 4.4, ack: 3.4, heartbeat: 2.7, request: 4 }[m.kind] ?? 3.2;
      const paint = ['append', 'snapshot', 'vote', 'request'].includes(m.kind) ? 1 : 0;
      out.push({ x, y, dx: (x1 - x0) / l, dy: (y1 - y0) / l, r: size * table.scale * (m.lost ? 0.5 + 0.5 * fade : 1), paint, term: m.colour, a: fade });
    }
    return out;
  }
}
