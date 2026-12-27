// The page: what the hands do, and one loop that runs only while something moves.
import { Bowls, Drops, leaderOf } from './bowls.js';
import { BUGS, plantedIn } from './bugs.js';
import { Lab } from './engine.js';
import { FlatTable } from './flat.js';
import { FALL, SETTLED } from './fracture.js';
import { Guide } from './guide.js';
import { Live, served, signpost } from './live.js';
import { copy, pack, unpack } from './share.js';
import { sound } from './sound.js';
import { Table } from './table.js';
import { sideOf } from './tear.js';
import { Timeline } from './timeline.js';
import { BUGS_ICON, CUT, FREEZE, JOIN, PAUSE, PLAY, SEND, SOUND_OFF, SOUND_ON } from './icons.js';
import { JUST_NOW, LEGEND, LONGEST, answered, boast, broken, canDecide, clock, culprit, escape, forked, held, leaf, logRows, note, role, rowsOf, runRow, story, tookOver, truth, workerRows, worldRows } from './words.js';

const $ = id => document.getElementById(id);
const query = new URLSearchParams(location.search);
const calm = matchMedia('(prefers-reduced-motion: reduce)'), darkRoom = matchMedia('(prefers-color-scheme: dark)');
const START = { seed: 20260, nodes: 5, workers: 3, load: 24, auto_approve: false, timing: 'lab', mutants: [], ops: [] };
/** Seconds of history before the page opens, so that there are strokes to see. */
const HEAD_START = 15;
/** A view is read this often while time runs; between two, only the picture moves. */
const BEAT = 0.045;
const SPEEDS = [[1, '1×'], [4, '4×'], [0.25, '¼×']];

async function simulate() {
  const lab = await Lab.load();
  await lab.open(START, HEAD_START * 1e6);
  return lab;
}
/** The real cluster, where `kin lab` serves the page next to one. The page opens on it if it answers. */
const live = served ? new Live() : null;
let lab = (await live?.open().catch(() => null)) ?? (await simulate()), simulation = lab.real ? null : lab;

const plate = $('plate'), drops = new Drops();
let guide = new Guide(query.has('skip'));
let bowls, table, playing = true, speed = 0, dirty = true, wordsAt = 0;
/** The rule that broke and stopped time, or null. */
let stopped = null;
/** A planted bug at work: { bug, plan, state: 'planted' | 'trying' | 'hunting' | 'caught' | 'unhurt' | 'shared' }. The
 * last is one that came with the history of somebody else. */
let trial = null;
/** Time runs slowly up to here, on the way to a broken rule. */
let slowUntil = 0;
/** 'bugs' | 'share' | null: what lies open under the buttons. */
let unfolded = null;
/** Grows when another scenario is opened. What was begun before that has nothing to say any more. */
let era = 0;
let arming = false, seen = { colours: 0, term: 0, explained: false };
/** Did the visitor freeze a worker? Then the tour makes room for what becomes of it. */
let froze = false;
/** Something to say until a time: { say, until, hint }. A hint answers what the hand just did and goes before all but a
 * broken rule. */
let message = null;
const tell = (say, seconds, hint = false) => { message = { say, hint, until: performance.now() + seconds * 1000 }; };

/* ---- the table ---- */

/** Gives a table that draws on this canvas in WebGL2, or else one of plain shapes on a new canvas. */
function makeTable(canvas) {
  try {
    table = new Table(canvas);
    $('table').replaceWith(canvas);
  } catch (why) {
    flatten(why.message);
  }
}

function flatten(why) {
  console.info(`Drawing without WebGL2: ${why}`);
  const canvas = $('table').cloneNode();
  $('table').replaceWith(canvas);
  table = new FlatTable(canvas);
  for (const c of [canvas, table.scene]) c.addEventListener('contextrestored', touch);
}

/** The process that draws in 3D can die, on a phone that is short of memory again and again. Plain shapes stand in
 * until the browser gives the context back. It may never do that. */
function guard(canvas) {
  canvas.addEventListener('webglcontextlost', e => {
    if ($('table') !== canvas) return;
    e.preventDefault();
    flatten('the context was lost');
    measure();
  });
  canvas.addEventListener('webglcontextrestored', () => {
    makeTable(canvas);
    measure();
  });
}

/** A slow machine gets fewer pixels, not fewer frames, and plain shapes where that is not enough. `gap`: milliseconds
 * from frame to frame. */
function lighten(gap) {
  const next = [1.5, 1.25, 1].find(p => p < table.dpr);
  if (next && (gap < 100 || !table.gl)) finest = next;
  else if (table.gl && gap > 50) {
    const { gl } = table;
    finest = 1.5;
    flatten(`${Math.round(gap)} ms a frame`);
    // Without anybody who wants it back this frees its memory.
    gl.getExtension('WEBGL_lose_context')?.loseContext();
  } else return;
  measure();
}

let hits = [], tags = [], mends = [], boxes = [], finest = 2;
function setTable() {
  JUST_NOW.us = 5 * lab.pace;
  for (const e of [...hits, ...tags, ...mends]) e.remove();
  bowls = new Bowls(lab.view.nodes.length);
  painted.clear();
  const make = (tag, cls, click) => bowls.all.map((_, i) => {
    const e = document.createElement(tag);
    e.className = cls;
    if (click) e.onclick = () => click(i);
    plate.append(e);
    return e;
  });
  hits = make('button', 'bowl', tapBowl);
  tags = make('div', 'tag');
  mends = make('button', 'mend', tapBowl);
  tags.forEach(t => t.setAttribute('aria-hidden', 'true'));
  mends.forEach((m, i) => {
    m.textContent = 'Mend';
    m.setAttribute('aria-label', `Mend bowl ${i + 1}`);
    m.hidden = true;
  });
  bowls.heard = (what, bowl) => {
    sound.play(what);
    if (what === 'burst') navigator.vibrate?.(bowl.ink || bowl.spillTerm >= 0 ? [16, 40, 24] : 18);
  };
  drops.clear();
  measure();
}

const night = () => (document.documentElement.dataset.theme ? document.documentElement.dataset.theme === 'dark' : darkRoom.matches);

/** Is the text under the table, and not beside it? */
const stacked = () => $('leaf').offsetTop > 0;

/** Keeps room for the longest sentence, so that the buttons under it stand still, and says how much is left for the
 * table. Letters may be any size, so this has to be measured. */
function makeRoom() {
  const say = $('say'), ruler = document.createElement('div'), set = (name, px) => document.documentElement.style.setProperty(name, `${px}px`);
  ruler.className = 'say ruler';
  ruler.style.width = `${say.clientWidth}px`;
  say.after(ruler);
  const tall = Math.max(...LONGEST.map(([title, more], i) => {
    ruler.innerHTML = `${i ? '' : '<button class="aside">Skip the tour</button>'}<h2>${title}</h2><p>${more}</p>`;
    return ruler.offsetHeight;
  }));
  ruler.remove();
  document.documentElement.style.removeProperty('--dock');
  let room = tall;
  if (stacked()) {
    const dock = $('dock').offsetHeight, others = say.offsetTop - $('leaf').offsetTop + $('acts').offsetHeight;
    // Huge letters on a small screen: rather buttons that move now and then than a table for dolls.
    room = Math.min(tall, Math.max(100, innerHeight - dock - others - 280));
    set('--dock', dock);
    set('--under', others + room);
  }
  set('--say', room);
}

function measure() {
  makeRoom();
  const w = plate.clientWidth, h = plate.clientHeight;
  if (!w || !h) return;
  const box = e => ({ x: e.offsetLeft, y: e.offsetTop, w: e.offsetWidth, h: e.offsetHeight });
  boxes = [box($('name')), box($('truth'))];
  boxes[0].h -= 12;
  bowls.layout(w, h, boxes);
  const phone = matchMedia('(pointer: coarse)').matches || w < 600;
  table.size(w, h, Math.min(devicePixelRatio || 1, phone ? Math.min(finest, 1.5) : finest));
  table.night = night() ? 1 : 0;
  table.warm?.();
  timeline.resize();
  $('trace').setAttribute('viewBox', `0 0 ${w} ${h}`);
  touch();
}

/** Something changed that the loop cannot know. */
function touch() {
  dirty = true;
  wordsAt = 0;
  wake();
}

/* ---- acting on the world ---- */

async function act(op) {
  if (message?.hint) message = null;
  const news = await lab.act(op);
  if (news) tell(lab.real ? news.map(escape) : forked(lab.tree.length), 5.2);
  else if (['submit', 'signal'].includes(op.op) && !canDecide(lab.view)) tell(held(op), 5.2, true);
  else if (guide.on && answered(op, lab.view)) tell(answered(op, lab.view), 4, true);
  if (!stopped) play(true);
  touch();
}

function tapBowl(i) {
  if (arming) disarm();
  const n = lab.view.nodes[i];
  release();
  act(n.up ? { op: 'crash_node', node: n.id, torn: false } : { op: 'restart_node', node: n.id });
}

/** Did the visitor stop time with the button? Otherwise it runs whenever nothing holds it. */
let paused = false;
function play(on) {
  playing = on;
  if (on) paused = false;
  $('play').innerHTML = on ? PAUSE : PLAY;
  $('play').setAttribute('aria-label', on ? 'Pause' : 'Play');
  wake();
}

/** Lets time run again after a rule broke. */
function release() {
  if (!stopped) return;
  stopped = null;
  touch();
}

async function seek(at) {
  await lab.seek(at);
  drops.clear();
  touch();
}

/* ---- cutting the network ---- */

/** The line a finger draws: { id, box, points, live: does it cut?, far: did it leave its place? }. */
let trace = null;
/** The last touch was a line, so what it ended on was not tapped. */
let drew = false;
function dropTrace() {
  trace = null;
  $('trace').firstElementChild.setAttribute('d', '');
}
/** Is a line asked for? Then a finger that goes up or down draws, too, where it would scroll the page otherwise. */
const wantsLine = () => arming || (guide.on && guide.stage === 'cut');
function arm() {
  arming = true;
  message = null;
  plate.classList.add('cutting');
  touch();
}
function disarm() {
  arming = false;
  plate.classList.remove('cutting');
  touch();
}

function cutAlong(path) {
  const sides = bowls.homes.map(p => sideOf(path, p)), ids = s => lab.view.nodes.filter((_, i) => sides[i] === s).map(n => n.id);
  const groups = [ids(1), ids(-1)];
  if (!groups[0].length || !groups[1].length) {
    tell(['Draw between the bowls.', 'The line has to leave at least one bowl on each side.'], 3.5, true);
    return touch();
  }
  bowls.drawn = path;
  release();
  disarm();
  act({ op: 'partition', groups });
}

/** The cut nobody drew: the leader and a neighbour on one side. */
function cutForMe() {
  const { nodes } = lab.view, n = nodes.length, lead = Math.max(0, nodes.indexOf(leaderOf(lab.view))), few = (n - 1) >> 1;
  const mine = Array.from({ length: few }, (_, i) => nodes[(lead + i) % n].id);
  release();
  disarm();
  act({ op: 'partition', groups: [mine, nodes.map(x => x.id).filter(id => !mine.includes(id))] });
}

plate.addEventListener('pointerdown', e => {
  drew = false;
  // Two fingers want something else.
  if (!e.isPrimary) return dropTrace();
  if (e.button) return;
  const box = plate.getBoundingClientRect();
  trace = { id: e.pointerId, box, points: [{ x: e.clientX - box.left, y: e.clientY - box.top }], live: arming, far: false };
});
plate.addEventListener('pointermove', e => {
  if (trace?.id !== e.pointerId) return;
  const { points, box } = trace, p = { x: e.clientX - box.left, y: e.clientY - box.top }, a = points[0], last = points.at(-1);
  if (Math.hypot(p.x - last.x, p.y - last.y) < 4) return;
  points.push(p);
  // A finger that scrolls the page is taken away from us with `pointercancel`. All others draw.
  if (!trace.far && Math.hypot(p.x - a.x, p.y - a.y) >= 14) {
    trace.live = trace.far = drew = true;
    plate.setPointerCapture(e.pointerId);
  }
  if (!trace.live) return;
  $('trace').firstElementChild.setAttribute('d', `M${points.map(q => `${q.x.toFixed(1)} ${q.y.toFixed(1)}`).join('L')}`);
});
function endTrace(e) {
  if (trace?.id !== e.pointerId) return;
  const { points, far } = trace, a = points[0], b = points.at(-1), long = Math.hypot(b.x - a.x, b.y - a.y);
  dropTrace();
  if (e.type !== 'pointerup' || !far) return;
  if (long > Math.min(bowls.w, bowls.h) * 0.3) return cutAlong(points);
  tell(['That line is too short.', 'Draw from one side of the table to the other.'], 3.5, true);
  touch();
}
plate.addEventListener('pointerup', endTrace);
plate.addEventListener('pointercancel', endTrace);
// A line that ends on a bowl is no tap. While a line is awaited, neither is a touch. Keys (`detail` 0) always count.
plate.addEventListener('click', e => e.detail && (drew || arming) && e.target.closest(drew ? '.bowl, .mend, a' : '.bowl') && (e.stopPropagation(), e.preventDefault()), true);

/* ---- the buttons ---- */

$('doCut').onclick = () => {
  if (lab.view.cuts.length) {
    release();
    act({ op: 'heal' });
  } else if (arming) cutForMe();
  else arm();
};
const frozen = () => lab.real && lab.view.workers.find(w => w.state === 'paused');
$('doFreeze').onclick = () => frozen() ? act({ op: 'restart_worker', worker: frozen().id }) : freeze(lab.view.workers.find(w => w.state === 'busy') ?? lab.view.workers.find(w => w.state === 'idle'));
const AGENTS = ['refund', 'trip', 'research'];
let sent = 0;
// Without an input the lab makes one up.
$('doSend').onclick = () => act({ op: 'submit', agent: AGENTS[sent++ % 3], input: '' });
$('doBug').onclick = () => show(unfolded === 'bugs' ? null : 'bugs');

function freeze(worker) {
  if (!worker) return;
  froze = true;
  act({ op: 'pause_worker', worker: worker.id, us: 12 * lab.pace });
}

$('workers').onclick = e => {
  const { freeze: cold, wake: back } = e.target.dataset;
  if (cold) freeze({ id: Number(cold) });
  if (back) act({ op: 'restart_worker', worker: Number(back) });
};

let lit = null;
/** Which strokes belong to a run, as far as seen: an entry was added and exactly one run changed. */
const painted = new Map();
function watch(before, after) {
  const top = view => Math.max(...view.nodes.map(n => n.applied)), state = r => r && `${r.status} ${r.epoch} ${r.steps.length} ${r.steps.at(-1)?.state}`;
  if (top(after) !== top(before) + 1) return;
  const moved = after.runs.filter(r => state(r) !== state(before.runs.find(b => b.id === r.id)));
  if (moved.length === 1) painted.set(moved[0].id, (painted.get(moved[0].id) ?? new Set()).add(top(after)));
}
$('runs').onclick = e => {
  const { answer, run } = e.target.closest('[data-answer]')?.dataset ?? {};
  if (answer) return act({ op: 'signal', run: Number(run), name: 'approve', payload: answer });
  // Which entry belongs to which run is only known in the simulation.
  if (lab.real) return;
  const id = Number(e.target.closest('.run')?.dataset.id);
  lit = lit === id ? null : id;
  touch();
};

$('play').onclick = () => {
  if (stopped) release();
  play(!playing);
  paused = !playing;
};
$('pace').onclick = () => {
  speed = (speed + 1) % SPEEDS.length;
  $('pace').textContent = SPEEDS[speed][1];
};
$('now').onclick = async () => {
  release();
  await seek(lab.here.end);
  play(true);
};
$('sound').onclick = () => {
  const on = sound.toggle();
  $('sound').innerHTML = on ? SOUND_ON : SOUND_OFF;
  $('sound').setAttribute('aria-pressed', on);
  $('sound').setAttribute('aria-label', on ? 'Sound is on' : 'Sound is off');
};
$('share').onclick = () => show(unfolded === 'share' ? null : 'share');
$('howto').onclick = e => {
  e.preventDefault();
  $('key').scrollIntoView({ behavior: calm.matches ? 'auto' : 'smooth' });
};

/** Where the finger is on the line of time, until the lab has been there. */
let wanted = null, chase = null;
async function chaseFinger() {
  while (wanted != null) {
    const at = wanted;
    wanted = null;
    await seek(at);
  }
  chase = null;
}
const timeline = new Timeline($('line'), $('bubble'), {
  seek: at => {
    wanted = at;
    release();
    chase ??= chaseFinger();
  },
  show: async id => {
    await lab.show(id);
    drops.clear();
    touch();
  },
  hold: async on => {
    if (on) return play(false);
    await chase;
    if (timeline.dragging) return;
    play(!paused && !lab.past);
    touch();
  },
});

/* ---- what lies open under the buttons ---- */

function show(what) {
  unfolded = what;
  const p = $('panel');
  p.hidden = !what;
  if (what === 'bugs') {
    p.innerHTML = `<div class="panel-head"><h2>Plant a bug</h2><button class="link" data-close>Close</button></div><p class="sub">Take one safeguard out. A checker watches every step and stops time at the first broken rule.</p><div class="rows">${BUGS.map((b, i) => `<button class="row" data-plant="${i}"><span><b>${b.name}</b><small>${b.what}</small></span></button>`).join('')}</div>`;
  }
  if (what === 'share') openShare(p);
  if (what) p.scrollIntoView({ block: 'nearest', behavior: calm.matches ? 'auto' : 'smooth' });
  touch();
}

async function openShare(p) {
  p.innerHTML = `<div class="panel-head"><h2>Share what happened</h2><button class="link" data-close>Close</button></div><p class="sub">This text holds the whole history: whoever pastes it here sees the same, to the last stroke.</p><textarea id="out" readonly aria-label="Your history as text"></textarea><div class="reply"><button class="solid" data-copy>Copy</button></div><p class="sub" style="margin-top:18px">Got one from somebody?</p><textarea id="in" aria-label="Paste a history" placeholder="Paste it here"></textarea><div class="reply"><button class="link" data-replay>Play it</button></div><p class="sub" id="shareNote" role="status"></p>`;
  told = '';
  writeShare();
}

/** The state that the text in the panel tells of, and the promise that it is there. */
let told = '', telling = null;
/** Keeps that text up to date while the panel lies open: things go on beside it. Only somebody who has just selected it
 * to copy it by hand is left alone, unless they press the button (`now`). */
function writeShare(now = false) {
  const { here } = lab, state = `${era} ${here.id} ${here.ops.length} ${Math.floor(here.end / lab.pace)}`, out = $('out');
  if (unfolded !== 'share' || state === told || (!now && document.activeElement === out && out.selectionStart < out.selectionEnd)) return telling;
  told = state;
  return (telling = (async () => {
    const history = await lab.export(), line = boast(lab.view, history.scenario.ops, lab.here.violations > 0, plantedIn(history.scenario.mutants)), code = await pack(history);
    if (told === state && $('out')) $('out').value = `${line} Paste this into Kintsugi to see it happen:\n${code}`;
  })());
}

$('panel').onclick = async e => {
  const at = e.target.closest('button');
  if (!at) return;
  if ('close' in at.dataset) return show(null);
  if (at.dataset.plant) return plant(BUGS[at.dataset.plant]);
  const answer = text => {
    if (!$('shareNote')) return;
    $('shareNote').textContent = text;
    $('shareNote').scrollIntoView({ block: 'nearest' });
  };
  if ('copy' in at.dataset) {
    await writeShare(true);
    const done = await copy($('out'));
    if (done) $('out').blur();
    answer(done ? 'Copied.' : 'Press Ctrl+C, or hold the text and choose Copy.');
  }
  if ('replay' in at.dataset) {
    try {
      const { scenario, end } = await unpack($('in').value);
      let bug = null;
      const mine = await load(scenario, end, () => {
        show(null);
        bug = plantedIn(scenario.mutants ?? []);
        trial = bug && { bug, state: 'shared' };
        stopped = null;
        guide.end();
      });
      if (!mine) return;
      // From a little before the first thing somebody did.
      await seek((scenario.ops[0]?.at ?? 0) - 4 * lab.pace);
      scrollTo({ top: 0 });
      play(true);
      tell(['This is what happened there.', bug ? `It plays again now, with the bug that was planted there: ${bug.name.toLowerCase()}.` : 'It plays again now. Take over whenever you like.'], 6, true);
    } catch (why) {
      answer(why.message);
    }
  }
};

/** Opens a scenario and lets it run until `end`, a slice at a time. False if something else was opened meanwhile. Throws
 * if the lab refuses it: then all stays as it was. `opened` is called as soon as the lab has taken it. */
async function load(scenario, end, opened = () => {}) {
  const mine = ++era, ran = playing;
  play(false);
  message = { say: ['One moment.', 'The lab plays it through once.'], until: Infinity };
  try {
    try {
      await lab.open(scenario);
    } catch (why) {
      if (era === mine && ran) play(true);
      const [said] = why.message.replace(/^open: /, '').split(/, expected | at line /);
      throw new Error(`This page cannot play that history. It may come from a newer version. The lab says: ${said}.`);
    }
    if (era !== mine) return false;
    opened();
    setTable();
    while (lab.view.now < end) {
      await lab.advance(Math.min(end - lab.view.now, 2 * lab.pace));
      if (era !== mine) return false;
      await new Promise(r => setTimeout(r));
    }
  } finally {
    if (era === mine) message = null;
  }
  bowls.fresh = true;
  return true;
}

/* ---- the planted bug ---- */

/** A new table, with a bug or without. */
async function begin(scenario) {
  const mine = ++era;
  message = stopped = null;
  slowUntil = violations = 0;
  play(false);
  await lab.open(scenario, HEAD_START * 1e6);
  if (era !== mine) return;
  setTable();
  play(true);
}

/** From the real cluster to the simulation and back. */
async function visit(real) {
  const mine = ++era;
  if (arming) disarm();
  show(null);
  play(false);
  message = { say: ['One moment.', real ? 'Looking for the real cluster.' : 'The lab opens.'], until: Infinity };
  try {
    if (real) await live.open();
    else if (!simulation) simulation = await simulate();
    // Without its story a planted bug only confuses.
    else if (simulation.scenario.mutants.length) await simulation.open(START, HEAD_START * 1e6);
  } catch {
    if (era !== mine) return;
    message = { say: ['The real cluster does not answer.', 'Is kin lab still running?'], until: performance.now() + 5200 };
    return play(true);
  }
  if (era !== mine) return;
  if (!real) live.close();
  lab = real ? live : simulation;
  message = stopped = trial = lit = null;
  froze = false;
  slowUntil = 0;
  violations = lab.view.violations.length;
  seen = { colours: 0, term: 0, explained: false };
  guide = new Guide(query.has('skip'));
  for (const row of rows.values()) row.element.remove(), written.delete(row.element);
  rows.clear();
  furnish();
  setTable();
  play(true);
}

/** Offers what the world at hand has. */
function furnish() {
  document.body.classList.toggle('real', !!lab.real);
  for (const id of ['doBug', 'share', 'pace']) $(id).hidden = !!lab.real;
  $('line').tabIndex = lab.real ? -1 : 0;
  if (lab.real) speed = 0;
  $('pace').textContent = SPEEDS[speed][1];
  if (served) signpost(!!lab.real, visit);
}

function plant(bug) {
  show(null);
  guide.end();
  trial = { bug, state: 'planted' };
  for (const e of [globalThis, $('leaf')]) e.scrollTo({ top: 0, behavior: calm.matches ? 'auto' : 'smooth' });
  return begin({ ...START, load: bug.load, mutants: [bug.id] });
}

function unplant() {
  trial = null;
  return begin(START);
}

function tryIt() {
  trial.plan = trial.bug.plan();
  trial.state = 'trying';
  trial.acted = performance.now();
  play(true);
  touch();
}

/** Lets the plan act on the newest view. */
async function follow() {
  const mine = trial;
  if (mine?.state !== 'trying' || lab.past) return;
  for (;;) {
    const { value: op, done } = mine.plan.next(lab.view);
    if (done) return void hunt();
    if (!op) return;
    await lab.act(op);
    if (trial !== mine) return;
    mine.acted = performance.now();
  }
}

/** The plan did not hit. Search other histories for one where the bug does harm. */
async function hunt() {
  const mine = trial;
  mine.state = 'hunting';
  play(false);
  touch();
  // Not the same ones for everybody.
  const found = await lab.hunt(mine.bug.id, Math.floor(Math.random() * 1e6), 400, () => trial === mine);
  if (trial !== mine) return;
  if (!found) {
    mine.state = 'unhurt';
    return touch();
  }
  if (await load(found.scenario, found.violation.at)) caught();
}

function caught() {
  const v = lab.view.violations[0];
  if (!v) return;
  if (trial) trial.state = 'caught';
  stopped = v;
  play(false);
  touch();
  if (lab.view.now > v.at + 2000) return seek(v.at + 1000);
}

/** Goes back a little and plays up to the broken rule, slowly. */
async function theMoment() {
  const { at } = stopped;
  stopped = null;
  await seek(at - 2.5 * lab.pace);
  slowUntil = at;
  play(true);
}

$('aside').onclick = () => {
  if (arming) disarm();
  else if (trial) unplant();
  else guide.end();
  touch();
};
$('reply').onclick = e => {
  const what = e.target.dataset.do;
  if (what === 'try') tryIt();
  if (what === 'moment') theMoment();
  if (what === 'on') { release(); play(true); }
  if (what === 'unplant') unplant();
  touch();
};

/* ---- words ---- */

const written = new WeakMap();
function put(element, html) {
  if (written.get(element) === html) return false;
  written.set(element, html);
  element.innerHTML = html;
  return true;
}

/** What to say, what to offer, and where to point. */
function sentence(dt) {
  const { view } = lab, offer = (what, label, solid) => `<button class="${solid ? 'solid' : 'link'}" data-do="${what}">${label}</button>`;
  if (stopped) {
    const { bowl, run } = culprit(stopped), text = escape(stopped.text);
    return { say: [`${broken(stopped, view)}.`, `The checker says: ${text}. Time stopped here.${trial ? ` The planted bug: ${trial.bug.name.toLowerCase()}.` : ''}`], bad: true, at: bowl, run, offers: offer('moment', 'Show me the moment', true) + (trial ? offer('unplant', 'Take the bug out') : offer('on', 'Go on')) };
  }
  if (message && performance.now() > message.until) message = null;
  if (message?.hint) return { say: message.say, aside: arming ? 'Leave it whole' : '' };
  if (slowUntil) return { say: ['Slowly now.', 'Time runs up to the moment where the rule breaks.'] };
  if (arming) return { say: ['Draw a line across the table.', 'It tears where you draw, around the bowls. Or press Cut again and I choose.'], aside: 'Leave it whole' };
  if (trial) {
    const { bug, state } = trial;
    if (state === 'planted') return { say: [`Planted: ${bug.name.toLowerCase()}.`, bug.what], offers: offer('try', bug.go, true) + offer('unplant', 'Take the bug out') };
    if (state === 'hunting') return { say: ['Looking for a history where it does harm.', 'The checker plays many worlds and keeps the one that breaks.'], offers: offer('unplant', 'Take the bug out') };
    if (state === 'unhurt') return { say: ['No harm found this time.', 'Most histories survive this bug. That is what makes it a bad one. Try again, or play with it yourself.'], offers: offer('try', bug.go, true) + offer('unplant', 'Take the bug out') };
    if (state === 'trying') return { say: bug.now, aside: 'Take it out' };
  }
  if (lab.real && lab.lost) return { say: lab.lost };
  if (message) return { say: message.say };
  // It was caught, or it came with a history of somebody else.
  if (trial) return { say: [`A bug is planted here: ${trial.bug.name.toLowerCase()}.`, trial.bug.what], offers: offer('unplant', 'Take the bug out') };
  if (lab.past && !playing && !lab.real) return { say: [`This is ${clock(view.now)}. You can change it.`, `Do anything here and ${lab.tree.length > 1 ? 'another' : 'a second'} history begins.`] };
  const step = guide.next(view, bowls, dt);
  if (step && !(froze && tookOver(view))) return { ...step, aside: 'Skip the tour' };
  return { say: story(view, bowls, seen), bad: !!lab.real && view.violations.length > 0, aside: step ? 'Skip the tour' : '' };
}

let saidAt = 0;
function speak(now) {
  const { say, bad = false, at = null, run = null, offers = '', aside = '' } = sentence(saidAt ? Math.min(1, (now - saidAt) / 1000) : 0);
  saidAt = now;
  put($('words'), `<h2>${say[0]}</h2><p>${say[1] ?? ''}</p>`);
  put($('reply'), offers);
  put($('aside'), aside);
  $('aside').hidden = !aside;
  $('say').classList.toggle('bad', bad);
  $('doCut').classList.toggle('here', at === 'cut');
  pointed = { bowl: typeof at === 'number' && at >= 0 ? at : null, bad, run };
}
let pointed = { bowl: null, bad: false, run: null };

const ACTIONS = [
  ['doCut', () => (lab.view.cuts.length ? [JOIN, 'Join the network', true] : arming ? [CUT, 'Cut it for me', true] : [CUT, 'Cut the network', false])],
  ['doFreeze', () => frozen() ? [FREEZE, `Wake worker ${frozen().id}`, true] : [FREEZE, 'Freeze a worker', lab.view.workers.some(w => w.state === 'paused')]],
  ['doSend', () => [SEND, 'Send an agent', false]],
  ['doBug', () => [BUGS_ICON, trial ? 'Another bug' : 'Plant a bug', !!trial || unfolded === 'bugs']],
];

const rows = new Map();
function write(now) {
  const { view } = lab, line = truth(view);
  speak(now);
  writeShare();
  plate.classList.toggle('lines', wantsLine());
  if (put($('truth'), line.lines.map(l => `<span>${escape(l)}</span>`).join(''))) $('truth').classList.toggle('bad', line.bad);
  for (const [id, state] of ACTIONS) {
    const [icon, label, on] = state();
    put($(id), icon + label);
    $(id).setAttribute('aria-pressed', on);
  }
  $('doCut').disabled = view.nodes.length < 2;
  $('doFreeze').disabled = !frozen() && !view.workers.some(w => ['busy', 'idle'].includes(w.state));

  const shown = rowsOf(view, pointed.run), list = $('runs');
  $('nobody').hidden = shown.length > 0;
  shown.forEach((r, i) => {
    let row = rows.get(r.id);
    if (!row) {
      row = { element: document.createElement('div'), done: r.steps.filter(s => s.state === 'done').length };
      row.element.dataset.id = r.id;
      rows.set(r.id, row);
    }
    const done = r.steps.filter(s => s.state === 'done').length;
    if (done > row.done && playing && row.element.isConnected) sendUp(row.element, done);
    put(row.element, runRow(r, view, row.done));
    put(row.element.querySelector('.note'), note(r, view));
    row.done = done;
    row.element.className = `run${r.needs_approval ? ' ask' : ''}${pointed.run === r.id ? ' hurt' : ''}${lit === r.id ? ' lit' : ''}`;
    if (list.children[i] !== row.element) list.insertBefore(row.element, list.children[i] ?? null);
  });
  for (const [id, row] of rows) if (!shown.some(r => r.id === id)) {
    row.element.remove();
    rows.delete(id);
  }
  bowls.mark = painted.get(lit) ?? null;

  put($('workers'), workerRows(view));
  put($('world'), worldRows(view));
  put($('log'), logRows(view));
  $('now').hidden = !lab.past || !!stopped;
  put($('when'), lab.real ? lab.when(playing) : lab.past ? `${clock(view.now)} of ${clock(lab.here.end)}` : lab.tree.length > 1 ? `History ${lab.tree.indexOf(lab.here) + 1} of ${lab.tree.length}` : 'Drag the line to go back');
}

/** A finished step leaves its row as a stroke and flies to the leader. */
function sendUp(row, n) {
  const lead = leaderOf(lab.view), to = lead && bowls.all[lab.view.nodes.indexOf(lead)], from = row.querySelector('.steps')?.children[n - 1]?.getBoundingClientRect(), area = plate.getBoundingClientRect();
  if (!to || !from || calm.matches || document.hidden || from.top > innerHeight - $('dock').offsetHeight || area.bottom < 60) return;
  const e = document.createElement('div');
  e.className = 'fly';
  e.innerHTML = leaf(n, `fill="var(--cobalt)"`);
  document.body.append(e);
  const x = area.left + to.x - 16, y = area.top + to.y - 7, dx = x - from.left, dy = y - from.top;
  const at = (px, py, turn, scale) => `translate(${px}px, ${py}px) rotate(${turn}deg) scale(${scale})`;
  e.animate([
    { transform: at(from.left, from.top, 0, 1), opacity: 0.9 },
    { transform: at(from.left + dx * 0.35 + dy * 0.12, from.top + dy * 0.6, 50, 1.1), opacity: 0.95, offset: 0.55 },
    { transform: at(x, y, 90, 0.5), opacity: 0 },
  ], { duration: 780, easing: 'cubic-bezier(.4,0,.3,1)' }).onfinish = () => e.remove();
}

/** Labels, buttons and rings that ride on the bowls. */
function ride() {
  const { view } = lab;
  bowls.all.forEach((b, i) => {
    const text = role(view, i, bowls), n = view.nodes[i];
    if (b.said !== text) {
      b.said = text;
      tags[i].innerHTML = `<b>${i + 1}</b>${text}`;
      tags[i].hidden = false;
      b.wide = tags[i].offsetWidth;
      b.moved = '';
      hits[i].setAttribute('aria-label', `Bowl ${i + 1} ${text}. ${n.up ? 'Break it' : 'Mend it'}.`);
    }
    const lies = !n.up && !b.whole && b.t >= Math.min(SETTLED, FALL), apart = !b.whole && b.home < 0.6, place = `${b.x.toFixed(1)} ${b.y.toFixed(1)} ${b.r.toFixed(1)} ${lies} ${apart}`;
    if (b.moved === place) return;
    b.moved = place;
    hits[i].style.transform = `translate(${b.x - b.r}px,${b.y - b.r}px) scale(${b.r / 50})`;
    const y = Math.min(b.y + b.r * 1.16 + (bowls.wide ? 10 : 5), bowls.h - 19), x = Math.max(6, Math.min(bowls.w - b.wide - 6, b.x - b.wide / 2));
    tags[i].style.transform = `translate(${Math.round(x)}px,${Math.round(y)}px)`;
    b.word = { x, y, w: b.wide, h: 16 };
    mends[i].hidden = !lies;
    if (lies) mends[i].style.transform = `translate(${Math.round(b.x - mends[i].offsetWidth / 2)}px,${Math.round(Math.min(bowls.h - 48, b.y + b.r * 1.02 - 14))}px)`;
    tags[i].hidden = apart;
  });
  const ring = $('ring'), b = pointed.bowl != null && bowls.all[pointed.bowl];
  ring.hidden = !b;
  ring.classList.toggle('bad', pointed.bad);
  if (b) ring.style.transform = `translate(${b.x}px,${b.y}px) scale(${b.r / 50})`;
}

/* ---- the loop ---- */

let raf = 0, last = 0, saved = 0, busy = false, visible = true, usual = 16, slow = 0, hadDrops = false, violations = 0;
const wake = () => { raf ||= requestAnimationFrame(frame); };
new IntersectionObserver(([e]) => { visible = e.isIntersecting; if (visible) touch(); }).observe(plate);

/** Lets time pass in the lab: so many steps of so many seconds. */
async function pass(step, steps) {
  const mine = era;
  busy = true;
  saved -= step * steps;
  for (let n = steps; n > 0 && playing && !stopped; n--) {
    const before = lab.view;
    await lab.advance(step * lab.pace);
    if (era !== mine) break;
    if (!lab.real) watch(before, lab.view);
    await follow();
    if (era !== mine) break;
    const found = lab.view.violations.length;
    if (slowUntil && lab.view.now >= slowUntil) {
      slowUntil = 0;
      caught();
    } else if (found && !violations && !slowUntil && !lab.real) caught();
    violations = found;
  }
  busy = false;
}

function frame(now) {
  raf = 0;
  const gone = last ? now - last : 16;
  last = now;
  usual += (Math.min(gone, 500) - usual) * 0.12;
  // After a hitch time goes on where it was. On a machine that is always slow it keeps its speed all the same.
  const dt = Math.min(gone, Math.max(50, usual * 1.5)) / 1000;

  if (playing && !stopped) {
    const trying = trial?.state === 'trying', rate = slowUntil ? 0.3 : trying && now - trial.acted > 1500 ? 4 : SPEEDS[speed][0], beat = BEAT * Math.min(1, rate);
    // Where the lab cannot keep up, time goes slower, and does not pile up.
    saved = Math.min(saved + dt * rate, Math.max(4 * beat, dt) * Math.max(1, rate));
    // A plan has to see every beat; everybody else is content with the last one.
    if (saved >= beat && !busy) pass(trying ? beat : saved, trying ? Math.floor(saved / beat) : 1);
  }
  const { view } = lab, lead = leaderOf(view);
  if (lead && lead.term !== seen.term) seen = { term: lead.term, colours: seen.colours + 1, explained: seen.explained || seen.colours > 1 };

  const scrub = timeline.dragging;
  const changed = bowls.follow(view, dt, { calm: calm.matches, scrub, drops });
  const restless = changed.ground || changed.shadows || changed.all || changed.bowls.size > 0;
  if (playing) drops.update(view, dt, lab.pace * SPEEDS[speed][0], t => bowls.colour(t));
  if (visible) {
    if (dirty || restless) table.draw({ bowls: bowls.all, tear: bowls.tear, hoops: bowls.hoops, scale: bowls.scale }, dirty ? { ground: true } : changed);
    const flying = drops.shapes(bowls, view, bowls.all.map(b => b.word).filter(Boolean).concat(boxes), calm.matches);
    if (dirty || restless || flying.length || hadDrops) table.present(flying);
    hadDrops = flying.length > 0;
  }
  dirty = false;
  ride();
  let growing = false;
  if (now - wordsAt > 160 || !wordsAt) {
    wordsAt = now;
    write(now);
    ride();
    growing = timeline.draw(lab, lab.pace);
  } else if (scrub || !timelineDone) growing = timeline.draw(lab, lab.pace);
  timelineDone = !growing;

  // A single long frame, as when the shaders are first used, does not count for much.
  slow = usual < 26 || !playing || !visible ? 0 : slow + Math.min(gone, 500);
  if (slow > 2500) {
    slow = 0;
    lighten(usual);
  }

  if ((playing && !stopped) || restless || scrub || growing || message || guide.on) wake();
  else last = 0;
}
let timelineDone = true;

/** Cracks of the next break, worked out while nothing else is to do. */
const idle = globalThis.requestIdleCallback ?? (f => setTimeout(() => f({ timeRemaining: () => 8 }), 200));
function ahead(deadline) {
  if (deadline.timeRemaining() > 6 && visible) lab.view.nodes.some((n, i) => table.prepare(i + 1, n.crashes + 1) || (n.crashes > 0 && table.prepare(i + 1, n.crashes)));
  setTimeout(() => idle(ahead), 60);
}

/* ---- begin ---- */

// The lab never fails on what the page asks. If it does all the same, say so and stand still.
addEventListener('unhandledrejection', e => {
  message = { say: ['The lab stopped working.', `Reload the page to start again. It said: ${escape(e.reason?.message ?? e.reason)}`], until: Infinity };
  era++;
  trial = stopped = null;
  play(false);
  touch();
});

$('legend').innerHTML = LEGEND;
$('sound').innerHTML = SOUND_OFF;
$('sound').setAttribute('aria-label', 'Sound is off');
guard($('table'));
makeTable($('table'));
$('line').addEventListener('contextrestored', touch);
furnish();
setTable();
play(true);
write(performance.now());
idle(ahead);
addEventListener('resize', measure);
darkRoom.addEventListener('change', measure);
new MutationObserver(measure).observe(document.documentElement, { attributeFilter: ['data-theme'] });
document.fonts?.ready.then(() => {
  for (const b of bowls.all) b.said = null;
  measure();
});
