// The same table without WebGL2: plain shapes on a 2D canvas. Same calls as `Table`.
import { MAX_SEAMS, fracture, poses } from './fracture.js';
import { TAU } from './maths.js';
import { PLACES } from './tear.js';

const PAINT = ['#23468f', '#2f7a63', '#7a3f86', '#a8641c', '#2b2f2e'];

export class FlatTable {
  constructor(canvas) {
    this.canvas = canvas;
    this.pen = canvas.getContext('2d');
    if (!this.pen) throw new Error('no canvas');
    this.scene = document.createElement('canvas');
    this.night = 0;
  }
  size(w, h, dpr) {
    Object.assign(this, { w, h, dpr });
    for (const c of [this.canvas, this.scene]) Object.assign(c, { width: Math.round(w * dpr), height: Math.round(h * dpr) });
  }
  prepare() { return false; }
  warm() {}

  draw({ bowls, tear, hoops, scale }) {
    const c = this.scene.getContext('2d'), dark = this.night > 0.5;
    c.setTransform(this.dpr, 0, 0, this.dpr, 0, 0);
    const light = c.createRadialGradient(this.w * 0.35, this.h * 0.3, 0, this.w * 0.35, this.h * 0.3, Math.max(this.w, this.h));
    light.addColorStop(0, dark ? '#5b5342' : '#ccd0c2');
    light.addColorStop(1, dark ? '#23211b' : '#a9ada0');
    c.fillStyle = light;
    c.fillRect(0, 0, this.w, this.h);
    if (tear.gap > 0.5) this.tear(c, tear, scale, dark);
    for (const b of bowls) if (b.spill > 0) this.stain(c, b);
    for (const h of hoops) if (h.a) this.circle(c, h.x, h.y + h.r * 0.05, h.r * 1.13, null, `rgba(142,32,24,${h.a})`, 2);
    for (const b of bowls) this.bowl(c, b, dark);
  }

  circle(c, x, y, r, fill, stroke, width = 1) {
    c.beginPath();
    c.arc(x, y, r, 0, TAU);
    if (fill) (c.fillStyle = fill), c.fill();
    if (stroke) (c.strokeStyle = stroke), (c.lineWidth = width), c.stroke();
  }

  tear(c, t, scale, dark) {
    const [nx, ny] = t.normal, edge = side => Array.from({ length: (PLACES - 1) * 6 + 1 }, (_, j) => {
      const u = j / 6, i = Math.min(PLACES - 2, Math.floor(u)), rough = Math.sin(j * 1.9 + side) * 1.6 + Math.sin(j * 0.77) * 2.4;
      const s = t.curve[i] + (t.curve[i + 1] - t.curve[i]) * (u - i) + side * (t.gap / 2) + rough * scale, a = (u / (PLACES - 1) - 0.5) * t.span;
      return [t.at[0] - ny * a + nx * s, t.at[1] + nx * a + ny * s];
    });
    c.beginPath();
    [...edge(1), ...edge(-1).reverse()].forEach(p => c.lineTo(...p));
    c.closePath();
    c.fillStyle = dark ? '#0b0a08' : '#3a3f3a';
    c.fill();
    c.strokeStyle = dark ? '#7d725c' : '#eceee6';
    c.lineWidth = 3;
    c.stroke();
  }

  stain(c, b) {
    c.beginPath();
    for (let i = 0; i <= 60; i++) {
      const a = (i / 60) * TAU, r = b.r * b.spill * (1.25 + 0.12 * Math.sin(a * 3 + b.id) + 0.07 * Math.sin(a * 7 + b.k));
      c.lineTo(b.x + Math.cos(a) * r, b.y + b.r * 0.1 + Math.sin(a) * r);
    }
    c.globalAlpha = 0.75 * b.spillFade;
    c.fillStyle = PAINT[b.spillTerm];
    c.fill();
    c.globalAlpha = 1;
  }

  /** One bowl, seen from straight above. The context is set so that its radius is 1. */
  bowl(c, b, dark) {
    c.save();
    c.translate(b.x, b.y);
    c.scale(b.r, b.r);
    if (b.whole) {
      this.circle(c, 0.09, 0.16, 1, 'rgba(20,24,20,.22)');
      this.circle(c, 0, 0.1, 0.97, dark ? '#8d8472' : '#b4b9b0');
      this.inside(c, b, dark);
      if (b.crack && b.gold < 1) this.seams(c, b, b.k, '#2a2420', 0.014, 1);
      if (b.k) for (let j = Math.max(1, b.k - MAX_SEAMS + 1); j <= b.k; j++) this.seams(c, b, j, j === b.k ? '#c08a2c' : '#96702a', j === b.k ? 0.04 : 0.018, j === b.k ? b.gold : 1, j < b.k - 1);
    } else {
      const { shards } = fracture(b.id, b.k), at = poses(fracture(b.id, b.k), b.t, b.home);
      shards.map((s, i) => [s, i]).sort(([, i], [, j]) => at.move[i * 4 + 2] - at.move[j * 4 + 2]).forEach(([s, i]) => {
        const m = at.turn.subarray(i * 9), [cx, cy] = at.centre.subarray(i * 4), [dx, dy, , air] = at.move.subarray(i * 4), big = 1 / (1 - air * 0.165);
        const outline = () => {
          c.beginPath();
          for (const p of s.poly) c.lineTo(p.x, p.y);
          c.closePath();
        };
        c.save();
        c.transform(big, 0, 0, big, 0, -air * 0.27);
        c.transform(m[0], m[1], m[3], m[4], cx + dx - m[0] * cx - m[3] * cy, cy + dy - m[1] * cx - m[4] * cy);
        c.save();
        c.translate(0.03 + air * 0.2, 0.06 + air * 0.3);
        outline();
        c.fillStyle = 'rgba(20,24,20,.25)';
        c.fill();
        c.restore();
        outline();
        c.lineWidth = 0.05;
        c.strokeStyle = dark ? '#a3917a' : '#d9cfbd';
        c.stroke();
        c.clip();
        this.inside(c, b, dark);
        c.restore();
      });
    }
    c.restore();
  }

  inside(c, b, dark) {
    const g = c.createRadialGradient(0.1, 0.2, 0.05, 0, 0, 1);
    g.addColorStop(0, dark ? '#a59b86' : '#cfd9d3');
    g.addColorStop(0.6, dark ? '#cfc5ae' : '#eef1ea');
    g.addColorStop(1, dark ? '#ded3ba' : '#fbfcf7');
    this.circle(c, 0, 0, 1, g, 'rgba(60,70,64,.35)', 0.012);
    this.circle(c, 0, 0, 0.89, null, PAINT[0], 0.018);
    for (let s = 0; s < b.strokes.length / 4; s++) {
      const [colour, strength, grown] = b.strokes.subarray(s * 4, s * 4 + 4);
      if (strength < 0.02 || grown <= 0) continue;
      const a = (((s % 12) + 0.06) / 12) * TAU - Math.PI / 2, r = 0.493 + Math.floor(s / 12) * 0.15, long = 0.46 * grown;
      c.save();
      c.rotate(a);
      c.globalAlpha = strength * (1 - b.dim * 0.4);
      c.beginPath();
      c.moveTo(r, 0);
      c.quadraticCurveTo(r + 0.06, r * long * 0.35, r * Math.cos(long), r * Math.sin(long));
      c.quadraticCurveTo(r - 0.07, r * long * 0.35, r, 0);
      c.fillStyle = c.strokeStyle = PAINT[colour];
      c.lineWidth = 0.014;
      if (colour === 2) c.stroke();
      else c.fill();
      if (colour === 1) (c.strokeStyle = '#f3f5ee'), c.beginPath(), c.moveTo(r - 0.002, r * 0.1), c.lineTo(r * Math.cos(long * 0.7), r * Math.sin(long * 0.7)), c.stroke();
      if (colour > 2) (c.strokeStyle = '#f3f5ee'), (c.lineWidth = 0.03), c.beginPath(), c.moveTo(r - 0.06, r * long * 0.5), c.lineTo(r + 0.05, r * long * 0.5), c.stroke();
      c.restore();
    }
    if (b.ink > 0.01) {
      this.circle(c, 0, 0, 0.35 * b.ink, PAINT[b.inkTerm]);
      c.fillStyle = 'rgba(255,255,255,.4)';
      c.fillRect(-0.17 * b.ink, -0.2 * b.ink, 0.13 * b.ink, 0.13 * b.ink);
      if (b.ripple < 1) this.circle(c, 0, 0, 0.05 + 0.28 * b.ripple, null, `rgba(255,255,255,${0.4 * (1 - b.ripple)})`, 0.015);
    }
  }

  seams(c, b, k, colour, width, grown, mainOnly = false) {
    if (grown <= 0) return;
    const { hit, lines } = fracture(b.id, k), reach = grown * 2.35;
    c.strokeStyle = colour;
    for (const l of lines) {
      if ((mainOnly && !l.main) || (l.fine && width > 0.02)) continue;
      c.lineWidth = l.main ? width : width * 0.4;
      c.beginPath();
      for (const p of l.points) if (Math.hypot(p.x - hit.x, p.y - hit.y) <= reach) c.lineTo(p.x, p.y);
      c.stroke();
    }
  }

  present(drops) {
    const c = this.pen;
    c.setTransform(1, 0, 0, 1, 0, 0);
    c.drawImage(this.scene, 0, 0);
    c.setTransform(this.dpr, 0, 0, this.dpr, 0, 0);
    for (const d of drops) {
      c.globalAlpha = d.a;
      this.circle(c, d.x, d.y, d.r * (d.paint ? 0.9 : 0.8), d.paint ? PAINT[d.term] : 'rgba(255,255,255,.55)', d.paint ? null : 'rgba(40,50,46,.5)');
    }
    c.globalAlpha = 1;
  }
}
