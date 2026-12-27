// The second story: take one safeguard out, and see it caught. Each plan leads to the moment where it hurts.
//
// A plan is a generator. It is given each new `View` (the first `next` starts it) and yields
// what to do now: an op, or null to wait.
import { leaderOf } from './bowls.js';

/** Waits until `test(view)` gives something and returns that, or null after `limit` simulated seconds. */
function* until(limit, test) {
  let view = yield null;
  for (const end = view.now + limit * 1e6; view.now < end; view = yield null) {
    const found = test(view);
    if (found) return found;
  }
  return null;
}
const pause = limit => until(limit, () => null);

/** A worker in the middle of a step of this kind. */
const busyWith = test => view => {
  const run = view.runs.find(r => r.worker && r.steps.at(-1)?.state === 'started' && test(r.steps.at(-1)));
  const worker = run && view.workers.find(w => w.id === run.worker && w.state === 'busy');
  return worker ? { worker: worker.id, run: run.id } : null;
};
/** Refunds stop at a person; say yes, so that work reaches the bank. */
function* approveAll(view) {
  for (const r of view.runs) if (r.needs_approval) yield { op: 'signal', run: r.id, name: 'approve', payload: 'yes' };
}

/** A bowl that gave its vote away while the letter of another candidate is on its way to it. */
const twiceAsked = view => view.nodes.find(n => n.up && n.voted_for != null && n.voted_for !== n.id && view.messages.some(m => {
  const from = view.nodes.find(x => `n${x.id}` === m.from);
  return m.kind === 'vote' && !m.lost && m.to === `n${n.id}` && from?.role === 'candidate' && from.id !== n.voted_for && from.term === n.term && m.sent + 60_000 < view.now;
}));

/** What was taken out of a world that somebody made: { name, what }, or null. Texts from elsewhere may have any bug that
 * the lab knows, and more than one. */
export function plantedIn(mutants) {
  const known = mutants.map(id => BUGS.find(b => b.id === id));
  if (mutants.length < 2) return known[0] ?? (mutants.length ? { name: spelled(mutants[0]), what: NO_SAFEGUARD } : null);
  return { name: mutants.map((id, i) => known[i]?.name ?? spelled(id)).join(', and '), what: NO_SAFEGUARD };
}
const NO_SAFEGUARD = 'A safeguard is missing here, so a promise can break.', spelled = id => id.replace(/(?!^)[A-Z]/g, c => ` ${c}`);

const refund = { op: 'submit', agent: 'refund', input: '' };

/** `load`: work beside the plan. Where a worker has to take over, little, so that one is free. */
export const BUGS = [
  {
    id: 'NoFencing',
    load: 2,
    name: 'Trust workers that lost their job',
    what: 'A frozen worker loses its run to another. When it wakes up, its late answer counts all the same.',
    go: 'Freeze a worker',
    now: ['A worker freezes while it asks the model.', 'Another one takes over and gets a different answer. Then the first wakes up.'],
    *plan() {
      for (let i = 0; i < 6; i++) {
        yield refund;
        yield* approveAll(yield null);
        // The answer of the model is on its way: the worker will find it when it wakes up.
        const at = yield* until(30, v => {
          const busy = busyWith(s => s.name === 'model:plan' || s.name === 'model:decide')(v);
          return busy && v.messages.some(m => m.kind === 'result' && m.to === `w${busy.worker}`) ? busy : null;
        });
        if (!at) continue;
        // Long enough for another one to take over and finish the step, too short to finish the run.
        yield { op: 'pause_worker', worker: at.worker, us: 10.5e6 };
        yield* pause(13);
      }
    },
  },
  {
    id: 'AckBeforeFsync',
    load: 6,
    name: 'Say saved before it is saved',
    what: 'Bowls answer "I have it" while the ink is still wet. A power cut would wipe it off.',
    go: 'Slow the disks down',
    now: ['The disks of the followers are slow now.', 'They promise all the same. The checker looks at what is really on the disks.'],
    *plan() {
      yield* pause(2);
      const view = yield null, lead = yield* until(20, leaderOf);
      for (const n of view.nodes) if (n.id !== lead?.id) yield { op: 'slow_disk', node: n.id, fsync_us: 2_000_000 };
      yield* pause(30);
    },
  },
  {
    id: 'BlindRetry',
    load: 2,
    name: 'Retry the mail without asking',
    what: 'A worker vanished while it sent a mail. Did it go out? This version does not ask. It sends it again.',
    go: 'Lose a worker mid-mail',
    now: ['The worker vanishes just as the mail goes out.', 'Another one takes over. It ought to ask whether the mail was sent.'],
    *plan() {
      for (let i = 0; i < 8; i++) {
        yield refund;
        let sent = null;
        const at = yield* until(40, v => {
          const { effects } = v.services.find(s => s.id === 'mail'), fresh = sent !== null && effects > sent;
          sent = effects;
          return (fresh && busyWith(s => s.name.startsWith('mail'))(v)) || v.runs.some(r => r.needs_approval);
        });
        yield* approveAll(yield null);
        if (!at?.worker) continue;
        yield { op: 'crash_worker', worker: at.worker };
        yield* until(40, v => v.runs.find(r => r.id === at.run)?.status === 'done');
        yield { op: 'restart_worker', worker: at.worker };
      }
    },
  },
  {
    id: 'ForgetVote',
    load: 24,
    name: 'Forget who you voted for',
    what: 'A bowl votes, breaks, comes back, and votes again in the same election. Two bowls can win.',
    go: 'Make one vote twice',
    now: ['The leader restarts, and two bowls ask for votes at once.', 'A voter breaks right after it promised its vote to one. The other asks it too.'],
    *plan() {
      for (let i = 0; i < 12; i++) {
        const old = yield* until(20, leaderOf);
        if (!old) continue;
        yield { op: 'crash_node', node: old.id, torn: false };
        yield { op: 'restart_node', node: old.id };
        for (let voter; (voter = yield* until(5, twiceAsked)); ) {
          yield { op: 'crash_node', node: voter.id, torn: false };
          yield { op: 'restart_node', node: voter.id };
        }
      }
    },
  },
];
