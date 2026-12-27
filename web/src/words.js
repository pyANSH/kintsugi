// All that the page says, made from a `View`. Nothing here is a fixed claim: every line follows from the numbers.
import { leaderOf } from './bowls.js';

export const COLOURS = ['blue', 'green', 'violet', 'amber', 'black'];
/** Simulated microseconds that count as "just now". Set from the pace of the lab. */
export const JUST_NOW = { us: 5e6 };

export const escape = text => String(text).replace(/[&<>"']/g, c => `&#${c.charCodeAt(0)};`);
/** "Bowls 1, 2 and 4 are". */
export const listed = numbers => (numbers.length > 1 ? `Bowls ${numbers.slice(0, -1).join(', ')} and ${numbers.at(-1)} are` : `Bowl ${numbers[0]} is`);
const plural = (n, word) => `${n} ${word}${n === 1 ? '' : 's'}`;
export const clock = us => {
  const s = Math.max(0, Math.floor(us / 1e6 + 1e-6));
  return `${Math.floor(s / 60)}:${String(s % 60).padStart(2, '0')}`;
};

const BROKEN_RULE = {
  money_conserved: 'Money appeared from nowhere', durability: 'Called saved, but it is not', leader_completeness: 'A saved entry is gone', election_safety: 'Two bowls lead at once',
  read_linearizability: 'A bowl gave an old answer', submit_once: 'A job was lost or taken twice', state_machine_safety: 'Two bowls disagree', log_matching: 'Two bowls disagree',
  journal_immutable: 'What was finished has changed', effect_recorded: 'The record is not what happened', epoch_monotonic: 'Two workers hold one ticket', convergence: 'The work got stuck',
  go_ahead: 'A worker without the job may go on', lease_exclusive: 'Two workers have one job', request_once: 'A request was done twice',
  timers_fire: 'An alarm did not ring', sleep_lasts: 'An agent woke up too early', no_orphans: 'An agent lost its helpers',
  recorded_as_told: 'The journal holds something that nobody reported', own_answer: 'Somebody got the answer to another question',
  right_agent: 'A worker got a job that it cannot do', budget_kept: 'The tokens were counted wrong',
};
/** The bowl (from 0) and the run a broken rule speaks of. */
export function culprit(v) {
  const [, bowl] = v.text.match(/\bbowl (\d+)/) ?? [], [, run, step] = v.text.match(/\brun (\d+)(?:, step (\d+))?/) ?? [];
  return { bowl: bowl ? bowl - 1 : null, run: run ? Number(run) : null, step: step ? step - 1 : null };
}
/** A broken rule in a few words, without a full stop. */
export function broken(v, view) {
  if (v.rule !== 'effect_once') return BROKEN_RULE[v.rule] ?? 'A rule was broken';
  const { run, step } = culprit(v);
  return view.runs.find(r => r.id === run)?.steps[step]?.name.startsWith('mail') ? 'A mail went out twice' : 'A payment ran twice';
}

/** The line in the corner. It is the checker's: bad as soon as one rule was broken, and only then. */
export function truth(view) {
  const bad = view.violations[0], n = view.nodes.reduce((sum, x) => sum + x.crashes, 0);
  if (bad) return { lines: [`${broken(bad, view)}.`], bad: true };
  // Real nodes can be down without a crash. Their bowls lie in pieces too, and there the word for it has no room.
  const away = view.nodes.filter(x => !x.up && ['stopped', 'silent'].includes(x.role)), how = away.every(x => x.role === 'stopped') ? 'stopped' : 'silent';
  // A real cluster can only be checked while it has a leader.
  return { lines: [away.length ? `${away.length} of ${view.nodes.length} ${how}.` : n ? `Broken ${n === 1 ? 'once' : plural(n, 'time')}.` : 'Nothing broken.', view.real && !leaderOf(view) ? 'Nobody leads.' : 'Nothing lost.'], bad: false };
}

const within = (view, kind) => view.events.findLast(e => e.kind === kind && view.now - e.at < JUST_NOW.us && view.now >= e.at);

/** What is going on: the news first, then what the lab says about the whole. */
export function story(view, bowls, seen) {
  const L = leaderOf(view), chosen = within(view, 'leader');
  if (L && chosen && seen.colours > 1 && !seen.explained) {
    return [`Bowl ${view.nodes.indexOf(L) + 1} leads now. New leader, new colour.`, `Everything it writes is ${COLOURS[bowls.colour(L.term)]} and has a shape of its own, so you can see who painted what.`];
  }
  // Not all that come too late were asleep: a worker that was cut off, or a letter that took long, does so too.
  const late = within(view, 'fenced');
  if (late) return late.text.includes('wakes up') ? ['The worker woke up and was turned away.', 'Someone else owns its run now. Its old ticket opens nothing, so nothing happened twice.'] : ['A request came too late and was turned away.', 'Its run is over or belongs to another worker now, so nothing happened twice.'];
  const back = L && !view.cuts.length && within(view, 'restart'), i = back ? view.nodes.findIndex(n => back.about.includes(`n${n.id}`)) + 1 : 0;
  if (i && view.nodes.every(n => n.up)) {
    const lead = view.nodes.indexOf(L) + 1;
    return [`Bowl ${i} is whole again, one gold seam richer.`, lead === i ? 'The others chose it to lead, so it has everything that was agreed on.' : `Bowl ${lead} is sending it everything it missed.`];
  }
  return [escape(view.headline.title), escape(view.headline.detail)];
}

/** The longest things said without being asked, and in the tour. The buttons under them must not move for any. */
export const LONGEST = [
  ['Bowl 5 leads now. New leader, new colour.', 'Everything it writes is violet and has a shape of its own, so you can see who painted what.'],
  ['The worker woke up and was turned away.', 'Someone else owns its run now. Its old ticket opens nothing, so nothing happened twice.'],
  ['Bowls 1, 2 and 4 are broken. That is too many.', 'Nothing is lost, but nothing moves until 1 more can vote.'],
];

/** After the visitor changed the past: `n` histories now. */
export function forked(n) {
  const nth = ['second', 'third', 'fourth', 'fifth', 'sixth', 'seventh', 'eighth', 'ninth', 'tenth'][n - 2];
  return n === 2 ? ['You made a second history.', 'The first one is still there. Tap its line to go back to it.']
    : [nth ? `You made a ${nth} history.` : `You made history number ${n}.`, 'The others are still there. Tap a line to go back to it.'];
}

/** Is there a leader who still reaches more than half of the bowls? */
export function canDecide(view) {
  const L = leaderOf(view), cut = view.cuts.map(String);
  return !!L && view.nodes.filter(n => n.up && !cut.includes(`${L.id},${n.id}`) && !cut.includes(`${n.id},${L.id}`)).length * 2 > view.nodes.length;
}
/** What becomes of a wish that nobody can agree on now. */
export const held = op => [op.op === 'submit' ? 'The agent has to wait.' : 'Your answer has to wait.', 'No bowl can decide anything new now. It is asked again and again until one can.'];

/** What a press did, for the tour, which speaks of something else at that time. Null if the table shows it. */
export function answered(op, view) {
  if (op.op === 'submit') return ['An agent is on its way.', 'Its row is under "Agents at work". Every step is written down before it is taken.'];
  if (op.op !== 'pause_worker') return null;
  const others = view.workers.some(w => w.id !== op.worker && ['busy', 'idle'].includes(w.state));
  return [`Worker ${op.worker} is frozen.`, !others ? 'Nobody is left to work. The runs wait, and nothing is forgotten.' : view.workers.find(w => w.id === op.worker)?.run ? 'As soon as its lease runs out, another worker takes over.' : 'The others do the work.'];
}
/** Is there news of a worker that lost its run? */
export const tookOver = view => !!(within(view, 'takeover') || within(view, 'fenced'));

/** The first line of a shared history. `ops`: all that was done in it. `harmed`: was a rule broken anywhere in it?
 * `bug`: the one that is planted, or null. */
export function boast(view, ops, harmed, bug = null) {
  const bad = view.violations[0], did = op => ops.filter(o => o.op === op).length, n = did('crash_node');
  if (bug) return `I planted a bug on this table: ${bug.name.toLowerCase()}. ${bad ? `${broken(bad, view)}.` : harmed ? 'It breaks a rule.' : 'It has done no harm yet.'}`;
  if (bad) return `${broken(bad, view)} on this table.`;
  if (harmed) return 'A rule breaks on this table.';
  if (n) return `I broke the bowls ${n === 1 ? 'once' : `${n} times`} and nothing was lost.`;
  if (did('partition')) return 'I cut the network and nothing was lost.';
  if (did('pause_worker')) return 'I froze a worker in the middle of things and nothing was lost.';
  return 'Five bowls keep one record here, and nobody has broken one yet.';
}

export function role(view, i, bowls) {
  const n = view.nodes[i], b = bowls.all[i], alone = view.cuts.length > 0 && b.side && bowls.minority(b.side);
  const state = n.role === 'silent' ? 'does not answer' : n.role === 'stopped' ? 'stopped' : !n.up ? 'broken' : n.role === 'leader' ? (alone ? 'thinks it leads' : 'leads') : alone ? 'cut off' : n.role !== 'follower' ? 'asks for votes'
    : n.last_index < Math.max(...view.nodes.map(x => x.last_index)) - 6 ? 'catching up' : 'follows';
  return n.up && n.crashes > 8 ? `${state}, mended ${n.crashes} times` : state;
}

/* ---- the agents ---- */

const DOING = {
  'model:plan': 'asking the model for a plan', 'shop:lookup': 'looking up the order', 'model:decide': 'asking the model to decide', 'bank:transfer': 'sending the money',
  'mail:receipt': 'sending the mail', 'mail:decline': 'sending the mail', 'model:split': 'splitting the question', 'web:search': 'searching', 'model:read': 'reading', 'model:check': 'checking what it read',
  'model:summarize': 'writing the answer', 'bank:hold:flight': 'holding the flight', 'bank:hold:hotel': 'holding the hotel', 'bank:pay': 'paying', 'bank:release:flight': 'giving the flight back', 'bank:release:hotel': 'giving the hotel back',
};
const doing = name => DOING[name] ?? escape(name.replace(/[:_]/g, ' '));
const capital = s => s.charAt(0).toUpperCase() + s.slice(1), sentence = s => capital(s) + (/[^.?!]$/.test(s) ? '.' : '');

const LEAF = [
  'M1.8 8.4C2 4.6 6.6 2.2 12 2.9c6.4.8 11.3 2.3 18.2 1.7-5 2.6-9.6 6.4-16.6 7.7C7.8 13.3 1.7 12 1.8 8.4Z',
  'M1.7 7.3C2.3 3.7 7.2 1.8 12.7 3.1c6 1.4 11 2.9 17.6 3.3-5.6 1.8-10.6 5.1-17.6 5.7C6.9 12.6 1.2 10.9 1.7 7.3Z',
  'M1.9 9C1.5 5.4 5.7 2.2 11.2 2.1c6.5-.1 12 1.1 18.9.4-4.6 3.2-8.7 7.5-15.6 9.5C9.3 13.5 2.3 12.6 1.9 9Z',
];
export const leaf = (i, attributes, more = '', cls = '') => `<svg viewBox="0 0 32 15" aria-hidden="true"${cls}><path d="${LEAF[i % 3]}" ${attributes}/>${more}</svg>`;
const SEAL = '<svg class="seal" viewBox="0 0 16 16" aria-hidden="true"><rect x=".8" y="1" width="14.4" height="14" rx="1.6" fill="var(--seal)"/><path d="M8 3.8v3.4M8 7.2 4.8 12M8 7.2l3.2 4.8M5 6.4h6" fill="none" stroke="#fff" stroke-width="1.3" stroke-linecap="round"/></svg>';

function step(s, i, isNew) {
  const cls = isNew ? ' class="new"' : '';
  if (s.state === 'done') return leaf(i, 'fill="var(--cobalt)"', '', cls);
  if (s.state === 'started') return leaf(i, 'fill="var(--wash)"');
  if (s.state === 'in_doubt') return leaf(i, 'fill="none" stroke="var(--danger)" stroke-width="1.2"', '<path d="M15.5 1l-2 4.5 3 2-2.5 6" fill="none" stroke="var(--danger)" stroke-width="1.2"/>');
  if (s.state === 'failed') return leaf(i, 'fill="none" stroke="var(--soft)" stroke-width="1.2"', '<path d="M12 4l7 7M19 4l-7 7" stroke="var(--soft)" stroke-width="1.2"/>');
  return leaf(i, 'fill="none" stroke="var(--cobalt)" stroke-width="1.1"');
}

const over = r => ['done', 'failed', 'cancelled'].includes(r.status);
const finished = r => r.steps.filter(s => s.state === 'done').length;

/** Those that wait for a person first, then what moves, newest first, then what is over. Sub-agents belong to their parent.
 * `first`: the run to put on top. The run that the headline speaks of is always among them. */
export function rowsOf(view, first) {
  const all = view.runs.filter(r => r.parent == null || r.id === first).sort((a, b) => (b.id === first) - (a.id === first) || b.needs_approval - a.needs_approval || over(a) - over(b) || b.id - a.id);
  const rows = all.slice(0, 7), named = Number(`${view.headline.title} ${view.headline.detail}`.match(/\brun (\d+)/i)?.[1]), missing = all.slice(7).find(r => r.id === named);
  return missing ? [...rows.slice(0, 6), missing] : rows;
}

/** One line about a run. Apart from the row, because it may count seconds while a finger is on a button. */
export function note(r, view) {
  const last = r.steps.at(-1), n = finished(r);
  if (r.needs_approval) return SEAL + escape(r.note ?? 'A person must decide.');
  if (r.status === 'done') return r.steps.every(s => s.attempts <= 1) ? `Finished, ${plural(n, 'step')}, each once.` : `Finished, ${plural(n, 'step')}, each counted once.`;
  if (r.status === 'failed') return `Stopped. ${escape(sentence(r.result ?? ''))}`;
  if (r.status === 'cancelled') return 'Called off.';
  if (r.note) return escape(r.note);
  if (last?.state === 'in_doubt') return 'In doubt: did it happen before the worker went? Asking first.';
  const kids = view.runs.filter(k => k.parent === r.id && !over(k)).length;
  if (kids) return `Waiting for its ${plural(kids, 'reader')}.`;
  if (last?.state === 'backoff') return 'It did not work. Trying again in a moment.';
  if (!leaderOf(view)) return n ? `${capital(plural(n, 'step'))} safe. Waiting for a bowl to lead.` : 'Waiting for a bowl to lead.';
  if (r.status === 'ready') return n ? `${plural(n, 'step')} safe. Waiting for a free worker.` : 'Waiting for a free worker.';
  if (last?.state === 'started') return view.workers.find(w => w.id === r.worker)?.state === 'paused' ? `Worker ${r.worker} is frozen. Another one takes over soon.` : `${capital(doing(last.name))}.`;
  return n ? 'Writing down the last step.' : 'Just begun.';
}

/** Everything but the note. `known`: steps finished when the row was last drawn, to let the new ones dry. */
export function runRow(r, view, known) {
  const n = finished(r), planned = r.planned, title = escape(r.title);
  const ahead = over(r) ? 0 : Math.max(0, Math.min(8, planned - r.steps.length));
  const asks = r.needs_approval
    ? `<div class="asks"><button class="link" data-answer="no" data-run="${r.id}" aria-label="Refuse: ${title}">Refuse</button><button class="solid" data-answer="yes" data-run="${r.id}" aria-label="Approve: ${title}">Approve</button></div>` : '';
  return `${view.real ? `<div class="title">${title}</div>` : `<button class="title" aria-label="Show the strokes of ${title}">${title}</button>`}<div class="who">run ${r.id}</div><div class="told"><div class="steps" role="img" aria-label="${n} steps done${ahead ? `, ${ahead} to come` : ''}">${r.steps.slice(-9).map((s, i) => step(s, i, i >= known)).join('')}${'<i></i>'.repeat(ahead)}</div>${asks ? '' : `<div class="who">${r.worker ? `worker ${r.worker}` : over(r) ? r.status : ''}</div>`}<div class="note"></div></div>${asks}`;
}

export const workerRows = view => view.workers.map(w => {
  const state = w.state === 'paused' ? (w.run ? 'Frozen in the middle of its work' : 'Frozen') : w.state === 'down' ? (view.real ? 'Gone. kin up starts it again' : 'Gone') : w.run ? capital(DOING[w.doing] ?? escape(w.doing || 'working')) : 'Free';
  const button = view.real && w.state === 'paused' ? `<button class="link" data-wake="${w.id}">Wake</button>` : view.real && w.state === 'down' ? '' : w.state === 'busy' || (view.real && w.state === 'idle') ? `<button class="link" data-freeze="${w.id}">Freeze</button>` : w.state === 'down' ? `<button class="link" data-wake="${w.id}">Bring back</button>` : '';
  return `<div class="row"><div><b>Worker ${w.id}</b><small>${state}</small></div>${button}</div>`;
}).join('');

const thousand = n => (n < 1000 ? `${n}` : `${(n / 1000).toFixed(1)}k`);
export const worldRows = view => view.services.map(s => {
  const name = { model: 'Language model', bank: 'Bank', mail: 'Mail' }[s.id] ?? escape(s.id), t = view.totals;
  const what = view.real && !s.up ? 'Does not answer' : s.id === 'model' ? `${plural(s.calls, 'call')}, ${thousand(t.tokens)} tokens, ${t.tokens_respent ? `${thousand(t.tokens_respent)} paid for twice` : 'none paid for twice'}` : `${plural(s.effects, 'real effect')}, ${plural(s.absorbed, 'repeat')} refused`;
  return `<div class="row${s.duplicates ? ' bad' : ''}"><div><b>${name}</b><small>${what}${s.duplicates ? `, ${s.duplicates} done twice` : ''}</small></div></div>`;
}).join('');

const HOT = ['crash', 'leader', 'partition', 'heal', 'restart', 'takeover', 'fenced'];
export const logRows = view => view.events.slice(-10).reverse().map(e => `<li class="${e.kind === 'violation' ? 'bad' : HOT.includes(e.kind) ? 'hot' : ''}"><span>${clock(e.at)}</span><span>${escape(e.text)}</span></li>`).join('');

/* ---- how to read it ---- */

const shifted = (svg, dx = 1, dy = 5) => svg.replace('<svg viewBox="0 0 32 15" aria-hidden="true">', `<g transform="translate(${dx} ${dy})">`).replace('</svg>', '</g>');
export const LEGEND = [
  ['<circle cx="17" cy="13" r="12" fill="none" stroke="#8e2018" stroke-width="1.4"/><circle cx="17" cy="13" r="9.5" fill="#f7f8f3" stroke="#aeb8b3"/><circle cx="17" cy="13" r="4" fill="#1c3680"/>', 'The bowl with ink in its well and a lacquer ring around it leads. Every new entry starts there and travels to the others as a stroke of paint. Clear drops are their answers.'],
  [shifted(leaf(0, 'fill="var(--cobalt)"')), 'Each stroke in a bowl is one entry in the shared record, and a bowl shows the newest 24. The same strokes in the same places: the bowls agree.'],
  [shifted(leaf(0, 'fill="var(--wash)"')), 'A pale stroke is written down but not agreed yet. It turns full once a majority holds it.'],
  [shifted(leaf(0, 'fill="#2f7a63"', '<path d="M7 8.3c6-1.7 11-2.7 17-3" stroke="var(--paper)" stroke-width="1.3" fill="none"/>')), 'Every new leader mixes a new colour and paints a new shape, so you can see who wrote what.'],
  ['<path d="M2 17c6-1 7-7 13-6s9 4 17-3" fill="none" stroke="var(--gold)" stroke-width="2.6" stroke-linecap="round"/>', 'Gold is a repair. One crash, one seam, for good. The newest is the thickest.'],
  ['<path d="M3 13c7-2 8 2 14 0s8-3 14-1" fill="none" stroke="var(--on-ground)" stroke-width="5" stroke-linecap="round" opacity=".75"/>', 'A tear in the table is a cut network. Only the side with more than half of the bowls can agree on anything new.'],
  [SEAL.replace('<svg class="seal" viewBox="0 0 16 16" aria-hidden="true">', '<g transform="translate(9 5)">').replace('</svg>', '</g>'), 'A red seal means that a person has to decide.'],
].map(([svg, text]) => `<svg viewBox="0 0 34 26" aria-hidden="true">${svg}</svg><div>${text}</div>`).join('');
