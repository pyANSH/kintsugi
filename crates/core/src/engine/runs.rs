//! The life of a run: submitted, leased, parked, woken, closed.
use super::steps::{parse_resolve, resolve_signal, settle};
use super::table::is_open;
use super::{Engine, Outcome};
use crate::engine::types::*;
use crate::mutants::Mutant;

impl Engine {
    pub(super) fn holds_lease(&self, id: RunId, epoch: Epoch) -> bool {
        self.table.get(id).is_some_and(|run| {
            let holder = run.epoch == epoch || self.mutants.has(Mutant::NoFencing);
            holder && matches!(run.status, RunStatus::Leased { .. })
        })
    }

    /// The run, if this epoch holds its lease right now.
    pub(super) fn leased(&mut self, id: RunId, epoch: Epoch) -> Result<&mut Run, Reply> {
        let holds = self.holds_lease(id, epoch);
        let run = self.table.get_mut(id).ok_or(Reply::NotFound)?;
        if holds {
            return Ok(run);
        }
        self.totals.fenced += 1;
        Err(Reply::Fenced { current: run.epoch })
    }

    pub(super) fn submit(&mut self, key: &str, agent: &str, input: &str, token_budget: u64) -> Outcome {
        if let Some(run) = self.table.by_key(key).filter(|_| !self.mutants.has(Mutant::NoDedup)) {
            return Ok(Reply::Submitted { run, existing: true });
        }
        let run = self.table.insert(None, key.to_owned(), agent, input, token_budget, self.clock);
        Ok(Reply::Submitted { run, existing: false })
    }

    pub(super) fn poll(&mut self, worker: WorkerId, agents: &[String], lease_ms: Millis) -> Outcome {
        self.take_back_from(worker);
        match self.table.first_ready(agents) {
            Some(id) => self.assign(id, worker, lease_ms),
            None => Ok(Reply::Assigned(None)),
        }
    }

    pub(super) fn claim(
        &mut self,
        id: RunId,
        worker: WorkerId,
        epoch: Option<Epoch>,
        lease_ms: Millis,
    ) -> Outcome {
        let run = self.table.get(id).ok_or(Reply::NotFound)?;
        let fenced = Reply::Fenced { current: run.epoch };
        if epoch.is_some_and(|epoch| epoch != run.epoch) {
            return Err(fenced);
        }
        match run.status {
            RunStatus::Ready => {}
            RunStatus::Leased { worker: holder, .. } if holder == worker => {}
            RunStatus::Waiting | RunStatus::Paused => return Err(Reply::Parked),
            RunStatus::Leased { .. } | RunStatus::Done(_) | RunStatus::Cancelled(_) => return Err(fenced),
        }
        self.take_back_from(worker);
        self.assign(id, worker, lease_ms)
    }

    /// The worker asks for work. If it still has some, it restarted and forgot.
    fn take_back_from(&mut self, worker: WorkerId) {
        if let Some(held) = self.table.leased_by(worker) {
            self.abandon(held);
        }
    }

    /// Hands a ready run to a worker that holds none.
    fn assign(&mut self, id: RunId, worker: WorkerId, lease_ms: Millis) -> Outcome {
        let until = self.clock.saturating_add(lease_ms);
        self.table.lease(id, worker, until);
        self.totals.takeovers += u64::from(self.table.take_abandoned(id));

        let run = self.table.get_mut(id).ok_or(Reply::NotFound)?;
        run.epoch += 1;
        Ok(Reply::Assigned(Some(Box::new(Assignment {
            run: id,
            epoch: run.epoch,
            agent: run.agent.clone(),
            input: run.input.clone(),
            journal: run.journal.clone(),
            lease_until: until,
            tokens_left: run.token_budget.saturating_sub(run.tokens_used),
        }))))
    }

    pub(super) fn heartbeat(&mut self, id: RunId, epoch: Epoch, lease_ms: Millis) -> Outcome {
        let wanted = self.clock.saturating_add(lease_ms);
        if let RunStatus::Leased { worker, until } = self.leased(id, epoch)?.status {
            let until = until.max(wanted);
            self.table.lease(id, worker, until);
        }
        Ok(Reply::Ok)
    }

    pub(super) fn finish(&mut self, id: RunId, epoch: Epoch, result: &Result<String, String>) -> Outcome {
        let run = self.leased(id, epoch)?;
        if let Some(open) = run.journal.last().filter(|s| !matches!(s.state, StepState::Done(_))) {
            let why = format!("the agent finished while step {} `{}` is open", open.seq, open.name);
            return Err(self.diverge(id, why));
        }
        self.close(id, RunStatus::Done(result.clone()));
        Ok(Reply::Ok)
    }

    pub(super) fn signal(&mut self, id: RunId, name: &str, payload: &str) -> Outcome {
        let now = self.clock;
        let run = self.table.get_mut(id).ok_or(Reply::NotFound)?;
        if !is_open(run) {
            return Err(Reply::Fenced { current: run.epoch });
        }
        if name == "budget" {
            run.token_budget = run.token_budget.saturating_add(payload.trim().parse().unwrap_or(0));
        }

        if let Some(step) = run.journal.last_mut() {
            if matches!(&step.state, StepState::AwaitingSignal { name: awaited, .. } if awaited == name) {
                settle(step, Ok(payload.to_owned()), now);
                self.table.wake(id, now);
                return Ok(Reply::Ok);
            }
        }
        if let Some((seq, attempt)) = parse_resolve(name) {
            let about = (seq, attempt.unwrap_or(1));
            let doubt = run.journal.last().filter(|s| matches!(s.state, StepState::InDoubt { .. }));
            let step = doubt.filter(|s| (s.seq, s.attempts) == about).ok_or(Reply::NotFound)?;
            run.mailbox.entry(resolve_signal(step)).or_default().push(payload.to_owned());
            // A run that waits in the middle of a doubt waits for this.
            if run.status == RunStatus::Waiting {
                self.table.wake(id, now);
            }
            return Ok(Reply::Ok);
        }
        run.mailbox.entry(name.to_owned()).or_default().push(payload.to_owned());
        if run.status == RunStatus::Paused && run.tokens_used < run.token_budget {
            self.table.wake(id, now);
        }
        Ok(Reply::Ok)
    }

    /// Takes the whole tree below the run with it. Iterative: nesting depth is up to the agents.
    pub(super) fn cancel(&mut self, id: RunId, reason: &str) -> Outcome {
        let run = self.table.get(id).ok_or(Reply::NotFound)?;
        if !is_open(run) {
            return Err(Reply::Fenced { current: run.epoch });
        }
        let mut pending = vec![id];
        while let Some(id) = pending.pop() {
            if self.table.is_open(id) {
                pending.extend_from_slice(self.table.children(id));
                self.close(id, RunStatus::Cancelled(reason.to_owned()));
            }
        }
        Ok(Reply::Ok)
    }

    /// Fails a run whose agent contradicts its own journal. Going on would act on a history that never was.
    pub(super) fn diverge(&mut self, id: RunId, why: String) -> Reply {
        self.close(id, RunStatus::Done(Err(why.clone())));
        Reply::Diverged(why)
    }

    fn close(&mut self, id: RunId, status: RunStatus) {
        match status {
            RunStatus::Done(Ok(_)) => self.totals.done += 1,
            RunStatus::Done(Err(_)) => self.totals.failed += 1,
            _ => self.totals.cancelled += 1,
        }
        if let Some(parent) = self.table.close(id, status, self.clock) {
            self.children_closed(parent);
        }
    }

    /// Takes the run from its worker. An effect that cannot be repeated may be under way: it is now in doubt.
    pub(super) fn give_back(&mut self, id: RunId) {
        let now = self.clock;
        let blind = self.mutants.has(Mutant::BlindRetry);
        let Some(run) = self.table.get_mut(id) else {
            return;
        };
        if let Some(step) = run.journal.last_mut().filter(|s| s.kind == Some(StepKind::AtMostOnce) && !blind)
        {
            if let StepState::Started { epoch } = step.state {
                step.state = StepState::InDoubt { epoch };
            }
        }
        self.table.wake(id, now);
    }

    /// `give_back` for a worker that vanished; whoever gets the run next has taken it over.
    fn abandon(&mut self, id: RunId) {
        self.give_back(id);
        self.table.mark_abandoned(id);
    }

    pub(super) fn fire_timers(&mut self) {
        while let Some((_, id)) = self.table.next_timer().filter(|(at, _)| *at <= self.clock) {
            let now = self.clock;
            let Some(run) = self.table.get_mut(id) else {
                return;
            };
            if matches!(run.status, RunStatus::Leased { .. }) {
                self.abandon(id);
                continue;
            }
            if let Some(step) = run.journal.last_mut() {
                match step.state {
                    StepState::Sleeping { .. } => settle(step, Ok(String::new()), now),
                    StepState::AwaitingSignal { .. } => settle(step, Err("timeout".to_owned()), now),
                    // A failed step waits for its next `StepBegin`.
                    _ => {}
                }
            }
            self.table.wake(id, now);
        }
    }
}
