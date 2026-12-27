// The lab as the page sees it: the calls of docs/DESIGN.md, and the last `View` at hand. The lab answers from another
// thread, so everything that changes it gives a promise. Changes happen one after the other, and `view`, `tree` and
// `here` move on together when one is done: a frame drawn in between shows the state before.
import { connect } from './transport.js';

/** Simulated microseconds in a second on screen. Hunters use a clock ten times finer than the lab's. */
const PACES = { lab: 1_000_000, fast: 100_000 };
/** Milliseconds a slice of a hunt may take. */
const SLICE = 8;

export class Lab {
  static async load() { return new Lab(await connect()); }

  constructor(send) {
    this.send = send;
    /** Settles when all changes asked for so far are done. */
    this.done = Promise.resolve();
  }

  get pace() { return PACES[this.scenario.timing ?? 'fast']; }

  /** Is the shown moment before the end of its history? */
  get past() { return this.view.now < this.here.end; }

  async ask(...calls) {
    const replies = (await this.send(calls.map(c => JSON.stringify(c)))).map(text => JSON.parse(text)), at = replies.findIndex(r => 'err' in r);
    if (at >= 0) throw new Error(`${calls[at].call}: ${replies[at].err}`);
    return replies.map(r => r.ok);
  }

  /** Runs `job` when the changes before it are done, whatever became of them. */
  next(job) {
    const mine = this.done.then(job);
    this.done = mine.catch(() => {});
    return mine;
  }

  /** Makes changes, then reads all that follows from them. */
  async change(...calls) {
    const [view, tree] = (await this.ask(...calls, { call: 'view' }, { call: 'tree' })).slice(-2);
    Object.assign(this, { view, tree, here: tree[this.shown] });
    return view;
  }

  /** Starts over with this scenario, and lets it run for the first `us`. */
  open(scenario, us = 0) {
    return this.next(async () => {
      const [, , view, tree] = await this.ask({ call: 'open', scenario }, { call: 'advance', us }, { call: 'view' }, { call: 'tree' });
      Object.assign(this, { scenario, view, tree, shown: 0, here: tree[0] });
      return view;
    });
  }

  advance(us) {
    return this.next(async () => {
      const [, view] = await this.ask({ call: 'advance', us: Math.round(us) }, { call: 'view' });
      // Marks and branches only change with an event.
      if (view.events.at(-1)?.id !== this.view.events.at(-1)?.id) return this.change();
      this.here.end = Math.max(this.here.end, view.now);
      return (this.view = view);
    });
  }

  /** Does `op` now. True when that began a second history. */
  act(op) {
    return this.next(async () => {
      const split = this.past;
      if (split) this.shown = this.tree.length;
      await this.change({ call: 'act', op });
      return split;
    });
  }

  seek(at) {
    return this.next(async () => {
      const [, view] = await this.ask({ call: 'seek', at: Math.max(0, Math.min(this.here.end, Math.round(at))) }, { call: 'view' });
      return (this.view = view);
    });
  }

  show(id) {
    return this.next(() => {
      this.shown = id;
      return this.change({ call: 'show', universe: id });
    });
  }

  /** Everything needed to play this history again elsewhere. */
  export() {
    return this.next(async () => ({ scenario: (await this.ask({ call: 'export' }))[0], end: this.here.end }));
  }

  /** Looks for a history in which this bug does harm: { scenario, violation }, or null. A slice at a time, so that
   * the lab can do other things in between, and only while `wanted()`. */
  async hunt(mutant, from, seeds, wanted) {
    for (let budget = 100_000; wanted(); ) {
      const start = performance.now(), [found] = await this.ask({ call: 'hunt', mutant, from, seeds, budget });
      if (!found?.going) return found;
      budget = Math.round(Math.max(10_000, budget * Math.min(2, SLICE / (performance.now() - start + 0.1))));
      await new Promise(r => setTimeout(r));
    }
    return null;
  }
}
