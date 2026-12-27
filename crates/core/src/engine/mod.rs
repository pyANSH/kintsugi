//! The durable agent engine: a replicated, deterministic state machine.
//!
//! [`Engine::apply`] is the only way in. Every replica applies the same log and must end in the same state,
//! so nothing here reads a clock, draws a random number or iterates in hash order. It is also total: any
//! command, however malformed, gets a reply and never a panic.
//!
//! What a host or worker author has to know beyond the types:
//!
//! - Step numbers start at 0 and equal the step's position in the journal.
//! - A deadline is due once the engine clock reaches it. Timers fire before the command that carried the new
//!   time, so a signal stamped at the very millisecond of a timeout comes too late and stays in the mailbox.
//! - `StepEnd` with an error means "it failed", not "I do not know". A worker that cannot tell what became of
//!   an at-most-once step sends `StepBegin` again. The engine cannot tell either, so the step is in doubt; and
//!   because a fence only stops *older* epochs, the run goes back to `Ready` (reply `Parked`) and is settled
//!   under the next epoch.
//! - After `InDoubt`, `StepResolve` answers `Ok`; if the attempt never happened, `StepBegin` then proceeds.
//!   When only a person can tell, `AwaitSignal` with the seq of that step and the name `resolve:<seq>` parks
//!   the run without a timeout. Asked again after the signal it returns the payload, and keeps returning it
//!   until `StepResolve`, so a crash in between loses nothing.
//! - The person's answer is the signal `resolve:<seq>:<attempt>`, see [`resolve_signal`]. Without the attempt
//!   it means the first. An answer is accepted only while that very attempt is in doubt, otherwise the reply is
//!   `NotFound`: a late one must not settle a later attempt, and "no" about an attempt that still has its
//!   lease may be untrue a moment later.
//! - A signal for a run that is over is answered `Fenced`: it was not delivered.
//! - A `budget` signal with a number adds tokens at once, and is a signal like any other besides: it is
//!   delivered to a run that awaits that name and kept for one that does not yet.
//! - `Poll` hands out the run that has been ready longest, so none is starved by one that keeps coming back.
//!   A worker names the agents it can run and gets no others. A run whose agent nobody names stays ready.
//! - `Claim` is a `Poll` for one run. It is granted if the run is ready, or if the same worker holds it: a
//!   worker that asks for what it has restarted and forgot. Otherwise it is refused and changes nothing.
//!   `Fenced`: another worker's lease stands, the run is over, or it is no longer at the epoch given.
//!   `Parked`: it waits or is paused. `NotFound`: unknown or dropped.
//! - Every grant raises the epoch, and with it everything the last holder may still say is refused. So whoever
//!   knows that a holder is gone need not wait for its lease to end: it claims in the name of that worker.
//! - A worker holds one run. With the next one it is granted, or with any `Poll`, it gives back the one it had.
//!   A process that wants to hold several is several workers.
//! - A repeated request gets its first answer. But an answer that tells a worker to go on (to `Poll`, `Claim`,
//!   `Heartbeat` and `StepBegin`) is given only while the lease stands. After that the answer is `Fenced`,
//!   or `NotFound` if the run was dropped.
//! - The newest [`RETAINED_RUNS`] closed submissions and as many closed sub-agents are kept, plus sub-agents
//!   whose parent is still open. A dropped run is `NotFound`, but its key goes on naming it until
//!   [`KEY_MEMORY_MS`] after its end, and beyond that while it is among the newest [`RETAINED_KEYS`] of dropped runs. Only
//!   then does submitting the key start a new run.
//! - A session idle for more than [`SESSION_IDLE_MS`] is dropped, unless it is among the newest
//!   [`RETAINED_SESSIONS`]. A request repeated after that is new.
mod clock;
mod digest;
mod runs;
mod sessions;
mod steps;
mod table;
mod types;

pub use clock::HostClock;
pub use sessions::{RETAINED_SESSIONS, SESSION_IDLE_MS};
pub use steps::resolve_signal;
pub use table::{SharedRun, KEY_MEMORY_MS, RETAINED_KEYS, RETAINED_RUNS};
pub use types::*;

use crate::mutants::{Mutant, Mutants};
use serde::{Deserialize, Serialize};
use sessions::{Lease, Sessions};
use table::Table;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Engine {
    mutants: Mutants,
    /// The largest `now` seen, so it never runs backwards when leadership moves to a slower clock.
    clock: Millis,
    sessions: Sessions,
    table: Table,
    /// Lifetime counters. The number of runs in each open state is counted when asked for.
    totals: Stats,
}

/// What the engine found for a [`Query`]. As JSON it is the same as the [`QueryReply`].
#[derive(Clone, Debug, Serialize)]
pub enum Found {
    Run(Option<SharedRun>),
    Runs(Vec<SharedRun>),
    Stats(Stats),
}

/// `Err` is a refusal. Both sides are replies; the split only lets checks use `?`.
type Outcome = Result<Reply, Reply>;

impl Engine {
    pub fn with_mutants(mutants: Mutants) -> Engine {
        Engine { mutants, ..Engine::default() }
    }

    pub fn apply(&mut self, env: &Envelope) -> Reply {
        self.clock = self.clock.max(env.now);
        self.fire_timers();

        let has_session = env.client != 0;
        if has_session && !self.mutants.has(Mutant::NoDedup) {
            if let Some(reply) = self.recall(env.client, env.seq) {
                return reply;
            }
        }
        let reply = self.execute(&env.cmd).unwrap_or_else(|refusal| refusal);
        if has_session {
            self.sessions.store(env.client, env.seq, reply.clone(), permit(&env.cmd, &reply), self.clock);
        }
        self.sessions.expire(self.clock);
        self.table.forget(self.clock);
        reply
    }

    /// The answer to a request that is not to be applied. A permission whose first copy was lost may have been
    /// taken back since, by a cancel or a takeover, and must not reach the worker now.
    fn recall(&mut self, client: ClientId, seq: u64) -> Option<Reply> {
        let (reply, permit) = self.sessions.recall(client, seq, self.clock)?;
        if let Some(Err(refusal)) = permit.map(|(run, epoch)| self.leased(run, epoch)) {
            return Some(refusal);
        }
        self.totals.deduped += u64::from(reply != Reply::StaleSeq);
        Some(reply)
    }

    fn execute(&mut self, cmd: &Command) -> Outcome {
        match cmd {
            Command::Submit { key, agent, input, token_budget } => {
                self.submit(key, agent, input, *token_budget)
            }
            Command::Poll { worker, agents, lease_ms } => self.poll(*worker, agents, *lease_ms),
            Command::Claim { run, worker, epoch, lease_ms } => self.claim(*run, *worker, *epoch, *lease_ms),
            Command::Heartbeat { run, epoch, lease_ms } => self.heartbeat(*run, *epoch, *lease_ms),
            Command::StepBegin { run, epoch, seq, name, kind, input } => {
                self.step_begin(*run, *epoch, *seq, name, *kind, input)
            }
            Command::StepEnd { run, epoch, seq, result, tokens, retry_ms } => {
                self.step_end(*run, *epoch, *seq, result, *tokens, *retry_ms)
            }
            Command::StepResolve { run, epoch, seq, happened } => {
                self.step_resolve(*run, *epoch, *seq, happened.as_ref())
            }
            Command::Sleep { run, epoch, seq, ms } => self.sleep(*run, *epoch, *seq, *ms),
            Command::AwaitSignal { run, epoch, seq, name, timeout_ms } => {
                self.await_signal(*run, *epoch, *seq, name, *timeout_ms)
            }
            Command::SpawnAll { run, epoch, seq, children } => self.spawn_all(*run, *epoch, *seq, children),
            Command::Finish { run, epoch, result } => self.finish(*run, *epoch, result),
            Command::Signal { run, name, payload } => self.signal(*run, name, payload),
            Command::Cancel { run, reason } => self.cancel(*run, reason),
            Command::Tick => Ok(Reply::Ok),
        }
    }

    pub fn query(&self, q: &Query) -> QueryReply {
        let copy = |run: SharedRun| Run::clone(&run);
        match self.look_up(q) {
            Found::Run(run) => QueryReply::Run(run.map(copy).map(Box::new)),
            Found::Runs(runs) => QueryReply::Runs(runs.into_iter().map(copy).collect()),
            Found::Stats(stats) => QueryReply::Stats(stats),
        }
    }

    /// The answer of [`Engine::query`] without a copy of any run, so this is quick however large the runs are. It
    /// stays what it is while the engine goes on, and can be sent to another thread.
    pub fn look_up(&self, q: &Query) -> Found {
        match q {
            Query::Run(id) => Found::Run(self.table.share(*id)),
            Query::RunByKey(key) => Found::Run(self.table.by_key(key).and_then(|id| self.table.share(id))),
            Query::Runs { limit, before } => {
                Found::Runs(self.table.share_newest(*before).take(*limit as usize).collect())
            }
            Query::Stats => Found::Stats(self.stats()),
        }
    }

    fn stats(&self) -> Stats {
        let mut stats = Stats { clock: self.clock, ..self.totals.clone() };
        for run in self.table.runs() {
            match run.status {
                RunStatus::Ready => stats.ready += 1,
                RunStatus::Leased { .. } => stats.leased += 1,
                RunStatus::Waiting => stats.waiting += 1,
                RunStatus::Paused => stats.paused += 1,
                RunStatus::Done(_) | RunStatus::Cancelled(_) => {}
            }
        }
        stats
    }

    /// The earliest lease or timer. The leader proposes a `Tick` when its clock gets there.
    pub fn next_deadline(&self) -> Option<Millis> {
        self.table.next_timer().map(|(at, _)| at)
    }

    /// How many runs are ready, by agent. Agents without any are left out.
    pub fn ready(&self) -> impl Iterator<Item = (&str, usize)> {
        self.table.ready()
    }

    /// The run this worker holds.
    pub fn leased_by(&self, worker: WorkerId) -> Option<RunId> {
        self.table.leased_by(worker)
    }

    /// Equal states give equal digests on every platform.
    pub fn digest(&self) -> u64 {
        digest::fnv1a(self)
    }

    /// The state to put in a snapshot.
    pub fn for_snapshot(&self) -> Engine {
        let mut copy = self.clone();
        if self.mutants.has(Mutant::SnapshotDropsSessions) {
            copy.sessions = Sessions::default();
        }
        copy
    }

    /// Oldest first.
    pub fn runs(&self) -> impl Iterator<Item = &Run> {
        self.table.runs()
    }

    pub fn run(&self, id: RunId) -> Option<&Run> {
        self.table.get(id)
    }

    pub fn clock(&self) -> Millis {
        self.clock
    }

    /// The reply to this very request, if it has been applied, is the client's latest and still stands.
    pub fn session_reply(&self, client: ClientId, seq: u64) -> Option<&Reply> {
        let (reply, permit) = self.sessions.reply(client, seq)?;
        permit.is_none_or(|(run, epoch)| self.holds_lease(run, epoch)).then_some(reply)
    }
}

/// The lease under which this reply lets a worker act.
fn permit(cmd: &Command, reply: &Reply) -> Option<Lease> {
    match (cmd, reply) {
        (_, Reply::Assigned(Some(a))) => Some((a.run, a.epoch)),
        (Command::StepBegin { run, epoch, .. }, Reply::Proceed { .. } | Reply::InDoubt { .. })
        | (Command::Heartbeat { run, epoch, .. }, Reply::Ok) => Some((*run, *epoch)),
        _ => None,
    }
}
