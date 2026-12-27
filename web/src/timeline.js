// The tree of histories: one line for each, growing out of the one it left. A finger moves in time.
import { clock } from './words.js';

const STEPS = [1, 2, 5, 10, 15, 30, 60, 120, 300, 600];
const TEXT = '"Hanken Grotesk", system-ui, sans-serif';
const NAMES = { crash: 'broke', restart: 'was mended', partition: 'the network was cut', heal: 'the network was joined', leader: 'a leader was chosen', violation: 'a rule was broken' };
/** What can be tapped. The rest is drawn small. */
const HANDLES = ['crash', 'restart', 'violation'];

/** The line under a finger at height `y`, among lines at `rows`. Where they lie close, the one at hand wins a near
 * miss, but never a hit on its neighbour. `fits(i)`: is there a line `i` at that time? */
export function lineAt(rows, y, mine, fits) {
  const gap = Math.min(...rows.map((r, i) => (i === mine ? Infinity : Math.abs(r - rows[mine]))));
  let at = mine, best = Math.abs(rows[mine] - y) - Math.min(5, gap * 0.35);
  rows.forEach((r, i) => {
    if (Math.abs(r - y) < best && fits(i)) (best = Math.abs(r - y)), (at = i);
  });
  return at;
}

export class Timeline {
  /** `hands`: { seek(at), show(id), hold(true | false) }. */
  constructor(canvas, bubble, hands) {
    Object.assign(this, { canvas, bubble, hands, pen: canvas.getContext('2d'), rows: [], rise: new Map(), dragging: false });
    canvas.addEventListener('pointerdown', e => this.grab(e));
    canvas.addEventListener('pointermove', e => this.dragging && e.pointerId === this.finger && this.move(e));
    for (const end of ['pointerup', 'pointercancel']) canvas.addEventListener(end, e => e.pointerId === this.finger && this.letGo());
    canvas.addEventListener('keydown', e => this.key(e));
  }

  resize() {
    const dpr = (this.dpr = Math.min(devicePixelRatio || 1, 2));
    this.w = this.canvas.clientWidth;
    this.h = this.canvas.clientHeight;
    Object.assign(this.canvas, { width: this.w * dpr, height: this.h * dpr });
    const style = getComputedStyle(document.documentElement);
    this.ink = Object.fromEntries(['ink', 'soft', 'line', 'sheet', 'cobalt', 'wash', 'danger', 'gold'].map(k => [k, style.getPropertyValue(`--${k}`).trim()]));
  }

  x(at) { return 20 + ((at - this.since) / this.span) * (this.w - 40); }
  at(x) { return this.since + ((x - 20) / (this.w - 40)) * this.span; }

  /** `pace`: simulated microseconds a second. Returns true while a new branch is still growing. */
  draw(lab, pace) {
    const c = this.pen, { tree, here, view } = lab, { ink } = this, now = view.now;
    this.lab = lab;
    /** Where the line begins. Only a real cluster, which may run for days, moves it. */
    this.since = here.since ?? 0;
    this.span = Math.max(40 * pace, (Math.max(...tree.map(u => u.end)) - this.since) * 1.1);
    const step = Math.min(17, (this.h - 40) / Math.max(1, tree.length - 1)), first = tree.length === 1 ? (this.h - 18) / 2 : Math.max(13, (this.h - 20 - step * (tree.length - 1)) / 2);
    let growing = false;
    const row = id => tree.findIndex(u => u.id === id);
    this.rows = tree.map((u, i) => {
      const grown = this.rise.get(u.id) ?? (u.parent == null ? 1 : 0), next = Math.min(1, grown + 0.045);
      this.rise.set(u.id, next);
      growing ||= next < 1;
      return first + i * step;
    });
    const place = tree.map((u, i) => {
      const y = this.rows[i], from = u.parent == null ? y : this.rows[row(u.parent)], t = this.rise.get(u.id);
      return from + (y - from) * (1 - (1 - t) ** 3);
    });
    this.rows = place;

    // Each time, because a canvas that was lost and restored has forgotten it.
    c.setTransform(this.dpr, 0, 0, this.dpr, 0, 0);
    c.clearRect(0, 0, this.w, this.h);
    c.lineCap = 'round';
    c.font = `500 12px ${TEXT}`;
    const every = STEPS.find(s => this.x(s * 1e6) - this.x(0) > 52) ?? 1200;
    for (let t = Math.ceil(this.since / 1e6 / every) * every; t * 1e6 <= this.since + this.span; t += every) {
      const x = this.x(t * 1e6);
      if (x > this.w - 34) break;
      c.fillStyle = ink.line;
      c.fillRect(x, this.h - 19, 1, 4);
      c.fillStyle = ink.soft;
      c.textAlign = t ? 'center' : 'left';
      c.fillText(clock(t * 1e6), x, this.h - 4);
    }

    const path = new Set();
    for (let u = here; u; u = tree.find(p => p.id === u.parent)) path.add(u.id);
    const order = tree.map((u, i) => [u, i]).sort(([a], [b]) => (a === here) - (b === here));
    for (const [u, i] of order) {
      const y = place[i], from = u.parent == null ? y : place[row(u.parent)], x0 = this.x(Math.max(this.since, u.forked_at)), x1 = this.x(u.end), bend = u.parent == null ? 0 : Math.max(4, Math.min(18, x1 - x0));
      const line = (to, colour, width) => {
        c.beginPath();
        c.moveTo(x0, from);
        if (bend) c.bezierCurveTo(x0 + bend * 0.55, from, x0 + bend * 0.45, y, x0 + bend, y);
        if (to > x0 + bend) c.lineTo(to, y);
        c.strokeStyle = colour;
        c.lineWidth = width;
        c.stroke();
      };
      const mine = u === here;
      line(x1, mine ? ink.wash : ink.line, mine ? 3 : 2.4);
      if (mine) line(Math.max(x0 + bend, this.x(now)), ink.cobalt, 3.2);
      for (const m of u.marks) {
        if ((u.parent != null && m.at <= u.forked_at) || m.at < this.since) continue;
        const x = this.x(m.at), z = bend && x < x0 + bend ? (x - x0) / bend : 1;
        c.globalAlpha = path.has(u.id) ? 1 : 0.5;
        this.mark(m.kind, x, from + (y - from) * z * z * (3 - 2 * z));
        c.globalAlpha = 1;
      }
    }
    const x = this.x(now), y = now <= here.forked_at && here.parent != null ? place[row(here.parent)] : place[row(here.id)];
    c.fillStyle = ink.ink;
    c.fillRect(x - 0.5, 2, 1, this.h - 22);
    c.beginPath();
    c.arc(x, y, 8, 0, 7);
    c.fillStyle = ink.sheet;
    c.fill();
    c.lineWidth = 2.2;
    c.strokeStyle = ink.ink;
    c.stroke();

    const a = this.canvas;
    a.setAttribute('aria-valuemax', Math.round(here.end / 1e6));
    a.setAttribute('aria-valuenow', Math.round(now / 1e6));
    a.setAttribute('aria-valuetext', clock(now));
    return growing;
  }

  mark(kind, x, y) {
    const c = this.pen, { ink } = this, knob = (r, fill, stroke) => {
      c.beginPath();
      c.arc(x, y, r, 0, 7);
      c.fillStyle = fill;
      c.fill();
      if (stroke) (c.strokeStyle = stroke), (c.lineWidth = 1.6), c.stroke();
    };
    const lines = (colour, ...ls) => {
      c.beginPath();
      for (const l of ls) l.forEach(([dx, dy], i) => c[i ? 'lineTo' : 'moveTo'](x + dx, y + dy));
      c.strokeStyle = colour;
      c.lineWidth = 1.7;
      c.stroke();
    };
    if (kind === 'crash') knob(7, ink.sheet, ink.ink), lines(ink.ink, [[-1.6, -4], [0.8, -1], [-0.8, 1], [1.6, 4]]);
    else if (kind === 'restart') knob(6.4, ink.sheet), knob(5, ink.gold);
    else if (kind === 'violation') knob(7.5, ink.danger), lines(ink.sheet, [[-2.6, -2.6], [2.6, 2.6]], [[2.6, -2.6], [-2.6, 2.6]]);
    else if (kind === 'partition') lines(ink.ink, [[-2, -6], [-2, 6]], [[2, -6], [2, 6]]);
    else if (kind === 'heal') lines(ink.ink, [[0, -6], [0, 6]]);
  }

  /** The handle under a finger, if any. */
  near(x, id) {
    const u = this.lab.tree.find(t => t.id === id), marks = u.marks.filter(m => HANDLES.includes(m.kind));
    const best = marks.toSorted((a, b) => Math.abs(this.x(a.at) - x) - Math.abs(this.x(b.at) - x))[0];
    return best && Math.abs(this.x(best.at) - x) < 14 ? best : null;
  }

  grab(e) {
    // One finger moves time. A second one has to wait.
    if (!this.lab || this.dragging) return;
    this.finger = e.pointerId;
    this.canvas.setPointerCapture(e.pointerId);
    const box = this.canvas.getBoundingClientRect(), x = e.clientX - box.left, y = e.clientY - box.top, at = this.at(x), { tree, here } = this.lab;
    const { id } = tree[lineAt(this.rows, y, tree.indexOf(here), i => at > tree[i].forked_at - this.span * 0.03 && at < tree[i].end + this.span * 0.03)];
    this.dragging = true;
    this.hands.hold(true);
    if (id !== here.id) this.hands.show(id);
    const handle = this.near(x, id);
    this.start = { x, on: tree.find(u => u.id === id), moved: false };
    this.hands.seek(handle ? handle.at : at);
    this.tell(handle ? handle.at : at, handle);
  }

  move(e) {
    const x = e.clientX - this.canvas.getBoundingClientRect().left;
    if (!this.start.moved && Math.abs(x - this.start.x) < 5) return;
    this.start.moved = true;
    this.hands.seek(this.at(x));
    this.tell(this.at(x), this.near(x, this.start.on.id));
  }

  letGo() {
    if (!this.dragging) return;
    this.dragging = false;
    this.bubble.hidden = true;
    this.hands.hold(false);
  }

  /** The time above the finger, and what happened there. */
  tell(at, mark) {
    const { on } = this.start, b = this.bubble;
    at = Math.max(0, Math.min(on.end, at));
    const op = mark && on.ops.find(o => o.node != null && Math.abs(o.at - mark.at) < 1000);
    const i = op ? this.lab.view.nodes.findIndex(n => n.id === op.node) + 1 : 0;
    b.textContent = clock(at) + (mark ? `, ${['crash', 'restart'].includes(mark.kind) ? `${i ? `bowl ${i}` : 'a bowl'} ` : ''}${NAMES[mark.kind]}` : '');
    b.hidden = false;
    b.style.transform = `translateX(${Math.max(8, Math.min(this.w - b.offsetWidth - 8, this.x(at) - b.offsetWidth / 2))}px)`;
  }

  key(e) {
    const { here, view } = this.lab, small = this.span / 60, marks = here.marks.filter(m => HANDLES.includes(m.kind)).map(m => m.at);
    const to = {
      ArrowLeft: () => view.now - small, ArrowRight: () => view.now + small, Home: () => 0, End: () => here.end,
      ArrowUp: () => marks.findLast(m => m < view.now - 1000) ?? 0, ArrowDown: () => marks.find(m => m > view.now + 1000) ?? here.end,
    }[e.key]?.();
    if (to == null) return;
    e.preventDefault();
    this.hands.hold(true);
    this.hands.seek(to);
    this.hands.hold(false);
  }
}
