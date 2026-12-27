//! Clients: people and programs that submit runs, look at them and approve what needs approval.
use crate::agents::{APPROVAL_SIGNAL, APPROVED};
use crate::check::Expected;
use crate::ctx::{Ctx, Event};
use crate::net::{Addr, Ask, Told};
use crate::op::Micros;
use crate::services::{Answer, Request, Services};
use crate::session::{Heard, Session};
use crate::story::is_open;
use crate::worker::NEVER_HAPPENED;
use kintsugi_core::engine::{
    resolve_signal, Command, Engine, Query, QueryReply, Reply, Run, RunId, RunStatus, StepState,
};
use std::collections::VecDeque;

#[derive(Clone, Debug)]
pub enum Errand {
    Submit { key: String, agent: String, input: String },
    Signal { run: RunId, name: String, payload: String },
    Cancel { run: RunId },
    Look(Query),
}

impl Errand {
    pub fn list(limit: u32) -> Errand {
        Errand::Look(Query::Runs { limit, before: None })
    }

    /// What a person says about the mail in doubt of this run, see `Op::LookUp`. The answer names the attempt, and no
    /// attempt before the present epoch can change it any more. `None`: nothing is in doubt, or the outbox cannot be
    /// opened right now.
    pub fn look_up(now: Micros, engine: &Engine, services: &mut Services, id: RunId) -> Option<Errand> {
        let run = engine.run(id).filter(|run| is_open(run))?;
        let step = run.journal.last()?;
        let StepState::InDoubt { epoch } = step.state else { return None };
        let fence = Request::Fence { key: format!("r{id}/s{}", step.seq), epoch: run.epoch.max(epoch + 1) };
        let payload = match services.call(now, &fence).answer {
            Answer::Happened(Some(Ok(result))) => result,
            Answer::Happened(_) => NEVER_HAPPENED.to_owned(),
            _ => return None,
        };
        Some(Errand::Signal { run: id, name: resolve_signal(step), payload })
    }
}

/// A run somebody submitted and told the others about.
#[derive(Clone, Debug)]
pub struct Job {
    key: String,
    run: RunId,
    ended: bool,
    /// Somebody already thinks about the approval.
    asked: bool,
}

#[derive(Clone, Debug)]
pub struct Client {
    id: u64,
    session: Session,
    errands: VecDeque<Errand>,
    /// What the current read has to show at least.
    expected: Option<Expected>,
    approves: bool,
}

impl Client {
    pub fn new(id: u64, approves: bool, ctx: &mut Ctx) -> Client {
        let session = Session::new(Addr::Client(id), id, ctx);
        Client { id, session, errands: VecDeque::new(), expected: None, approves }
    }

    pub fn add(&mut self, ctx: &mut Ctx, errand: Errand) {
        self.errands.push_back(errand);
        self.next(ctx);
    }

    fn next(&mut self, ctx: &mut Ctx) {
        if !self.session.is_idle() {
            return;
        }
        let Some(errand) = self.errands.pop_front() else { return };
        let ask = match errand {
            Errand::Submit { key, agent, input } => {
                Ask::Do(Command::Submit { key, agent, input, token_budget: ctx.token_budget })
            }
            Errand::Signal { run, name, payload } => Ask::Do(Command::Signal { run, name, payload }),
            Errand::Cancel { run } => Ask::Do(Command::Cancel { run, reason: "somebody changed their mind".into() }),
            Errand::Look(query) => {
                self.expected = Some(ctx.check.expected(&query));
                Ask::See(query)
            }
        };
        self.session.ask(ctx, ask);
    }

    /// Looks at one of the runs, mostly at those that are not over.
    pub fn look(&mut self, ctx: &mut Ctx) {
        let pause = ctx.draw(ctx.timing.look);
        ctx.after(pause, Event::Look { client: self.id });
        if !self.session.is_idle() || !self.errands.is_empty() {
            return;
        }
        let any = ctx.rng.chance(100_000);
        let candidates: Vec<&Job> = ctx.jobs.iter().filter(|j| any || !j.ended).collect();
        let nth = ctx.rng.range(0, candidates.len() as u64) as usize;
        let Some(job) = candidates.get(nth) else { return };
        let query = if job.run % 2 == 0 { Query::Run(job.run) } else { Query::RunByKey(job.key.clone()) };
        self.add(ctx, Errand::Look(query));
    }

    pub fn on_resend(&mut self, ctx: &mut Ctx, tries: u64) {
        self.session.on_resend(ctx, tries);
    }

    pub fn on_told(&mut self, ctx: &mut Ctx, seq: u64, told: Told) {
        let Some((ask, heard)) = self.session.on_told(ctx, seq, told) else { return };
        match (&*ask, heard) {
            (Ask::Do(Command::Submit { key, .. }), Heard::Done(Reply::Submitted { run, .. })) => {
                ctx.jobs.push(Job { key: key.clone(), run, ended: false, asked: false });
            }
            (Ask::See(query), Heard::Seen(reply)) => {
                if let Some(expected) = self.expected.take() {
                    ctx.check.read(ctx.now, query, &expected, &reply);
                }
                if let QueryReply::Run(Some(run)) = reply {
                    self.saw(ctx, &run);
                }
            }
            _ => {}
        }
        self.next(ctx);
    }

    fn saw(&mut self, ctx: &mut Ctx, run: &Run) {
        let Some(job) = ctx.jobs.iter_mut().find(|j| j.run == run.id) else { return };
        job.ended |= matches!(run.status, RunStatus::Done(_) | RunStatus::Cancelled(_));
        let waits = run.journal.last().is_some_and(
            |step| matches!(&step.state, StepState::AwaitingSignal { name, .. } if name == APPROVAL_SIGNAL),
        );
        if self.approves && waits && !job.asked {
            job.asked = true;
            let payload = if ctx.rng.chance(850_000) { APPROVED[0] } else { "no" }.to_owned();
            let errand = Errand::Signal { run: run.id, name: APPROVAL_SIGNAL.to_owned(), payload };
            let thinks = ctx.draw(ctx.timing.approve);
            ctx.after(thinks, Event::Errand { client: self.id, errand });
        }
    }
}
