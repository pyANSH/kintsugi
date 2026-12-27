// The first minute: a sentence at a time, each waiting for the visitor. Doing things in another order is fine.
import { leaderOf } from './bowls.js';
import { escape, listed } from './words.js';

const COUNT = ['no', 'one', 'two', 'three', 'four', 'five', 'six', 'seven'], capital = s => s[0].toUpperCase() + s.slice(1);
const KEY = 'kintsugi.seen';
const remembered = () => { try { return localStorage.getItem(KEY) === '1'; } catch { return false; } };
const remember = () => { try { localStorage.setItem(KEY, '1'); } catch { /* then it is shown again */ } };

export class Guide {
  constructor(skip) {
    this.stage = skip || remembered() ? 'done' : 'calm';
    this.since = 0;
  }
  get on() { return this.stage !== 'done'; }
  end() {
    this.stage = 'done';
    remember();
  }
  go(stage) {
    this.stage = stage;
    this.since = 0;
  }

  /** What to say now and where to point: { say: [sentence, more], at: bowl index | 'cut' | null }, or null. */
  next(view, bowls, dt) {
    if (!this.on) return null;
    this.since += dt;
    const lead = leaderOf(view), leadAt = lead ? view.nodes.indexOf(lead) : -1, broken = view.nodes.flatMap((n, i) => (n.up ? [] : [i + 1])), cut = view.cuts.length > 0;
    // A real cluster can be too small to lose a bowl.
    if (cut || view.nodes.length < 3) {
      this.end();
      return null;
    }
    const all = COUNT[view.nodes.length], most = COUNT[(view.nodes.length >> 1) + 1];
    // A real cluster may have been broken before.
    this.crashes ??= view.totals.crashes;
    // Where the visitor is, whatever we asked for.
    if (this.stage === 'calm' && this.since > 2) this.go('break');
    if (['calm', 'break'].includes(this.stage) && view.totals.crashes > this.crashes) this.go('mend');
    if (this.stage === 'mend' && !broken.length && bowls.all.every(b => b.gold >= 1)) this.go('leader');
    if (this.stage === 'leader') {
      this.first ??= lead?.term;
      if (lead && lead.term > this.first) this.go('chosen');
    }
    if (this.stage === 'chosen' && this.since > 5 && !broken.length && bowls.all.every(b => b.gold >= 1)) this.go('cut');

    // The tour only speaks of a table that still works. The lab knows best what to say about any other.
    if (broken.length * 2 > view.nodes.length) return { say: [escape(view.headline.title), escape(view.headline.detail)], at: null };

    const spare = view.nodes.findIndex((n, i) => n.up && i !== leadAt && i > 0);
    switch (this.stage) {
      case 'calm': return { say: [`${capital(all)} bowls keep the same record.`, 'Each stroke of paint is one entry, and every bowl has it.'], at: null };
      case 'break': return { say: ['Tap a bowl. Break it.', view.real ? 'It is a process on this machine, and this is kill -9. The record survives it.' : 'It is a server, and this is a power cut. The record survives it.'], at: spare };
      case 'mend': return !broken.length ? { say: ['Gold runs into the cracks.', 'The repair stays visible. It reads what it missed from the others.'], at: null }
        : { say: [`${listed(broken)} broken. The others ${leadAt < 0 ? 'choose a new leader' : 'carry on'}.`, `${capital(most)} of ${all} are enough. Now mend ${broken.length > 1 ? 'them' : 'it'}.`], at: null };
      case 'leader': return leadAt >= 0 ? { say: ['Now break the leader.', `Bowl ${leadAt + 1} holds the ink. Every new entry starts there.`], at: leadAt }
        : { say: ['The others are choosing a new leader.', `${capital(most)} votes make one. Work waits for a moment. Nothing is lost.`], at: null };
      case 'chosen': return leadAt >= 0 ? { say: [`Bowl ${leadAt + 1} leads now. New leader, new colour.`, broken.length ? `Mend bowl ${broken[0]}, and it learns what was written without it.` : 'You can always see who wrote what.'], at: null } : null;
      case 'cut': return { say: ['Now cut the network.', 'Draw a line across the table with a finger, or use the button.'], at: 'cut' };
      default: return null;
    }
  }
}
