// The table in WebGL2: one canvas for all bowls. Knows how to draw, not what is true.
//
// Three layers, each redrawn only when it changed: the bare ground with the tear (`base`), the ground with
// shadows and bowls (`scene`, and of it only the parts around bowls that changed), and the drops on top.
import { MAX_PIECES, MAX_SEAMS, fracture, mesh, poses, wholeBowl } from './fracture.js';
import { SHADERS } from './shaders.js';

const PROGRAMS = {
  copy: ['quad', 'copy'], noise: ['quad', 'noise'], seam: ['seamV', 'seamF'], shadow: ['shadowV', 'shadowF'], blur: ['quad', 'blur'],
  ground: ['quad', 'ground'], floor: ['quad', 'floor'], stain: ['markV', 'stain'], hoop: ['markV', 'hoop'], wall: ['wallV', 'wallF'],
  bowl: ['bowlV', 'bowlF'], drop: ['dropV', 'dropF'],
};
const STILL = { turn: new Float32Array(MAX_PIECES * 9), centre: new Float32Array(MAX_PIECES * 4), move: new Float32Array(MAX_PIECES * 4) };
for (let i = 0; i < MAX_PIECES; i++) for (const d of [0, 4, 8]) STILL.turn[i * 9 + d] = 1;

/** How far around a bowl its shards, ink and hoop can reach, in radii. */
const REACH = 1.8;
const SEAM_PIXELS = 384;

export class Table {
  constructor(canvas) {
    this.canvas = canvas;
    const gl = (this.gl = canvas.getContext('webgl2', { alpha: false, antialias: false, depth: false, powerPreference: 'high-performance' }));
    if (!gl) throw new Error('no WebGL2');
    this.programs = {};
    for (const [name, [v, f]] of Object.entries(PROGRAMS)) this.programs[name] = this.program(name, SHADERS[v], SHADERS[f]);
    this.screen = this.shape(new Float32Array([-1, -1, 3, -1, -1, 3]), [2]);
    this.square = this.shape(new Float32Array([-1, -1, 1, -1, -1, 1, 1, 1]), [2]);
    this.bowl = this.shape(wholeBowl(), [4]);
    this.wall = this.shape(outerWall(), [2]);

    this.noise = this.texture(1024, 1024, true);
    this.into(this.noise);
    this.use('noise');
    this.fill();
    gl.bindTexture(gl.TEXTURE_2D, this.noise.tex);
    gl.generateMipmap(gl.TEXTURE_2D);
    const aniso = gl.getExtension('EXT_texture_filter_anisotropic');
    if (aniso) gl.texParameterf(gl.TEXTURE_2D, aniso.TEXTURE_MAX_ANISOTROPY_EXT, 4);
    this.meshes = new Map();
    this.seams = new Map();
    this.night = 0;
  }

  /* ---- setup ---- */

  program(name, vs, fs) {
    const gl = this.gl, program = gl.createProgram();
    for (const [type, source] of [[gl.VERTEX_SHADER, vs], [gl.FRAGMENT_SHADER, fs]]) {
      const shader = gl.createShader(type);
      gl.shaderSource(shader, source);
      gl.compileShader(shader);
      gl.attachShader(program, shader);
      if (!gl.getShaderParameter(shader, gl.COMPILE_STATUS)) throw new Error(`${name}: ${gl.getShaderInfoLog(shader)}`);
    }
    gl.linkProgram(program);
    if (!gl.getProgramParameter(program, gl.LINK_STATUS)) throw new Error(`${name}: ${gl.getProgramInfoLog(program)}`);
    const at = {};
    for (let i = gl.getProgramParameter(program, gl.ACTIVE_UNIFORMS); i--; ) {
      const { name: full } = gl.getActiveUniform(program, i);
      at[full.replace('[0]', '')] = gl.getUniformLocation(program, full);
    }
    return { program, at };
  }

  /** A vertex buffer with its layout: `sizes` floats for attributes 0, 1, ... */
  shape(data, sizes) {
    const gl = this.gl, vao = gl.createVertexArray(), buffer = gl.createBuffer(), stride = sizes.reduce((a, b) => a + b);
    gl.bindVertexArray(vao);
    gl.bindBuffer(gl.ARRAY_BUFFER, buffer);
    gl.bufferData(gl.ARRAY_BUFFER, data, gl.STATIC_DRAW);
    let offset = 0;
    sizes.forEach((size, i) => {
      gl.enableVertexAttribArray(i);
      gl.vertexAttribPointer(i, size, gl.FLOAT, false, stride * 4, offset * 4);
      offset += size;
    });
    return { vao, buffer, count: data.length / stride };
  }

  texture(w, h, tiled = false) {
    const gl = this.gl, tex = gl.createTexture(), fbo = gl.createFramebuffer();
    w = Math.max(1, Math.round(w));
    h = Math.max(1, Math.round(h));
    gl.bindTexture(gl.TEXTURE_2D, tex);
    gl.texStorage2D(gl.TEXTURE_2D, tiled ? 1 + Math.floor(Math.log2(Math.max(w, h))) : 1, gl.RGBA8, w, h);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MIN_FILTER, tiled ? gl.LINEAR_MIPMAP_LINEAR : gl.LINEAR);
    for (const k of [gl.TEXTURE_WRAP_S, gl.TEXTURE_WRAP_T]) gl.texParameteri(gl.TEXTURE_2D, k, tiled ? gl.REPEAT : gl.CLAMP_TO_EDGE);
    gl.bindFramebuffer(gl.FRAMEBUFFER, fbo);
    gl.framebufferTexture2D(gl.FRAMEBUFFER, gl.COLOR_ATTACHMENT0, gl.TEXTURE_2D, tex, 0);
    return { tex, fbo, w, h };
  }

  size(w, h, dpr) {
    const gl = this.gl, W = Math.round(w * dpr), H = Math.round(h * dpr);
    Object.assign(this, { w, h, dpr });
    Object.assign(this.canvas, { width: W, height: H });
    for (const t of this.layers ?? []) {
      gl.deleteFramebuffer(t.fbo);
      gl.deleteTexture(t.tex);
      t.buffers?.forEach(b => gl.deleteRenderbuffer(b));
    }
    this.base = this.texture(W, H);
    this.scene = this.texture(W, H);
    this.near = [this.texture(w / 2, h / 2), this.texture(w / 2, h / 2)];
    this.far = [this.texture(w / 6, h / 6), this.texture(w / 6, h / 6)];
    const fbo = gl.createFramebuffer(), samples = Math.min(2, gl.getParameter(gl.MAX_SAMPLES));
    gl.bindFramebuffer(gl.FRAMEBUFFER, fbo);
    const buffers = [[gl.RGBA8, gl.COLOR_ATTACHMENT0], [gl.DEPTH_COMPONENT16, gl.DEPTH_ATTACHMENT]].map(([format, attach]) => {
      const b = gl.createRenderbuffer();
      gl.bindRenderbuffer(gl.RENDERBUFFER, b);
      gl.renderbufferStorageMultisample(gl.RENDERBUFFER, samples, format, W, H);
      gl.framebufferRenderbuffer(gl.FRAMEBUFFER, attach, gl.RENDERBUFFER, b);
      return b;
    });
    this.smooth = { fbo, buffers, w: W, h: H };
    this.layers = [this.base, this.scene, ...this.near, ...this.far, this.smooth];
  }

  into(target) {
    const gl = this.gl, t = target ?? { fbo: null, w: this.canvas.width, h: this.canvas.height };
    gl.bindFramebuffer(gl.FRAMEBUFFER, t.fbo);
    gl.viewport(0, 0, t.w, t.h);
  }
  use(name, textures = {}) {
    const gl = this.gl, { program, at } = this.programs[name];
    gl.useProgram(program);
    Object.entries(textures).forEach(([u, t], i) => {
      gl.activeTexture(gl.TEXTURE0 + i);
      gl.bindTexture(gl.TEXTURE_2D, t.tex);
      gl.uniform1i(at[u], i);
    });
    if (at.uView) gl.uniform2f(at.uView, this.w, this.h);
    if (at.uNight) gl.uniform1f(at.uNight, this.night);
    return at;
  }
  show(shape, mode = this.gl.TRIANGLES) {
    this.gl.bindVertexArray(shape.vao);
    this.gl.drawArrays(mode, 0, shape.count);
  }
  fill() { this.show(this.screen); }

  /* ---- what a crash leaves behind ---- */

  shards(id, k) {
    const pattern = fracture(id, k);
    if (!this.meshes.has(pattern)) this.meshes.set(pattern, this.shape(mesh(pattern.shards), [4]));
    return this.meshes.get(pattern);
  }

  /** Distances to all cracks of a bowl after `k` crashes. Three states of a bowl are kept. */
  seamMap(id, k) {
    const key = `${id}:${k}`;
    let map = this.seams.get(key);
    if (map) return map;
    const mine = [...this.seams.keys()].filter(s => s.startsWith(`${id}:`));
    if (mine.length > 2) {
      map = this.seams.get(mine[0]);
      this.seams.delete(mine[0]);
    } else map = this.texture(SEAM_PIXELS, SEAM_PIXELS);
    this.seams.set(key, map);

    const gl = this.gl;
    this.into(map);
    gl.clearColor(1, 1, 1, 1);
    gl.clear(gl.COLOR_BUFFER_BIT);
    if (!k) return map;
    this.use('seam');
    gl.enable(gl.BLEND);
    gl.blendEquation(gl.MIN);
    for (let j = Math.max(1, k - MAX_SEAMS + 1); j <= k; j++) {
      const age = k - j, { lines } = fracture(id, j), half = age ? -0.0045 - Math.min(age, 4) * 0.0009 : 0.0035;
      // Half width of the gold, less the usual one. Side cracks are hairlines and go after two; the cracks
      // across get no gold at all.
      const drawn = lines.filter(l => l.main || (!l.fine && age < 2)), gold = l => (l.main ? [half, half] : [-0.0096, -0.0112]);
      this.strokes(drawn.map(l => [l.points, ...gold(l)]), age > 0, !age, false);
      if (!age) this.strokes(lines.map(l => [l.points, 0, 0]), false, false, true);
    }
    gl.colorMask(true, true, true, true);
    gl.blendEquation(gl.FUNC_ADD);
    gl.disable(gl.BLEND);
    return map;
  }

  /** Adds lines to a seam map, in the channels named. */
  strokes(lines, ...channels) {
    const gl = this.gl, data = [];
    for (const l of lines) stroked(...l, data);
    const shape = this.shape(new Float32Array(data), [2, 4, 2]);
    gl.colorMask(...channels, false);
    this.show(shape);
    gl.deleteVertexArray(shape.vao);
    gl.deleteBuffer(shape.buffer);
  }

  /** Does the slow part of a break ahead of time, one piece of work a call. True when there was something to do. */
  prepare(id, k) {
    if (!this.meshes.has(fracture(id, k))) return void this.shards(id, k), true;
    if (!this.seams.has(`${id}:${k}`)) return void this.seamMap(id, k), true;
    return false;
  }

  /* ---- drawing ---- */

  /** `changed`: { ground, shadows, all, bowls: the ones that changed by themselves }. */
  draw({ bowls, tear, hoops, scale }, changed) {
    const gl = this.gl;
    for (const b of bowls) this.seamMap(b.id, b.k);
    if (changed.ground) this.drawGround(tear, scale);
    if (changed.shadows || changed.ground) this.drawShadows(bowls, scale);

    const all = changed.ground || changed.shadows || changed.all;
    const areas = all ? [null] : [...changed.bowls].map(b => this.around(b));
    this.into(this.smooth);
    if (!all) gl.enable(gl.SCISSOR_TEST);
    for (const area of areas) {
      if (area) gl.scissor(...area);
      gl.bindFramebuffer(gl.FRAMEBUFFER, this.smooth.fbo);
      this.use('floor', { uGround: this.base, uNear: this.near[0], uFar: this.far[0] });
      this.fill();
      this.drawMarks(bowls, hoops.filter(h => h.a));
      for (const b of bowls) if (!area || touches(area, this.around(b))) this.drawBowl(b);
      gl.bindFramebuffer(gl.READ_FRAMEBUFFER, this.smooth.fbo);
      gl.bindFramebuffer(gl.DRAW_FRAMEBUFFER, this.scene.fbo);
      const { w, h } = this.smooth;
      gl.blitFramebuffer(0, 0, w, h, 0, 0, w, h, gl.COLOR_BUFFER_BIT, gl.NEAREST);
    }
    gl.disable(gl.SCISSOR_TEST);
  }

  /** The part of the canvas a bowl can touch, in pixels from the lower left. */
  around(b) {
    const r = b.r * REACH, x0 = Math.max(0, Math.floor((b.x - r) * this.dpr)), y0 = Math.max(0, Math.floor((this.h - b.y - r) * this.dpr));
    const x1 = Math.min(this.smooth.w, Math.ceil((b.x + r) * this.dpr)), y1 = Math.min(this.smooth.h, Math.ceil((this.h - b.y + r) * this.dpr));
    return [x0, y0, Math.max(0, x1 - x0), Math.max(0, y1 - y0)];
  }

  drawGround(tear, scale) {
    const gl = this.gl;
    this.into(this.base);
    const u = this.use('ground', { uNoise: this.noise });
    gl.uniform2f(u.uTearAt, ...tear.at);
    gl.uniform2f(u.uTearN, ...tear.normal);
    gl.uniform1f(u.uGap, tear.gap);
    gl.uniform1f(u.uSpan, tear.span);
    gl.uniform1fv(u.uCurve, tear.curve);
    gl.uniform1f(u.uScale, scale);
    this.fill();
  }

  drawShadows(bowls, scale) {
    const gl = this.gl;
    this.into(this.near[0]);
    gl.clearColor(0, 0, 0, 1);
    gl.clear(gl.COLOR_BUFFER_BIT);
    const u = this.use('shadow');
    gl.enable(gl.BLEND);
    gl.blendEquation(gl.MAX);
    for (const b of bowls) {
      gl.uniform2f(u.uAt, b.x, b.y);
      gl.uniform1f(u.uR, b.r);
      gl.uniform1f(u.uWhole, b.whole ? 1 : 0);
      this.pieces(u, b);
    }
    gl.blendEquation(gl.FUNC_ADD);
    gl.disable(gl.BLEND);
    const blur = (from, to, x, y) => {
      this.into(to);
      gl.uniform2f(this.use('blur', { uTex: from }).uStep, x / this.w, y / this.h);
      this.fill();
    };
    const [n0, n1] = this.near, [f0, f1] = this.far;
    blur(n0, f1, 2.4 * scale, 0);
    blur(f1, f0, 0, 2.4 * scale);
    blur(f0, f1, 3.4 * scale, 0);
    blur(f1, f0, 0, 3.4 * scale);
    blur(n0, n1, scale, 0);
    blur(n1, n0, 0, scale);
  }

  drawMarks(bowls, hoops) {
    const gl = this.gl, spilt = bowls.filter(b => b.spill > 0);
    if (!spilt.length && !hoops.length) return;
    gl.enable(gl.BLEND);
    if (spilt.length) {
      gl.blendFunc(gl.DST_COLOR, gl.ZERO);
      const u = this.use('stain', { uNoise: this.noise });
      for (const b of spilt) {
        gl.uniform2f(u.uAt, b.x, b.y);
        gl.uniform1f(u.uR, b.r);
        gl.uniform1f(u.uTerm, b.spillTerm);
        gl.uniform1f(u.uGrow, b.spill);
        gl.uniform1f(u.uFade, b.spillFade);
        gl.uniform1f(u.uSeed, b.id + b.k * 0.37);
        this.show(this.square, gl.TRIANGLE_STRIP);
      }
    }
    if (hoops.length) {
      gl.blendFunc(gl.ONE, gl.ONE_MINUS_SRC_ALPHA);
      const u = this.use('hoop');
      for (const h of hoops) {
        gl.uniform2f(u.uAt, h.x, h.y + h.r * 0.1);
        gl.uniform1f(u.uR, h.r);
        gl.uniform1f(u.uPx, 1 / (h.r * this.dpr));
        gl.uniform1f(u.uA, h.a);
        this.show(this.square, gl.TRIANGLE_STRIP);
      }
    }
    gl.disable(gl.BLEND);
  }

  /** Sends where the pieces are, and draws them: one call, broken or whole. */
  pieces(u, b) {
    const gl = this.gl, at = b.whole ? STILL : poses(fracture(b.id, b.k), b.t, b.home);
    gl.uniformMatrix3fv(u.uTurn, false, at.turn);
    gl.uniform4fv(u.uCentre, at.centre);
    gl.uniform4fv(u.uMove, at.move);
    this.show(b.whole ? this.bowl : this.shards(b.id, b.k));
  }

  drawBowl(b) {
    const gl = this.gl, place = u => {
      gl.uniform2f(u.uAt, b.x, b.y);
      gl.uniform1f(u.uR, b.r);
      gl.uniform1f(u.uSeed, b.id);
      gl.uniform1f(u.uDim, b.dim);
      gl.uniform3fv(u.uTint, b.tint);
    };
    if (b.wall > 0) {
      const u = this.use('wall', { uNoise: this.noise });
      place(u);
      gl.uniform1f(u.uWall, b.wall);
      this.show(this.wall);
    }
    const u = this.use('bowl', { uNoise: this.noise, uSeams: this.seamMap(b.id, b.k) });
    place(u);
    gl.uniform3fv(u.uPool, b.pool);
    gl.uniform4fv(u.uStroke, b.strokes);
    const { hit } = b.k ? fracture(b.id, b.k) : { hit: { x: 0, y: 0 } };
    gl.uniform2f(u.uHit, hit.x, hit.y);
    for (const k of ['Open', 'Crack', 'Lacquer', 'Gold', 'Shine', 'Ink', 'InkTerm', 'Ripple']) gl.uniform1f(u[`u${k}`], b[k[0].toLowerCase() + k.slice(1)]);
    gl.uniform1f(u.uPx, 1 / (b.r * this.dpr));
    if (!b.whole) {
      gl.enable(gl.DEPTH_TEST);
      gl.depthFunc(gl.LEQUAL);
      gl.clear(gl.DEPTH_BUFFER_BIT);
    }
    this.pieces(u, b);
    gl.disable(gl.DEPTH_TEST);
  }

  /** Puts the scene on the screen, with the messages on top. */
  present(drops) {
    const gl = this.gl;
    this.into(null);
    this.use('copy', { uTex: this.scene });
    this.fill();
    if (!drops.length) return;
    gl.enable(gl.BLEND);
    gl.blendFunc(gl.ONE, gl.ONE_MINUS_SRC_ALPHA);
    const u = this.use('drop', { uTex: this.scene, uNoise: this.noise });
    for (const d of drops) {
      gl.uniform3f(u.uP, d.x, d.y, d.r);
      gl.uniform2f(u.uDir, d.dx, d.dy);
      gl.uniform1f(u.uKind, d.paint);
      gl.uniform1f(u.uTerm, d.term);
      gl.uniform1f(u.uA, d.a);
      this.show(this.square, gl.TRIANGLE_STRIP);
    }
    gl.disable(gl.BLEND);
  }
}

const touches = (a, b) => a[0] < b[0] + b[2] && b[0] < a[0] + a[2] && a[1] < b[1] + b[3] && b[1] < a[1] + a[3];

/** Strips of the near half of the outer wall, foot first, so that what is nearer covers what is farther. */
function outerWall() {
  const v = [], N = 48, M = 14, angle = i => Math.PI * (-0.12 + (1.24 * i) / N);
  for (let j = M; j > 0; j--) for (let i = 0; i < N; i++) {
    const [a, b, t, s] = [angle(i), angle(i + 1), j / M, (j - 1) / M];
    v.push(a, t, b, t, b, s, a, t, b, s, a, s);
  }
  return new Float32Array(v);
}

/** Two triangles around each segment of a line, wide enough for the distance to be measured. */
function stroked(points, w0, w1, out) {
  const M = 0.17;
  for (let i = 1; i < points.length; i++) {
    const a = points[i - 1], b = points[i], l = Math.hypot(b.x - a.x, b.y - a.y) || 1, x = ((b.x - a.x) / l) * M, y = ((b.y - a.y) / l) * M;
    const corner = [[a.x - x - y, a.y - y + x], [a.x - x + y, a.y - y - x], [b.x + x - y, b.y + y + x], [b.x + x + y, b.y + y - x]];
    const width = j => w0 + ((w1 - w0) * j) / points.length;
    for (const c of [0, 1, 2, 2, 1, 3]) out.push(...corner[c], a.x, a.y, b.x, b.y, width(i - 1), width(i));
  }
}
