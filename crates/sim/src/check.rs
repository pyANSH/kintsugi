//! The rules, checked all the time.
//!
//! The checker believes nobody. It looks at what was written to the disks, what the services did, what each
//! log entry changed when it was applied, and what clients were told, and keeps its own books on all of it.
use crate::op::Micros;
use crate::services::{Outcome, Services};
use crate::story::is_open;
use crate::view::ViolationView;
use crate::view_build::TAIL;
use kintsugi_core::engine::{
    ClientId, Command, Engine, Envelope, Epoch, Millis, Query, QueryReply, Reply, Run, RunId, RunStatus, StepKind,
    StepState, WorkerId, RETAINED_RUNS,
};
use kintsugi_core::raft::{Entry, Index, NodeId, Raft, Term};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// One broken rule tends to break again at every step. This many reports of it are enough.
const REPORTS_PER_RULE: usize = 3;
/// Entries remembered at most, counted back from the newest. A node that was down for longer goes unchecked.
const MEMORY: Index = 4_000;

#[derive(Clone, Debug)]
pub struct Checker {
    majority: usize,
    violations: Vec<ViolationView>,
    checks: u64,

    leaders: BTreeMap<Term, NodeId>,
    /// Every entry that ever went to a disk, with the term of the one before it.
    written: BTreeMap<(Index, Term), (Arc<Entry>, Option<Term>)>,
    /// Everything decided, and the term by which it had been.
    decided: BTreeMap<Index, (Arc<Entry>, Term)>,
    /// Highest index applied by anyone.
    newest: Index,
    digests: BTreeMap<Index, u64>,

    keys: BTreeMap<String, RunId>,
    runs: BTreeMap<RunId, Book>,
    /// The run each worker got last, unless it has asked for another since.
    held: BTreeMap<WorkerId, RunId>,
    /// Signals that were delivered.
    signals: BTreeSet<(ClientId, u64)>,
    /// First effect of each step: what the caller was told.
    effects: BTreeMap<(RunId, u32), String>,
    seen_effects: usize,

    told_keys: BTreeMap<String, RunId>,
    told_runs: BTreeMap<RunId, Known>,

    /// When something was last finished or submitted, or a fault last ended.
    progress: Micros,
    /// An index that had been decided by then.
    goal: (Micros, Index),
}

/// A run as the log made it.
#[derive(Clone, Debug, Default)]
struct Book {
    epoch: Epoch,
    worker: WorkerId,
    /// The worker has it until then. 0: it has let go.
    until: Millis,
    signals: usize,
    finished: Vec<Arc<Finished>>,
    ended: bool,
}

#[derive(Debug, PartialEq)]
struct Finished {
    name: String,
    input: String,
    result: Outcome,
}

/// What somebody outside was told about a run. All of it only ever grows.
#[derive(Clone, Copy, Debug, Default)]
struct Known {
    epoch: Epoch,
    begun: usize,
    finished: usize,
    signals: usize,
    /// Signals acknowledged to their senders. A read may have shown them before that.
    sent: usize,
    ended: bool,
}

/// What a read has to show at least: everything acknowledged before it began.
#[derive(Clone, Copy, Debug)]
pub struct Expected {
    run: Option<RunId>,
    known: Known,
}

impl Checker {
    pub fn new(nodes: u8) -> Checker {
        Checker {
            majority: usize::from(nodes) / 2 + 1,
            violations: Vec::new(),
            checks: 0,
            leaders: BTreeMap::new(),
            written: BTreeMap::new(),
            decided: BTreeMap::new(),
            newest: 0,
            digests: BTreeMap::new(),
            keys: BTreeMap::new(),
            runs: BTreeMap::new(),
            held: BTreeMap::new(),
            signals: BTreeSet::new(),
            effects: BTreeMap::new(),
            seen_effects: 0,
            told_keys: BTreeMap::new(),
            told_runs: BTreeMap::new(),
            progress: 0,
            goal: (0, 0),
        }
    }

    pub fn violations(&self) -> &[ViolationView] {
        &self.violations
    }

    pub fn checks(&self) -> u64 {
        self.checks
    }

    /// Terms of the `count` decided entries before `end`, oldest first. Fewer if there were not so many.
    pub fn terms_before(&self, end: Index, count: usize) -> Vec<Term> {
        let newest_first = self.decided.range(..end).rev().take(count);
        let mut terms: Vec<Term> = newest_first.map(|(_, (entry, _))| entry.term).collect();
        terms.reverse();
        terms
    }

    /// Highest index applied by anyone, ever.
    pub fn newest(&self) -> Index {
        self.newest
    }

    /// The newest term that has had a leader.
    pub fn newest_term(&self) -> Term {
        self.leaders.last_key_value().map_or(0, |(term, _)| *term)
    }

    /// Terms that had a leader.
    pub fn elections(&self) -> u64 {
        self.leaders.len() as u64
    }

    fn require(&mut self, holds: bool, now: Micros, rule: &str, text: impl FnOnce() -> String) {
        self.checks += 1;
        if !holds && self.violations.iter().filter(|v| v.rule == rule).count() < REPORTS_PER_RULE {
            self.violations.push(ViolationView { at: now, rule: rule.into(), text: text() });
        }
    }

    // --------------------------------------------------------------------------------------- the log

    /// `id` leads. True if that is news.
    pub fn leads(&mut self, now: Micros, id: NodeId, raft: &Raft) -> bool {
        let term = raft.term();
        if let Some(&known) = self.leaders.get(&term) {
            self.require(known == id, now, "election_safety", || {
                format!("term {term} has two leaders, {} and {}", bowl(known), bowl(id))
            });
            return false;
        }
        self.leaders.insert(term, id);
        // Votes that arrive late can still make a leader of a term that is over, when a newer leader has decided more
        // already. It does no harm: nobody listens to it.
        let missing = self
            .decided
            .range(raft.first_index()..)
            .find(|(index, (entry, by))| *by <= term && raft.term_at(**index) != Some(entry.term))
            .map(|(index, _)| *index);
        self.require(missing.is_none(), now, "leader_completeness", || {
            format!("{} leads term {term} without entry {}, which was decided", bowl(id), missing.unwrap_or(0))
        });
        true
    }

    /// `entries` are on a disk now, right after an entry of term `before`. If two logs agree on an entry and on
    /// the one before it, they agree on everything up to there. What is lost before it gets there was never told
    /// to anybody, and a leader that has not even saved its term may use that term again for something else.
    pub fn written(&mut self, now: Micros, id: NodeId, entries: &[Entry], mut before: Option<Term>) {
        for entry in entries {
            let same = match self.written.get(&(entry.index, entry.term)) {
                // The entry before may be compacted away here.
                Some((known, was)) => **known == *entry && (before.is_none() || was.is_none() || *was == before),
                None => {
                    let copy = (Arc::new(entry.clone()), before);
                    self.written.insert((entry.index, entry.term), copy);
                    true
                }
            };
            self.require(same, now, "log_matching", || {
                let (index, term) = (entry.index, entry.term);
                format!("{} has another history up to entry {index} of term {term}", bowl(id))
            });
            before = Some(entry.term);
        }
    }

    /// `id` is about to apply this entry, in `term`. True if it is the first to do so.
    pub fn decided(&mut self, now: Micros, id: NodeId, term: Term, entry: &Entry) -> bool {
        let index = entry.index;
        if let Some((known, _)) = self.decided.get(&index).cloned() {
            self.require(*known == *entry, now, "state_machine_safety", || {
                format!("{} applies something else than the others at {index}", bowl(id))
            });
            return false;
        }
        if index <= self.newest {
            return false; // Longer ago than we remember.
        }
        let copy = self.written.get(&(index, entry.term)).map(|(copy, _)| copy.clone());
        let copy = copy.filter(|c| **c == *entry).unwrap_or_else(|| Arc::new(entry.clone()));
        self.decided.insert(index, (copy, term));
        true
    }

    /// Whether this entry is applied for the first time, given that `decided` was asked before.
    pub fn is_news(&mut self, index: Index) -> bool {
        let news = index > self.newest;
        if news {
            self.newest = index;
        }
        news
    }

    /// No node will ever go back before entry `first`, and nothing older is looked at again, except to show it.
    pub fn forget(&mut self, first: Index) {
        let from = first.max(self.newest.saturating_sub(MEMORY));
        self.written = self.written.split_off(&(from, 0));
        self.decided = self.decided.split_off(&from.saturating_sub(TAIL as Index));
        self.digests = self.digests.split_off(&from);
    }

    /// `holders(index, term)`: how many disks have that entry.
    pub fn copies(&mut self, now: Micros, first: Index, holders: impl Fn(Index, Term) -> usize) {
        let decided: Vec<(Index, Term)> = self.decided.range(first..).map(|(i, (e, _))| (*i, e.term)).collect();
        for (index, term) in decided {
            let copies = holders(index, term);
            self.require(copies >= self.majority, now, "durability", || {
                let disks = if copies == 1 { "disk" } else { "disks" };
                format!("entry {index} counts as decided, but it is on {copies} {disks} only")
            });
        }
    }

    pub fn digest(&mut self, now: Micros, id: NodeId, index: Index, digest: u64) {
        let known = *self.digests.entry(index).or_insert(digest);
        self.require(known == digest, now, "state_machine_safety", || {
            format!("{} is in another state than the others after entry {index}", bowl(id))
        });
    }

    // ------------------------------------------------------------------------------------ the engine

    /// The first replica has applied `env` and is in state `engine` now. `repeated`: it knew the request, so nothing
    /// happened, and the reply is the old one.
    pub fn applied(&mut self, now: Micros, env: &Envelope, reply: &Reply, engine: &Engine, repeated: bool) {
        match (&env.cmd, reply) {
            (Command::Submit { key, .. }, Reply::Submitted { run, .. }) => {
                let known = *self.keys.entry(key.clone()).or_insert(*run);
                self.require(known == *run, now, "submit_once", || {
                    format!("`{key}` was submitted once and runs twice, as run {known} and as run {run}")
                });
                self.progress = now;
            }
            (Command::Poll { worker, .. } | Command::Claim { worker, .. }, Reply::Assigned(given)) => {
                // Whoever asks for work gives back what it had.
                let held = if repeated { None } else { self.held.remove(worker) };
                if let Some(book) = held.and_then(|run| self.runs.get_mut(&run)) {
                    book.until = 0;
                }
                if let Some(a) = given {
                    self.handed_out(now, a.run, a.epoch, *worker, engine.clock());
                }
            }
            (Command::StepBegin { run, epoch, seq, .. }, Reply::Proceed { .. } | Reply::InDoubt { .. }) => {
                let holds = |r: &Run| r.epoch == *epoch && matches!(r.status, RunStatus::Leased { .. });
                self.require(engine.run(*run).is_some_and(holds), now, "go_ahead", || {
                    format!("run {run}, step {}: a worker may go on that no longer has the run", seq + 1)
                });
            }
            (Command::Signal { run, .. }, Reply::Ok) => {
                let sent = &mut self.runs.entry(*run).or_default().signals;
                *sent += usize::from(self.signals.insert((env.client, env.seq)));
                let (sent, known) = (*sent, engine.run(*run).map_or(0, |run| Known::of(run).signals));
                self.require(known <= sent, now, "request_once", || {
                    format!("run {run} has {known} signals, but only {sent} were sent")
                });
            }
            _ => {}
        }
        let (clock, due) = (engine.clock(), engine.next_deadline());
        self.require(due.is_none_or(|at| at >= clock), now, "timers_fire", || {
            format!("it is {clock}, and what was due at {} has not happened", due.unwrap_or(0))
        });
        if let Some(run) = subject(&env.cmd, reply).and_then(|id| engine.run(id)) {
            self.journal(now, run, engine);
            // The last of its children wakes it.
            if let Some(parent) = run.parent.filter(|_| !is_open(run)).and_then(|id| engine.run(id)) {
                self.journal(now, parent, engine);
            }
        }
    }

    fn handed_out(&mut self, now: Micros, run: RunId, epoch: Epoch, worker: WorkerId, clock: Millis) {
        let book = self.runs.entry(run).or_default();
        let (last, holder, until) = (book.epoch, book.worker, book.until);
        (book.epoch, book.worker) = (epoch, worker);
        self.held.insert(worker, run);
        let again = (epoch, worker) == (last, holder);
        self.require(epoch > last || again, now, "epoch_monotonic", || {
            format!("run {run} was handed out with epoch {epoch} after epoch {last}")
        });
        self.require(again || clock >= until, now, "lease_exclusive", || {
            format!("run {run} was given to worker {worker} before the lease of worker {holder} was over")
        });
    }

    /// Finished steps stay as they are and agree with what the services did.
    fn journal(&mut self, now: Micros, run: &Run, engine: &Engine) {
        let id = run.id;
        let has_open_child = || engine.runs().any(|r| r.parent == Some(id) && is_open(r));
        let book = self.runs.entry(id).or_default();
        book.until = if let RunStatus::Leased { until, .. } = run.status { until } else { 0 };
        let mut orphans = false;
        if !is_open(run) && !book.ended {
            book.ended = true;
            self.progress = now;
            orphans = has_open_child();
        }
        let finished = |k: usize| match run.journal.get(k) {
            Some(step) => match &step.state {
                StepState::Done(result) => Some((step, result)),
                _ => None,
            },
            None => None,
        };
        let known = book.finished.len();
        let changed = book.finished.iter().enumerate().position(|(k, old)| {
            finished(k)
                .is_none_or(|(step, result)| (&step.name, &step.input, result) != (&old.name, &old.input, &old.result))
        });
        let mut news = Vec::new();
        let mut early = None;
        for (step, result) in (known..).map_while(finished) {
            let slept = step.ended_at.map(|end| end.saturating_sub(step.started_at));
            if step.name == "sleep" && slept < step.input.parse().ok() {
                early = Some(step.seq);
            }
            orphans |= step.name == "spawn" && has_open_child();
            let (name, input, result) = (step.name.clone(), step.input.clone(), result.clone());
            if matches!(step.kind, Some(StepKind::Keyed | StepKind::AtMostOnce)) {
                news.push((step.seq, result.clone()));
            }
            book.finished.push(Arc::new(Finished { name, input, result }));
            self.progress = now;
        }
        self.require(changed.is_none(), now, "journal_immutable", || {
            format!("run {id}: the finished step {} was rewritten", changed.unwrap_or(0) + 1)
        });
        self.require(early.is_none(), now, "sleep_lasts", || {
            format!("run {id}, step {}: it woke up too early", early.unwrap_or(0) + 1)
        });
        self.require(!orphans, now, "no_orphans", || format!("run {id} went on or ended without its sub-agents"));
        for (seq, result) in news {
            self.agree(now, id, seq, &result);
        }
    }

    /// The journalled result of a step against what happened in the world.
    fn agree(&mut self, now: Micros, run: RunId, seq: u32, journalled: &Outcome) {
        let real = self.effects.get(&(run, seq));
        let holds = real == journalled.as_ref().ok();
        let text = match (real, journalled) {
            (Some(_), Ok(_)) => "the journal has another result than the service gave",
            (Some(_), Err(_)) => "it happened, but the journal says it failed",
            _ => "the journal says it happened, but the service knows nothing of it",
        };
        self.require(holds, now, "effect_recorded", || format!("run {run}, step {}: {text}", seq + 1));
    }

    // ---------------------------------------------------------------------------------- the services

    /// Looks at everything the services did since the last call.
    pub fn services(&mut self, now: Micros, services: &Services) {
        self.require(services.money_conserved(), now, "money_conserved", || {
            "the accounts and holds do not add up to what was paid in".into()
        });
        for effect in &services.effects()[self.seen_effects..] {
            let (run, seq) = (effect.run, effect.seq);
            let again = self.effects.contains_key(&(run, seq));
            self.require(!again, now, "effect_once", || {
                format!("run {run}, step {} happened twice: {}", seq + 1, effect.what)
            });
            if again {
                continue;
            }
            self.effects.insert((run, seq), effect.result.clone());
            let journalled = self.runs.get(&run).and_then(|book| book.finished.get(seq as usize)).cloned();
            if let Some(step) = journalled {
                self.agree(now, run, seq, &step.result);
            }
        }
        self.seen_effects = services.effects().len();
    }

    // ----------------------------------------------------------------------------------- the clients

    /// A client or worker got this answer. From now on every read has to show it.
    pub fn acknowledged(&mut self, cmd: &Command, reply: &Reply) {
        if let (Command::Submit { key, .. }, Reply::Submitted { run, .. }) = (cmd, reply) {
            self.told_keys.entry(key.clone()).or_insert(*run);
            self.told_runs.entry(*run).or_default();
        }
        let Some(run) = subject(cmd, reply) else { return };
        let known = self.told_runs.entry(run).or_default();
        let step = |seq: &u32| *seq as usize + 1;
        match (cmd, reply) {
            (_, Reply::Assigned(Some(a))) => {
                known.epoch = known.epoch.max(a.epoch);
                known.begun = known.begun.max(a.journal.len());
            }
            (Command::StepEnd { seq, .. }, Reply::Ok)
            | (Command::StepResolve { seq, happened: Some(_), .. }, Reply::Ok)
            | (Command::StepBegin { seq, .. } | Command::AwaitSignal { seq, .. }, Reply::Recorded(_)) => {
                known.finished = known.finished.max(step(seq));
            }
            (Command::StepBegin { seq, .. }, Reply::Proceed { .. } | Reply::InDoubt { .. })
            | (Command::StepEnd { seq, .. }, Reply::Parked)
            | (Command::Sleep { seq, .. } | Command::AwaitSignal { seq, .. }, Reply::Parked)
            | (Command::SpawnAll { seq, .. }, Reply::Parked) => known.begun = known.begun.max(step(seq)),
            (Command::Signal { .. }, Reply::Ok) => known.sent += 1,
            (Command::Finish { .. } | Command::Cancel { .. }, Reply::Ok) => known.ended = true,
            _ => {}
        }
    }

    /// To be asked when a read begins.
    pub fn expected(&self, query: &Query) -> Expected {
        let run = match query {
            Query::Run(id) => self.told_runs.contains_key(id).then_some(*id),
            Query::RunByKey(key) => self.told_keys.get(key).copied(),
            _ => None,
        };
        let known = run.and_then(|id| self.told_runs.get(&id)).copied().unwrap_or_default();
        Expected { run, known }
    }

    /// `id` is sure that it leads in `term` since a read began. At that time somebody led in term `newest`.
    pub fn confirmed(&mut self, now: Micros, id: NodeId, term: Term, newest: Term) {
        self.require(term >= newest, now, "read_linearizability", || {
            format!("{} answers a read as leader of term {term}, but term {newest} had one when it began", bowl(id))
        });
    }

    pub fn read(&mut self, now: Micros, query: &Query, expected: &Expected, reply: &QueryReply) {
        let (Some(id), QueryReply::Run(seen)) = (expected.run, reply) else { return };
        let Some(run) = seen else {
            // Old runs may be dropped, but never one that is open.
            let droppable = expected.known.ended && self.runs.len() > RETAINED_RUNS;
            return self.require(droppable, now, "read_linearizability", || {
                format!("a read of {query:?} found nothing, but run {id} was acknowledged before")
            });
        };
        self.require(run.id == id, now, "submit_once", || {
            format!("`{}` was acknowledged as run {id} and is now run {}", run.key, run.id)
        });
        let seen = Known::of(run);
        self.require(seen.covers(&expected.known), now, "read_linearizability", || {
            format!("a read of run {id} is older than what was acknowledged before it began")
        });
        // What one reader has seen, the next one has to see too.
        self.told_runs.entry(run.id).or_default().merge(&seen);
    }

    // ----------------------------------------------------------------------------------- convergence

    /// Something is broken on purpose, or was until now, so nothing has to move yet.
    pub fn disturbed(&mut self, now: Micros) {
        self.progress = now;
        self.goal = (now, self.newest);
    }

    /// All faults are gone. After `patience` without progress nothing may be left to do, and all nodes have
    /// to know everything that was decided `patience` ago.
    pub fn calm(&mut self, now: Micros, patience: Micros, applied: &[(NodeId, Index)], stuck: Option<RunId>) {
        if now >= self.goal.0 + patience {
            let goal = self.goal.1;
            for (id, applied) in applied {
                self.require(*applied >= goal, now, "convergence", || {
                    format!("{} is still at entry {applied} and should have reached {goal}", bowl(*id))
                });
            }
            self.goal = (now, self.newest);
        }
        if now >= self.progress + patience {
            self.require(stuck.is_none(), now, "convergence", || {
                format!("nothing is broken any more, but run {} does not move", stuck.unwrap_or(0))
            });
            self.progress = now;
        }
    }

    /// Everybody who was told about a run finds it in the newest state.
    pub fn kept(&mut self, now: Micros, engine: &Engine) {
        let gone = |(key, id): &(&String, &RunId)| engine.run(**id).is_none_or(|run| run.key != **key);
        let lost = self.told_keys.iter().find(gone).filter(|_| self.runs.len() <= RETAINED_RUNS);
        let lost = lost.map(|(key, id)| format!("run {id} was acknowledged as `{key}` and is gone"));
        self.require(lost.is_none(), now, "submit_once", || lost.unwrap_or_default());
    }
}

impl Known {
    fn of(run: &Run) -> Known {
        let steps = || run.journal.iter();
        let finished = steps().filter(|s| matches!(s.state, StepState::Done(_))).count();
        let delivered =
            steps().filter(|s| s.name.starts_with("signal:") && matches!(s.state, StepState::Done(Ok(_)))).count();
        Known {
            epoch: run.epoch,
            begun: run.journal.len(),
            finished,
            signals: delivered + run.mailbox.values().map(Vec::len).sum::<usize>(),
            sent: 0,
            ended: !is_open(run),
        }
    }

    fn covers(&self, less: &Known) -> bool {
        self.epoch >= less.epoch
            && self.begun >= less.begun
            && self.finished >= less.finished
            && self.signals >= less.signals.max(less.sent)
            && self.ended >= less.ended
    }

    fn merge(&mut self, other: &Known) {
        self.epoch = self.epoch.max(other.epoch);
        self.begun = self.begun.max(other.begun);
        self.finished = self.finished.max(other.finished);
        self.signals = self.signals.max(other.signals);
        self.ended |= other.ended;
    }
}

/// The run a command is about.
pub fn subject(cmd: &Command, reply: &Reply) -> Option<RunId> {
    match (cmd, reply) {
        (_, Reply::Assigned(Some(a))) => Some(a.run),
        (_, Reply::Submitted { run, .. }) => Some(*run),
        (
            Command::Heartbeat { run, .. }
            | Command::StepBegin { run, .. }
            | Command::StepEnd { run, .. }
            | Command::StepResolve { run, .. }
            | Command::Sleep { run, .. }
            | Command::AwaitSignal { run, .. }
            | Command::SpawnAll { run, .. }
            | Command::Finish { run, .. }
            | Command::Signal { run, .. }
            | Command::Cancel { run, .. },
            _,
        ) => Some(*run),
        _ => None,
    }
}

/// Nodes are bowls to people, counted from 1.
pub fn bowl(id: NodeId) -> String {
    format!("bowl {}", id + 1)
}

/// Rules that only a broken engine or a very unlucky mutant would break.
#[cfg(test)]
mod tests {
    use super::*;
    use kintsugi_core::engine::Assignment;
    use kintsugi_core::raft::Payload;

    fn rules(checker: &Checker) -> Vec<&str> {
        checker.violations.iter().map(|v| v.rule.as_str()).collect()
    }

    fn entry(index: Index, term: Term, cmd: Command) -> Entry {
        Entry { term, index, payload: Payload::Cmd(Envelope { client: 1, seq: index, now: 0, cmd }) }
    }

    fn handed_out(checker: &mut Checker, worker: WorkerId, epoch: Epoch) {
        let cmd = Command::Poll { worker, agents: vec![], lease_ms: 1 };
        let (agent, input) = (String::new(), String::new());
        let a = Assignment { run: 1, epoch, agent, input, journal: vec![], lease_until: 0, tokens_left: 0 };
        let env = Envelope { client: 1, seq: 1, now: 0, cmd };
        checker.applied(0, &env, &Reply::Assigned(Some(Box::new(a))), &Engine::default(), false);
    }

    #[test]
    fn epochs_only_grow() {
        let mut checker = Checker::new(3);
        handed_out(&mut checker, 1, 1);
        // The same answer again, because the first copy was lost.
        handed_out(&mut checker, 1, 1);
        handed_out(&mut checker, 2, 2);
        assert!(rules(&checker).is_empty());
        handed_out(&mut checker, 3, 2);
        handed_out(&mut checker, 1, 1);
        assert_eq!(rules(&checker), ["epoch_monotonic"; 2]);
    }

    #[test]
    fn logs_that_share_an_entry_share_their_past() {
        let mut checker = Checker::new(3);
        checker.written(0, 0, &[entry(1, 1, Command::Tick), entry(2, 2, Command::Tick)], Some(0));
        checker.written(0, 1, &[entry(2, 2, Command::Tick)], Some(1));
        checker.written(0, 1, &[entry(2, 3, Command::Tick)], Some(1));
        assert!(rules(&checker).is_empty());
        checker.written(0, 2, &[entry(2, 2, Command::Tick)], Some(2));
        checker.written(0, 2, &[entry(1, 1, Command::Cancel { run: 1, reason: String::new() })], Some(0));
        assert_eq!(rules(&checker), ["log_matching"; 2]);
    }

    #[test]
    fn a_calm_cluster_has_to_move() {
        let mut checker = Checker::new(3);
        checker.disturbed(100);
        checker.calm(149, 50, &[(0, 0)], Some(1));
        assert!(rules(&checker).is_empty());
        checker.calm(150, 50, &[(0, 0)], Some(1));
        assert_eq!(rules(&checker), ["convergence"]);
        // A node that falls behind for good.
        assert!(checker.is_news(7));
        checker.calm(200, 50, &[(0, 7), (1, 3)], None);
        checker.calm(250, 50, &[(0, 7), (1, 3)], None);
        assert_eq!(rules(&checker), ["convergence"; 2]);
    }

    #[test]
    fn a_read_shows_what_was_acknowledged_before_it_began() {
        let mut engine = Engine::default();
        let mut checker = Checker::new(3);
        let mut now = 0;
        let mut send = |checker: &mut Checker, cmd: Command| {
            now += 1;
            let reply = engine.apply(&Envelope { client: 1, seq: now, now, cmd: cmd.clone() });
            checker.acknowledged(&cmd, &reply);
            engine.query(&Query::Run(1))
        };
        let query = Query::Run(1);
        let submit = Command::Submit { key: "k".into(), agent: "a".into(), input: "".into(), token_budget: 0 };
        let submitted = send(&mut checker, submit);
        let early = checker.expected(&query);
        send(&mut checker, Command::Signal { run: 1, name: "s".into(), payload: "p".into() });
        let late = checker.expected(&query);

        checker.read(0, &query, &early, &submitted);
        assert!(rules(&checker).is_empty(), "the signal was acknowledged after the read began");
        checker.read(0, &query, &late, &submitted);
        checker.read(0, &query, &early, &QueryReply::Run(None));
        assert_eq!(rules(&checker), ["read_linearizability"; 2]);
    }
}
