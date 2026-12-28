//! A worker: takes a run, asks the agent for its next action, and carries it out the careful way.
//!
//! The order is always the same: record the intent, act, record the outcome. A worker that cannot tell what
//! became of an attempt begins the step again and lets the engine decide what that means. It keeps nothing
//! that survives a crash, though whoever starts it again may know which run it had last. It never trusts its own
//! idea of the time.
use crate::agents::agent;
use crate::ctx::{Ctx, Event};
use crate::net::{Addr, Ask, Body, Told};
use crate::op::Micros;
use crate::services::{Answer, Outcome, Request, StepCall};
use crate::session::{worker_session, Heard, Session};
use kintsugi_core::agent::Action;
use kintsugi_core::engine::{Assignment, Command, Epoch, Reply, RunId, StepKind, StepRecord, StepState};
use kintsugi_core::mutants::Mutant;
use std::sync::Arc;

/// What a person answers about a mail that never went out. Any other answer is what the mail service said about it.
pub const NEVER_HAPPENED: &str = "no";

#[derive(Clone, Debug)]
pub struct Worker {
    pub id: u64,
    /// What it can run. Empty: everything.
    agents: Vec<String>,
    /// The run it had last. Whoever starts it again knows that much.
    last: Option<RunId>,
    /// Everything a crash takes. `None`: the process is dead.
    pub mind: Option<Mind>,
    starts: u32,
    pub paused_until: Option<Micros>,
    /// What arrived while it was frozen. It will read all of it as if no time had passed.
    pub missed: Vec<Event>,
}

#[derive(Clone, Debug)]
pub struct Mind {
    session: Session,
    /// Heartbeats have a session of their own, so that they never wait behind a slow request.
    heart: Session,
    pub task: Option<Task>,
    /// The service call under way, or due to be repeated.
    pub call: Option<Call>,
    /// Names the one alarm that still counts. 0: none does.
    alarm: u64,
}

#[derive(Clone, Debug)]
pub struct Task {
    pub run: RunId,
    pub epoch: Epoch,
    agent: String,
    input: String,
    /// Finished steps.
    journal: Vec<StepRecord>,
    pub step: Option<Step>,
    /// Result of a call made too early, see `Mutant::EffectBeforeIntent`.
    early: Option<Answer>,
}

/// The step the agent wants now.
#[derive(Clone, Debug)]
pub struct Step {
    pub name: String,
    pub kind: Option<StepKind>,
    input: String,
    max_attempts: u32,
    attempt: u32,
}

#[derive(Clone, Debug)]
pub struct Call {
    pub request: Arc<Request>,
    ticket: u64,
}

impl Worker {
    pub fn new(id: u64, agents: Vec<String>) -> Worker {
        Worker { id, agents, last: None, mind: None, starts: 0, paused_until: None, missed: Vec::new() }
    }

    /// It is up, and can run every agent.
    pub fn takes_anything(&self) -> bool {
        self.mind.is_some() && self.paused_until.is_none() && self.agents.is_empty()
    }

    pub fn start(&mut self, ctx: &mut Ctx) {
        if self.mind.is_some() {
            return;
        }
        self.starts += 1;
        let mut session = |heart| Session::new(Addr::Worker(self.id), worker_session(self.id, self.starts, heart), ctx);
        let (session, heart) = (session(false), session(true));
        self.mind = Some(Mind { session, heart, task: None, call: None, alarm: 0 });
        self.rest(ctx);
    }

    /// True if it was alive.
    pub fn crash(&mut self) -> bool {
        self.paused_until = None;
        self.missed.clear();
        self.mind.take().is_some()
    }

    /// Handles an event, now or when it wakes up.
    pub fn on_event(&mut self, ctx: &mut Ctx, event: Event) {
        if self.paused_until.is_some() {
            return self.missed.push(event);
        }
        let Some(mind) = &mut self.mind else { return };
        match event {
            Event::Deliver(packet) => match Arc::unwrap_or_clone(packet).body {
                Body::Told { client, seq, told } => self.on_told(ctx, client, seq, told),
                Body::Result { ticket, answer } => self.on_result(ctx, ticket, answer),
                _ => {}
            },
            Event::Resend { client, tries, .. } => {
                for session in [&mut mind.session, &mut mind.heart] {
                    if session.client == client {
                        session.on_resend(ctx, tries);
                    }
                }
            }
            Event::Alarm { token, .. } if token == mind.alarm => self.on_alarm(ctx),
            Event::Beat { token, .. } => self.on_beat(ctx, token),
            _ => {}
        }
    }

    /// False if it was paused again meanwhile, or restarted.
    pub fn wake(&mut self, ctx: &mut Ctx) -> bool {
        if self.paused_until.is_none_or(|until| until > ctx.now) {
            return false;
        }
        self.paused_until = None;
        for event in std::mem::take(&mut self.missed) {
            self.on_event(ctx, event);
        }
        true
    }

    fn alarm(&mut self, ctx: &mut Ctx, delay: Micros) {
        let Some(mind) = &mut self.mind else { return };
        mind.alarm = ctx.next_id();
        ctx.after(delay, Event::Alarm { worker: self.id, token: mind.alarm });
    }

    /// Either there was nothing to do a moment ago, or a service call got no answer or was refused.
    fn on_alarm(&mut self, ctx: &mut Ctx) {
        let Some(mind) = &mut self.mind else { return };
        match mind.call.take() {
            None => self.poll(ctx),
            Some(Call { request, .. }) if repeats_call(&request, ctx) => self.call(ctx, request),
            // It may have happened or not. The engine knows what to do about that.
            Some(_) => self.go_on(ctx),
        }
    }

    fn rest(&mut self, ctx: &mut Ctx) {
        let pause = ctx.draw(ctx.timing.rest);
        self.alarm(ctx, pause);
    }

    fn poll(&mut self, ctx: &mut Ctx) {
        let (worker, lease_ms) = (self.id, ctx.timing.lease_ms);
        let cmd = match self.last.take().filter(|_| ctx.timing.picky && ctx.rng.chance(300_000)) {
            Some(run) => Command::Claim { run, worker, epoch: None, lease_ms },
            None => Command::Poll { worker, agents: self.agents.clone(), lease_ms },
        };
        self.tell(ctx, cmd);
    }

    fn tell(&mut self, ctx: &mut Ctx, cmd: Command) {
        if let Some(mind) = &mut self.mind {
            mind.session.ask(ctx, Ask::Do(cmd));
        }
    }

    /// Lets go of the run and looks for another.
    fn drop_task(&mut self, ctx: &mut Ctx) {
        if let Some(mind) = &mut self.mind {
            mind.task = None;
            mind.call = None;
            mind.alarm = 0;
        }
        self.poll(ctx);
    }

    fn on_beat(&mut self, ctx: &mut Ctx, token: u64) {
        let Some(mind) = &mut self.mind else { return };
        let Some(task) = mind.task.as_ref().filter(|t| t.beat_token() == token) else { return };
        if mind.heart.is_idle() {
            let (run, epoch) = (task.run, task.epoch);
            mind.heart.follow(&mind.session);
            mind.heart.ask(ctx, Ask::Do(Command::Heartbeat { run, epoch, lease_ms: ctx.timing.lease_ms }));
        }
        ctx.after(ctx.timing.beat, Event::Beat { worker: self.id, token });
    }

    fn on_told(&mut self, ctx: &mut Ctx, client: u64, seq: u64, told: Told) {
        let Some(mind) = &mut self.mind else { return };
        let is_heart = client == mind.heart.client;
        if !is_heart && client != mind.session.client {
            return;
        }
        let session = if is_heart { &mut mind.heart } else { &mut mind.session };
        let Some((ask, Heard::Done(reply))) = session.on_told(ctx, seq, told) else { return };
        match &*ask {
            Ask::Do(Command::Heartbeat { run, epoch, .. }) => {
                let current = mind.task.as_ref().is_some_and(|t| (t.run, t.epoch) == (*run, *epoch));
                // A finished run has no lease either, and then the worker is about to hear so.
                if current && reply != Reply::Ok && !mind.is_finishing() {
                    self.drop_task(ctx);
                }
            }
            Ask::Do(cmd) => self.on_reply(ctx, cmd, reply),
            Ask::See(_) => {}
        }
    }

    fn on_reply(&mut self, ctx: &mut Ctx, cmd: &Command, reply: Reply) {
        match (reply, cmd) {
            (Reply::Assigned(None), _) => self.rest(ctx),
            (Reply::Assigned(Some(a)), _) => self.take(ctx, *a),
            (Reply::Proceed { attempt, key }, _) => self.act(ctx, attempt, key),
            (Reply::InDoubt { key }, _) => self.settle(ctx, key),
            (Reply::Recorded(Ok(answer)), Command::AwaitSignal { run, epoch, seq, name, .. })
                if name.starts_with("resolve:") =>
            {
                let happened = (answer != NEVER_HAPPENED).then_some(Ok(answer));
                self.tell(ctx, Command::StepResolve { run: *run, epoch: *epoch, seq: *seq, happened });
            }
            (Reply::Recorded(result), _) => self.record(ctx, result),
            (Reply::Ok, Command::StepEnd { result, .. }) => self.record(ctx, result.clone()),
            (Reply::Ok, Command::StepResolve { happened: Some(result), .. }) => self.record(ctx, result.clone()),
            // It never happened and never will, so the way is clear.
            (Reply::Ok, Command::StepResolve { happened: None, .. }) => self.go_on(ctx),
            // Finished, parked, or no longer ours.
            _ => self.drop_task(ctx),
        }
    }

    fn take(&mut self, ctx: &mut Ctx, a: Assignment) {
        let Some(mind) = &mut self.mind else { return };
        self.last = Some(a.run);
        let finished = a.journal.into_iter().filter(|s| matches!(s.state, StepState::Done(_)));
        let task = Task {
            run: a.run,
            epoch: a.epoch,
            agent: a.agent,
            input: a.input,
            journal: finished.collect(),
            step: None,
            early: None,
        };
        ctx.after(ctx.timing.beat, Event::Beat { worker: self.id, token: task.beat_token() });
        mind.task = Some(task);
        self.go_on(ctx);
    }

    /// Asks the agent what comes next and announces it.
    fn go_on(&mut self, ctx: &mut Ctx) {
        let Some(task) = self.mind.as_mut().and_then(|m| m.task.as_mut()) else { return };
        let action = match agent(&task.agent) {
            Some(agent) => agent.next(&task.input, &task.journal),
            None => Action::Finish(Err(format!("there is no agent called {}", task.agent))),
        };
        task.step = Step::of(&action);
        let (run, epoch, seq) = (task.run, task.epoch, task.journal.len() as u32);
        let cmd = match action {
            Action::Step { name, kind, input, .. } => {
                if ctx.mutants.has(Mutant::EffectBeforeIntent) && task.early.is_none() {
                    return self.act(ctx, 1, format!("r{run}/s{seq}"));
                }
                Command::StepBegin { run, epoch, seq, name, kind, input }
            }
            Action::Sleep { ms } => Command::Sleep { run, epoch, seq, ms },
            Action::AwaitSignal { name, timeout_ms } => Command::AwaitSignal { run, epoch, seq, name, timeout_ms },
            Action::SpawnAll { children } => Command::SpawnAll { run, epoch, seq, children },
            Action::Finish(result) => Command::Finish { run, epoch, result },
        };
        self.tell(ctx, cmd);
    }

    /// The step has its final outcome.
    fn record(&mut self, ctx: &mut Ctx, result: Outcome) {
        let Some(task) = self.mind.as_mut().and_then(|m| m.task.as_mut()) else { return };
        task.early = None;
        if let Some(step) = task.step.take() {
            task.journal.push(StepRecord {
                seq: task.journal.len() as u32,
                name: step.name,
                kind: step.kind,
                input: step.input,
                attempts: step.attempt,
                tokens: 0,
                started_at: 0,
                ended_at: None,
                state: StepState::Done(result),
            });
        }
        self.go_on(ctx);
    }

    /// The intent is on record: do it.
    fn act(&mut self, ctx: &mut Ctx, attempt: u32, mut key: String) {
        let Some(task) = self.mind.as_mut().and_then(|m| m.task.as_mut()) else { return };
        let Some(step) = &mut task.step else { return };
        step.attempt = attempt;
        if let Some(answer) = task.early.take() {
            return self.report(ctx, answer);
        }
        if ctx.mutants.has(Mutant::FreshKeyOnRetry) && attempt > 1 {
            key = format!("{key}#{attempt}");
        }
        let call = StepCall {
            run: task.run,
            seq: task.journal.len() as u32,
            epoch: task.epoch,
            attempt,
            key,
            step: step.name.clone(),
            input: step.input.clone(),
        };
        self.call(ctx, Arc::new(Request::Step(call)));
    }

    /// An earlier attempt may have got through. The fence makes sure that it either did or never will.
    fn settle(&mut self, ctx: &mut Ctx, key: String) {
        let Some(task) = self.mind.as_mut().and_then(|m| m.task.as_mut()) else { return };
        task.early = None;
        if ctx.ask_people {
            let (run, epoch, seq) = (task.run, task.epoch, task.journal.len() as u32);
            let name = format!("resolve:{seq}");
            return self.tell(ctx, Command::AwaitSignal { run, epoch, seq, name, timeout_ms: None });
        }
        let request = if ctx.mutants.has(Mutant::ProbeWithoutFence) {
            Request::Probe { key }
        } else {
            Request::Fence { key, epoch: task.epoch }
        };
        self.call(ctx, Arc::new(request));
    }

    fn call(&mut self, ctx: &mut Ctx, request: Arc<Request>) {
        let Some(mind) = &mut self.mind else { return };
        let Some(service) = request.service() else {
            let result = Err("no service offers this step".to_owned());
            return self.report(ctx, Answer::Step { result, retry: false, tokens: 0 });
        };
        let ticket = ctx.next_id();
        mind.call = Some(Call { request: request.clone(), ticket });
        ctx.send(Addr::Worker(self.id), Addr::Service(service), Body::Call { ticket, request });
        self.alarm(ctx, ctx.timing.call_timeout);
    }

    fn on_result(&mut self, ctx: &mut Ctx, ticket: u64, answer: Answer) {
        let Some(mind) = &mut self.mind else { return };
        let Some(call) = mind.call.take_if(|c| c.ticket == ticket) else { return };
        // Whatever comes next, it is not the timeout of this call.
        mind.alarm = 0;
        let Some(task) = &mut mind.task else { return };
        match answer {
            Answer::Down if repeats_call(&call.request, ctx) => {
                mind.call = Some(call);
                self.alarm(ctx, ctx.timing.backoff_ms(1) * 1_000);
            }
            Answer::Happened(happened) => {
                let (run, epoch, seq) = (task.run, task.epoch, task.journal.len() as u32);
                self.tell(ctx, Command::StepResolve { run, epoch, seq, happened });
            }
            answer if ctx.mutants.has(Mutant::EffectBeforeIntent) => {
                task.early = Some(answer);
                self.go_on(ctx);
            }
            answer => self.report(ctx, answer),
        }
    }

    /// Records the outcome of the attempt.
    fn report(&mut self, ctx: &mut Ctx, answer: Answer) {
        let Some(task) = self.mind.as_mut().and_then(|m| m.task.as_mut()) else { return };
        let Some(step) = &task.step else { return };
        let (result, retry, tokens) = match answer {
            Answer::Step { result, retry, tokens } => (result, retry, tokens),
            // Not even looked at, so another attempt is always safe.
            _ => (Err("the service is down".to_owned()), true, 0),
        };
        let again = result.is_err() && retry && step.attempt < step.max_attempts;
        let retry_ms = again.then(|| ctx.timing.backoff_ms(step.attempt));
        let (run, epoch, seq) = (task.run, task.epoch, task.journal.len() as u32);
        self.tell(ctx, Command::StepEnd { run, epoch, seq, result, tokens, retry_ms });
    }

    /// What it would say if asked.
    pub fn doing(&self) -> String {
        if self.paused_until.is_some() {
            return "frozen, and does not know it".into();
        }
        let Some(mind) = &self.mind else { return "gone".into() };
        let Some(task) = &mind.task else { return "looks for work".into() };
        match (&mind.call, &task.step) {
            (Some(call), _) if !matches!(*call.request, Request::Step(_)) => "asks if the mail went out".into(),
            (Some(_), Some(step)) => step.words(),
            (None, Some(step)) if step.kind.is_none() => step.words(),
            (None, Some(_)) => "writes the journal".into(),
            (_, None) => "finishes the run".into(),
        }
    }
}

impl Mind {
    /// The agent is done; only the cluster has to hear it.
    fn is_finishing(&self) -> bool {
        self.task.as_ref().is_some_and(|t| t.step.is_none())
    }
}

impl Task {
    /// Heartbeats belong to one lease and stop with it.
    fn beat_token(&self) -> u64 {
        (self.run << 32) | self.epoch
    }
}

impl Step {
    fn of(action: &Action) -> Option<Step> {
        let (name, kind, input, max_attempts) = match action {
            Action::Step { name, kind, input, max_attempts } => {
                (name.clone(), Some(*kind), input.clone(), *max_attempts)
            }
            Action::Sleep { .. } => ("sleep".into(), None, String::new(), 1),
            Action::AwaitSignal { name, .. } => (format!("signal:{name}"), None, String::new(), 1),
            Action::SpawnAll { .. } => ("spawn".into(), None, String::new(), 1),
            Action::Finish(_) => return None,
        };
        Some(Step { name, kind, input, max_attempts, attempt: 1 })
    }

    /// What it means, in a few words.
    fn words(&self) -> String {
        let words = match self.name.as_str() {
            "model:plan" => "asks the model for a plan",
            "model:decide" => "asks the model to decide",
            "model:split" => "asks the model for angles",
            "model:read" => "reads the sources",
            "model:check" => "checks the claims",
            "model:summarize" => "writes the summary",
            "shop:lookup" => "looks up the order",
            "web:search" => "searches the web",
            "bank:transfer" => "sends the money",
            "bank:hold:flight" => "holds the flight",
            "bank:hold:hotel" => "holds the hotel",
            "bank:pay" => "pays",
            "bank:release:flight" => "gives the flight back",
            "bank:release:hotel" => "gives the hotel back",
            "mail:receipt" => "sends the receipt",
            "mail:decline" => "sends the letter",
            "sleep" => "takes a break",
            "spawn" => "calls in three readers",
            "signal:approve" => "asks for approval",
            other => other,
        };
        words.into()
    }
}

/// Questions to a service may be asked any number of times.
fn repeats_call(request: &Request, ctx: &Ctx) -> bool {
    !matches!(request, Request::Step(_)) || ctx.mutants.has(Mutant::EffectBeforeIntent)
}
