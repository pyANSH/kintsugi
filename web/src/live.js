// The real cluster, with the face of the lab in engine.js: `view`, `tree`, `here`, `advance` and `act`. `kin lab` sends
// what it sees a few times a second, and does what the page asks for. Anywhere else nothing in here is ever used.
//
// A real cluster is faster than an eye, so whatever changed between two looks is shown piece by piece. The picture
// then lags behind, by a few seconds at most, and says so.
import { leaderOf } from './bowls.js';

/** What `kin lab` wrote into its page: the key that lets it look and act. */
const KEY = globalThis.document?.querySelector('meta[name=kin-lab]')?.content;
/** Did `kin lab` serve this page, next to a cluster? */
export const served = !!KEY;

/** Microseconds a piece stays, and how many pieces there may be. */
const PIECE = 160_000, PIECES = 14;
/** Microseconds of history the line of time has room for. */
const LINE = 180e6;
/** Seconds: later than this is not now, silence longer than this is worth a word. */
const LATE = 1, SILENT = 3;
const MARKS = ['crash', 'restart', 'partition', 'heal', 'violation'];

const SLOW = { title: 'That was too fast to watch.', detail: 'It has happened already. Here it is again, slowly.' };
/** The answer is out, but the wish may be in the log of a leader, and count as soon as enough bowls are back. */
const UNSURE = ['Nobody can say yet whether that was done.', 'The cluster gave no answer in time. It may still happen, so look before you press again.'];
/** So many pieces take about a second. */
const LONG = 6;

const top = view => Math.max(...view.nodes.map(n => n.last_index));
const last = view => view.events.at(-1)?.id ?? 0;

/** What is known of a log from two views of it: the term of an entry, or undefined. */
function termsOf(before, after) {
  const known = new Map([before, after].flatMap(n => n.tail_terms.map((term, i) => [n.last_index - n.tail_terms.length + 1 + i, term])));
  // Terms never fall along a log, so between two entries of the same term there is no other.
  const low = before.last_index, high = after.last_index - after.tail_terms.length + 1, same = known.get(low) === known.get(high) ? known.get(low) : undefined;
  return i => known.get(i) ?? (i > low && i < high ? same : undefined);
}

/** The entries that got from the leader to the others between two views. Nobody saw them fly, but they are there. */
let mail = 0;
function flights(before, after) {
  const lead = leaderOf(after), cut = after.cuts.map(String);
  if (!lead || leaderOf(before)?.term !== lead.term) return [];
  return after.nodes.filter((n, i) => n !== lead && n.up && before.nodes[i].up && n.last_index > before.nodes[i].last_index && !cut.includes(`${lead.id},${n.id}`))
    .map(n => ({ id: ++mail, from: `n${lead.id}`, to: `n${n.id}`, kind: 'append', sent: after.now, arrives: after.now + 500_000, lost: false }));
}

/** The way from one look to the next, in pieces: who is up, who leads and who is cut off first, then log entries, steps
 * and events in the order they came in. Logs, journals and events only grow, so each of them did look like this
 * once. The last piece is the new view itself. */
export function unfold(a, b) {
  const news = b.events.filter(e => e.id > last(a)), fresh = b.runs.map(r => r.steps.length - (a.runs.find(o => o.id === r.id)?.steps.length ?? 0));
  const count = Math.min(PIECES, Math.max(1, top(b) - top(a), news.length, ...fresh)), turned = b.nodes.some((n, i) => n.up !== a.nodes[i].up || n.role !== a.nodes[i].role) || String(a.cuts) !== String(b.cuts);
  const headline = turned || count < LONG || a.headline.title === b.headline.title ? b.headline : SLOW, pieces = [];
  // After a long pause nobody wants to see it all again.
  for (let i = 1; i < count && b.now - a.now < 10e6; i++) {
    const part = i / count;
    const nodes = b.nodes.map((n, at) => {
      const old = a.nodes[at];
      if (!n.up || !old.up || old.last_index >= n.last_index || old.applied > n.applied) return n;
      const term = termsOf(old, n), from = term(old.last_index + 1) == null ? n.last_index - n.tail_terms.length : old.last_index;
      const last_index = from + Math.floor((n.last_index - from) * part), commit = Math.min(n.commit, Math.max(old.commit, last_index - 1));
      const tail_terms = [];
      for (let i = last_index; i > last_index - 24 && term(i) != null; i--) tail_terms.unshift(term(i));
      return { ...n, last_index, commit, applied: Math.min(n.applied, commit), tail_terms };
    });
    const runs = b.runs.map(r => {
      const old = a.runs.find(o => o.id === r.id), had = old?.steps.length ?? 0, shown = had + Math.floor((r.steps.length - had) * part);
      return shown >= r.steps.length ? r : { ...r, steps: r.steps.slice(0, shown), status: 'leased', worker: r.worker === old?.worker ? r.worker : null, result: null, needs_approval: false };
    });
    const events = b.events.slice(0, b.events.length - news.length + Math.ceil(news.length * part));
    pieces.push({ ...b, now: a.now + (b.now - a.now) * part, nodes, runs, events, headline });
  }
  return [...pieces, b];
}

export class Live {
  constructor() {
    Object.assign(this, { real: true, pace: 1e6, pieces: [], left: 0 });
  }

  /** Starts to watch. Resolves with the first view. */
  open() {
    this.close();
    Object.assign(this, { view: null, newest: null, pieces: [], left: 0, seen: 0, here: { id: 0, parent: null, forked_at: 0, end: 0, since: 0, marks: [], ops: [] } });
    this.tree = [this.here];
    const stream = (this.stream = new EventSource(`/v1/live?key=${KEY}`));
    return new Promise((done, fail) => {
      this.late = setTimeout(() => (this.close(), fail(new Error('no answer'))), 8000);
      // A stream that breaks comes back by itself, but not if it is turned away: another `kin lab` took over and has
      // another key. It says where to find that, in place of this page.
      stream.onerror = () => { if (stream.readyState === EventSource.CLOSED) this.close(), location.reload(); };
      stream.onmessage = ({ data }) => {
        clearTimeout(this.late);
        this.hear(JSON.parse(data));
        done(this);
      };
    });
  }

  /** Stops to watch. If `open` still waited for a view, it waits for ever. */
  close() {
    clearTimeout(this.late);
    this.stream?.close();
  }

  hear(view) {
    view.real = true;
    this.heard = performance.now();
    this.newest = view;
    this.view ??= view;
    this.here.marks.push(...view.events.filter(e => e.id > this.seen && MARKS.includes(e.kind) && !e.about.some(id => id[0] === 'w')).map(({ at, kind }) => ({ at, kind })));
    this.seen = last(view);
    this.here.end = view.now;
    this.here.since = Math.max(0, view.now - LINE);
  }

  /** Seconds since the last word from `kin lab`. */
  get silence() { return (performance.now() - this.heard) / 1000; }
  /** Seconds between what is shown and now. */
  get behind() { return this.silence + (this.newest.now - this.view.now) / 1e6; }
  /** Is there anything newer to show? */
  get past() { return this.view !== this.newest && this.behind > LATE; }

  /** Lets the picture catch up: `us` of screen time. */
  async advance(us) {
    this.left -= us;
    while (this.left <= 0 && this.view !== this.newest) {
      if (!this.pieces.length) this.pieces = unfold(this.view, this.newest);
      const next = this.pieces.shift();
      next.messages = flights(this.view, next);
      this.view = next;
      this.left += this.pieces.length ? PIECE : 0;
    }
    this.left = Math.max(0, this.left);
    return this.view;
  }

  /** There is only one time to go to: now. */
  async seek() {
    this.pieces = [];
    this.left = 0;
    return (this.view = this.newest);
  }

  /** Does `op` to the real thing. Resolves with what to say if that went wrong. */
  async act(op) {
    let answer;
    try {
      answer = await fetch('/v1/act', { method: 'POST', headers: { 'content-type': 'application/json', 'x-kintsugi-key': KEY }, body: JSON.stringify(op) });
    } catch {
      return ['kin lab does not answer.', 'Nobody can say whether that was done.'];
    }
    // What was on its way is old news now.
    this.pieces = [];
    this.left = 0;
    if (answer.ok) return null;
    if (answer.status === 504) return UNSURE;
    const why = await answer.json().then(a => a.error, () => `kin lab said ${answer.status}`);
    return ['That did not work.', `${why[0].toUpperCase()}${why.slice(1)}.`];
  }

  /** The line under the table. It says "now" only if that is true. */
  when(playing) {
    const s = Math.round(this.behind);
    if (this.silence > SILENT) return `Last seen ${s} s ago`;
    if (!playing) return s ? `Held, ${s} s behind` : 'Held';
    return this.past ? `Slowed down to follow, ${s} s behind` : 'Live';
  }

  /** What to say when the cluster cannot be seen, or null. */
  get lost() {
    return this.silence > SILENT ? ['No word from the real cluster.', `This is how it was ${Math.round(this.behind)} s ago. Is kin lab still running?`] : null;
  }
}

/** The line that says which world this is, with the one button between them. */
export function signpost(real, go) {
  const sign = document.getElementById('sign') ?? document.createElement('div');
  sign.id = sign.className = 'sign';
  sign.innerHTML = real
    ? '<p><b>The real cluster.</b> Each bowl is a process on this machine, a tap is kill -9. No planted bugs, no way back in time.</p><button class="link">Simulation</button>'
    : '<p><b>A simulation.</b> It runs inside this page and touches nothing real.</p><button class="link">Real cluster</button>';
  sign.lastElementChild.onclick = () => go(!real);
  document.getElementById('leaf').prepend(sign);
}
