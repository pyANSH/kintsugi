//! What the log says about each run, against what the engine made of it.
//!
//! The model of a run is small: who was promised it and until when, how many steps were begun, what was reported about
//! them, which signals were sent and not delivered yet. It goes forward with the commands in the log and with what was
//! answered to them. It does not know how the engine works. It only knows what somebody asked for and was granted, and
//! the state of the run has to show that and nothing else.
use super::{Checker, Finished};
use crate::op::Micros;
use crate::services::Outcome;
use crate::story::is_open;
use kintsugi_core::engine::{
    Assignment, Command, Engine, Envelope, Epoch, Millis, Reply, Run, RunId, RunStatus, StepKind, StepRecord,
    StepState, WorkerId,
};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::Arc;

/// A run as the log made it.
#[derive(Clone, Debug, Default)]
pub(super) struct Book {
    epoch: Epoch,
    worker: WorkerId,
    /// The worker was promised it until then. 0: nobody has it.
    until: Millis,
    /// Signals that were sent and not delivered yet, by name and oldest first.
    mail: BTreeMap<String, Vec<String>>,
    budget: u64,
    tokens: u64,
    /// Steps in the journal, finished or not.
    begun: usize,
    /// Attempts at the step that is open.
    attempts: u32,
    pub finished: Vec<Arc<Finished>>,
    wait: Wait,
    /// How it ended.
    end: Option<RunStatus>,
}

/// What the run was parked for last.
#[derive(Clone, Debug, Default)]
struct Wait {
    seq: u32,
    /// `None`: until something happens.
    due: Option<Millis>,
    /// Sub-agents, in the order in which they were asked for.
    children: Vec<RunId>,
}

impl Checker {
    /// The first replica has applied `env` and is in state `engine` now.
    pub fn applied(&mut self, now: Micros, env: &Envelope, reply: &Reply, engine: &Engine) {
        let cmd = &env.cmd;
        let repeated = self.is_repeated(env);
        if let (Command::Submit { key, .. }, Reply::Submitted { run, .. }) = (cmd, reply) {
            let known = *self.keys.entry(key.clone()).or_insert(*run);
            self.require(known == *run, now, "submit_once", || {
                format!("`{key}` was submitted once and runs twice, as run {known} and as run {run}")
            });
            self.progress = now;
        }
        if !repeated {
            self.follow(now, cmd, reply, engine);
        }
        let (clock, due) = (engine.clock(), engine.next_deadline());
        self.answers(now, env, reply);
        if repeated {
            self.still_allowed(now, cmd, reply, clock);
        }
        self.require(due.is_none_or(|at| at >= clock), now, "timers_fire", || {
            format!("it is {clock}, and what was due at {} has not happened", due.unwrap_or(0))
        });
        while let Some((at, id)) = self.due.first().copied().filter(|(at, _)| *at < clock) {
            self.due.remove(&(at, id));
            if let Some(run) = engine.run(id) {
                self.look(now, run, engine, cmd, reply);
                let late = run.status == RunStatus::Waiting && self.runs[&id].wait.due == Some(at);
                self.require(!late, now, "timers_fire", || {
                    format!("run {id} waits although its time was up at {at}, and it is {clock}")
                });
            }
        }
        let Some(run) = super::subject(cmd, reply).and_then(|id| engine.run(id)) else { return };
        self.look(now, run, engine, cmd, reply);
        if !repeated {
            self.took_effect(now, run, cmd, reply);
        }
        // The last of its children wakes it.
        if let Some(parent) = run.parent.filter(|_| !is_open(run)).and_then(|id| engine.run(id)) {
            self.look(now, parent, engine, cmd, reply);
        }
    }

    /// Everything once more, for what no command was about. `index` is the last entry that `engine` has seen.
    pub fn sweep(&mut self, now: Micros, index: u64, engine: &Engine) {
        if index == self.newest {
            for run in engine.runs() {
                self.look(now, run, engine, &Command::Tick, &Reply::Ok);
            }
        }
    }

    /// The answer to a repeated request does not let a worker go on that has lost the run since.
    fn still_allowed(&mut self, now: Micros, cmd: &Command, reply: &Reply, clock: Millis) {
        let permission = match (cmd, reply) {
            (_, Reply::Assigned(Some(a))) => Some((a.run, a.epoch)),
            (Command::StepBegin { .. }, Reply::Proceed { .. } | Reply::InDoubt { .. })
            | (Command::Heartbeat { .. }, Reply::Ok) => lease(cmd),
            _ => None,
        };
        let Some((id, epoch)) = permission else { return };
        let has_it = |book: &Book| book.epoch == epoch && clock < book.until && book.end.is_none();
        self.require(self.runs.get(&id).is_some_and(has_it), now, "go_ahead", || {
            format!("run {id}: a repeated request told a worker to go on that no longer has the run")
        });
    }

    fn told_truly(&mut self, now: Micros, wrong: Option<String>) {
        self.require(wrong.is_none(), now, "recorded_as_told", || wrong.unwrap_or_default());
    }

    /// Brings the model forward by one command that was applied for the first time.
    fn follow(&mut self, now: Micros, cmd: &Command, reply: &Reply, engine: &Engine) {
        let clock = engine.clock();
        let refused = matches!(reply, Reply::Fenced { .. } | Reply::NotFound | Reply::StaleSeq);
        if let Some((id, epoch)) = lease(cmd) {
            let book = self.runs.entry(id).or_default();
            let (worker, holds) = (book.worker, epoch == book.epoch && clock < book.until);
            if !refused {
                self.require(holds, now, "go_ahead", || {
                    let step = step_of(cmd).map_or(String::new(), |seq| format!(", step {}", seq + 1));
                    format!("run {id}{step}: a worker may go on that no longer has the run")
                });
            } else if holds && matches!(reply, Reply::Fenced { .. }) {
                // A cancel ends a lease too.
                self.require(!engine.run(id).is_some_and(is_open), now, "lease_exclusive", || {
                    format!("run {id} was taken from worker {worker} before its lease was over")
                });
            }
        }
        if refused {
            return;
        }
        if let (Command::Poll { worker, .. } | Command::Claim { worker, .. }, Reply::Assigned(given)) = (cmd, reply) {
            // Whoever asks for work gives back what it had, unless somebody else has that by now.
            let held = self.held.remove(worker).and_then(|run| self.runs.get_mut(&run));
            if let Some(book) = held.filter(|book| book.worker == *worker) {
                book.until = 0;
            }
            if let Some(a) = given {
                self.handed_out(now, cmd, a, engine);
            }
            return;
        }
        let Some(id) = super::subject(cmd, reply) else { return };
        let book = self.runs.entry(id).or_default();
        let mut wait = None;
        match cmd {
            Command::Submit { token_budget, .. } if !matches!(reply, Reply::Submitted { existing: true, .. }) => {
                book.budget = *token_budget;
            }
            Command::Heartbeat { lease_ms, .. } => book.until = book.until.max(clock.saturating_add(*lease_ms)),
            Command::StepBegin { seq, name, .. } if matches!(reply, Reply::Proceed { .. }) => {
                let again = book.begun > *seq as usize;
                (book.begun, book.attempts) = (*seq as usize + 1, if again { book.attempts + 1 } else { 1 });
                let broke = name.starts_with("model:") && book.tokens >= book.budget;
                self.require(!broke, now, "budget_kept", || {
                    format!("run {id}, step {}: the model may be asked, but the budget is used up", seq + 1)
                });
            }
            Command::StepEnd { seq, tokens, retry_ms, .. } if matches!(reply, Reply::Ok | Reply::Parked) => {
                book.tokens = book.tokens.saturating_add(*tokens);
                wait = retry_ms.map(|ms| (*seq, Some(clock.saturating_add(ms))));
            }
            Command::Sleep { seq, ms, .. } => wait = Some((*seq, Some(clock.saturating_add(*ms)))),
            Command::AwaitSignal { seq, name, .. } if settles(name) => wait = Some((*seq, None)),
            Command::AwaitSignal { seq, timeout_ms, .. } => {
                wait = Some((*seq, timeout_ms.map(|ms| clock.saturating_add(ms))));
            }
            Command::StepResolve { seq, .. } if *reply == Reply::Ok => {
                book.mail.remove(&answer_about(*seq, book.attempts));
            }
            Command::SpawnAll { seq, .. } => wait = Some((*seq, None)),
            Command::Signal { name, payload, .. } => {
                if name == "budget" {
                    book.budget = book.budget.saturating_add(payload.trim().parse().unwrap_or(0));
                }
                book.mail.entry(kept_as(name)).or_default().push(payload.clone());
            }
            _ => {}
        }
        let book = self.runs.entry(id).or_default();
        if let Some((seq, due)) = wait {
            book.begun = book.begun.max(seq as usize + 1);
            book.wait = Wait { seq, due, children: vec![] };
            self.due.extend(due.map(|at| (at, id)));
        }
        if *reply == Reply::Parked {
            book.until = 0;
        }
        if let (Command::SpawnAll { seq, children, .. }, Reply::Parked) = (cmd, reply) {
            self.started(now, id, *seq, children, engine);
        }
    }

    fn handed_out(&mut self, now: Micros, cmd: &Command, a: &Assignment, engine: &Engine) {
        let (worker, agents, lease_ms) = match cmd {
            Command::Poll { worker, agents, lease_ms } => (*worker, &agents[..], *lease_ms),
            Command::Claim { worker, lease_ms, .. } => (*worker, &[][..], *lease_ms),
            _ => return,
        };
        let (id, epoch, clock) = (a.run, a.epoch, engine.clock());
        let book = self.runs.entry(id).or_default();
        let (last, holder, until, wait) = (book.epoch, book.worker, book.until, &book.wait);
        let over = wait.due.is_none_or(|due| due <= clock);
        let early = (!over && book.finished.len() <= wait.seq as usize).then_some(wait.seq);
        (book.epoch, book.worker, book.until) = (epoch, worker, clock.saturating_add(lease_ms));
        self.held.insert(worker, id);
        self.require(epoch > last, now, "epoch_monotonic", || {
            format!("run {id} was handed out with epoch {epoch} after epoch {last}")
        });
        self.require(clock >= until, now, "lease_exclusive", || {
            format!("run {id} was given to worker {worker} before the lease of worker {holder} was over")
        });
        self.require(agents.is_empty() || agents.contains(&a.agent), now, "right_agent", || {
            format!("run {id} is for `{}`, and worker {worker} got it, who cannot run that", a.agent)
        });
        let Some(run) = engine.run(id) else { return };
        // A signal ends a wait early, and a step that failed is tried again only after its pause.
        let early = early.filter(|seq| !matches!(run.journal.get(*seq as usize), Some(s) if is_done(s)));
        self.require(early.is_none(), now, "sleep_lasts", || {
            format!("run {id}, step {}: the wait was over too early", early.unwrap_or(0) + 1)
        });
        let same = (&a.agent, &a.input, &a.journal) == (&run.agent, &run.input, &run.journal);
        self.told_truly(
            now,
            (!same).then(|| format!("run {id}: worker {worker} got another job or journal than the run has")),
        );
    }

    /// The sub-agents of this step are those that were asked for.
    fn started(&mut self, now: Micros, id: RunId, seq: u32, asked: &[(String, String, u64)], engine: &Engine) {
        let step = engine.run(id).and_then(|run| run.journal.get(seq as usize));
        let children = match step.map(|step| &step.state) {
            Some(StepState::AwaitingChildren { runs }) => runs.clone(),
            _ => vec![],
        };
        let is_asked = |(child, (agent, input, _)): (&RunId, &(String, String, u64))| {
            engine.run(*child).is_some_and(|r| (r.parent, &r.agent, &r.input) == (Some(id), agent, input))
        };
        let right = children.len() == asked.len() && children.iter().zip(asked).all(is_asked);
        for (child, (_, _, budget)) in children.iter().zip(asked) {
            self.runs.entry(*child).or_default().budget = *budget;
        }
        self.runs.entry(id).or_default().wait.children = children;
        self.told_truly(
            now,
            (!right).then(|| format!("run {id}, step {}: its sub-agents are not those that it asked for", seq + 1)),
        );
    }

    /// Whatever was granted shows in the run.
    fn took_effect(&mut self, now: Micros, run: &Run, cmd: &Command, reply: &Reply) {
        let id = run.id;
        let book = &self.runs[&id];
        let step = step_of(cmd).and_then(|seq| Some((seq, run.journal.get(seq as usize)?)));
        let wrong = match (cmd, reply, step) {
            (Command::Submit { key, agent, input, .. }, Reply::Submitted { existing, .. }, _) => {
                let right = run.key == *key && (*existing || (&run.agent, &run.input) == (agent, input));
                (!right).then(|| format!("`{key}` was answered with run {id}, which is another job"))
            }
            (_, Reply::Diverged(why), _) => Some(format!("run {id}: the agent does not know its own journal: {why}")),
            (Command::Finish { .. } | Command::Cancel { .. }, Reply::Ok, _) => {
                is_open(run).then(|| format!("run {id} was closed, but is still open"))
            }
            (Command::StepBegin { name, kind, input, .. }, Reply::Proceed { attempt, .. }, Some((seq, step))) => {
                let same = (&step.name, step.kind, &step.input) == (name, Some(*kind), input);
                let right = same && *attempt == book.attempts;
                (!right).then(|| {
                    format!(
                        "run {id}, step {}: the journal does not show attempt {} at `{name}`",
                        seq + 1,
                        book.attempts
                    )
                })
            }
            (
                Command::StepEnd { .. } | Command::StepResolve { happened: Some(_), .. },
                Reply::Ok,
                Some((seq, step)),
            ) => (!is_done(step))
                .then(|| format!("run {id}, step {}: its end was reported, but it is not in the journal", seq + 1)),
            (Command::AwaitSignal { seq, name, .. }, Reply::Recorded(told), _) if settles(name) => {
                let sent = book.mail.get(&answer_about(*seq, book.attempts)).and_then(|mail| mail.first());
                (told.as_ref().ok() != sent)
                    .then(|| format!("run {id}, step {}: a worker was told an answer that nobody gave", seq + 1))
            }
            (_, Reply::Recorded(told), Some((seq, step))) => (step.state != StepState::Done(told.clone()))
                .then(|| format!("run {id}, step {}: a worker was told another result than the journal has", seq + 1)),
            _ => None,
        };
        let rule = if matches!(cmd, Command::Submit { .. }) { "submit_once" } else { "recorded_as_told" };
        self.require(wrong.is_none(), now, rule, || wrong.unwrap_or_default());
    }

    /// The run as it is now, against the model. `cmd` was the last command. Only it, or time, can have changed it.
    fn look(&mut self, now: Micros, run: &Run, engine: &Engine, cmd: &Command, reply: &Reply) {
        let id = run.id;
        let has_open_child = || engine.runs().any(|r| r.parent == Some(id) && is_open(r));
        let book = self.runs.entry(id).or_default();
        let mut wrong = None;
        let mut orphans = false;
        let mut reopened = false;
        match &book.end {
            Some(end) => reopened = run.status != *end,
            None if is_open(run) => {}
            None => {
                orphans = has_open_child();
                if !ended_as_told(run, engine, cmd, reply) {
                    wrong = Some(format!("run {id} is over, but its end is not the one that was reported"));
                }
                book.end = Some(run.status.clone());
                self.progress = now;
            }
        }
        let finished = |k: usize| run.journal.get(k).and_then(|step| Some((step, result_of(step)?)));
        let known = book.finished.len();
        let changed = book.finished.iter().enumerate().position(|(k, old)| {
            finished(k)
                .is_none_or(|(step, result)| (&step.name, &step.input, result) != (&old.name, &old.input, &old.result))
        });
        let mut news = Vec::new();
        let mut early = None;
        for (step, result) in (known..).map_while(finished) {
            let seq = step.seq;
            let over = book.wait.seq == seq && book.wait.due.is_some_and(|due| Some(due) <= step.ended_at);
            let timed = step.name == "sleep" || step.name.starts_with("signal:") && result.is_err();
            if timed && !over {
                early = Some(seq);
            }
            orphans |= step.name == "spawn" && has_open_child();
            if !is_as_told(book, id, step, result, engine, cmd) {
                wrong = Some(format!("run {id}, step {}: the journal has a result that nobody reported", seq + 1));
            }
            let (name, input, result) = (step.name.clone(), step.input.clone(), result.clone());
            if matches!(step.kind, Some(StepKind::Keyed | StepKind::AtMostOnce)) {
                news.push((seq, result.clone()));
            }
            book.finished.push(Arc::new(Finished { name, input, result }));
            self.progress = now;
        }
        if wrong.is_none() && run.journal.len() != book.begun {
            wrong = Some(format!("run {id} has {} steps, but {} were begun", run.journal.len(), book.begun));
        }
        let count = |mail: &BTreeMap<String, Vec<String>>| mail.values().map(Vec::len).sum::<usize>();
        let (same, signals, sent) = (run.mailbox == book.mail, count(&run.mailbox), count(&book.mail));
        let last = run.journal.last().map(|step| &step.state);
        let is_deaf = matches!(last, Some(StepState::AwaitingSignal { name, .. }) if book.mail.contains_key(name));
        let (budget, tokens) = (book.budget, book.tokens);
        self.require(changed.is_none(), now, "journal_immutable", || {
            format!("run {id}: the finished step {} was rewritten", changed.unwrap_or(0) + 1)
        });
        self.require(!reopened, now, "journal_immutable", || format!("run {id} was over, and has another end now"));
        self.require(early.is_none(), now, "sleep_lasts", || {
            format!("run {id}, step {}: the wait was over too early", early.unwrap_or(0) + 1)
        });
        self.require(!orphans, now, "no_orphans", || format!("run {id} went on or ended without its sub-agents"));
        self.told_truly(now, wrong);
        self.require(same, now, "request_once", || {
            format!("run {id} keeps {signals} signals, not the {sent} that were sent and not delivered yet")
        });
        self.require(!is_deaf, now, "request_once", || format!("run {id} waits for a signal that was sent already"));
        let paused = run.status == RunStatus::Paused;
        self.require(run.tokens_used == tokens && !(paused && tokens < budget), now, "budget_kept", || {
            if run.tokens_used == tokens {
                format!("run {id} is paused, although it has used only {tokens} of its {budget} tokens")
            } else {
                format!("run {id} shows {} used tokens, but {tokens} were reported", run.tokens_used)
            }
        });
        for (seq, result) in news {
            self.agree(now, id, seq, &result);
        }
    }
}

/// The command or the parent that ended this run wanted it to end like this.
fn ended_as_told(run: &Run, engine: &Engine, cmd: &Command, reply: &Reply) -> bool {
    match (&run.status, cmd, reply) {
        (RunStatus::Done(end), Command::Finish { run: id, result, .. }, Reply::Ok) if *id == run.id => end == result,
        (RunStatus::Done(end), _, Reply::Diverged(why)) => end.as_ref().err() == Some(why),
        (RunStatus::Cancelled(end), Command::Cancel { run: id, reason }, Reply::Ok) if *id == run.id => end == reason,
        // Together with the run above it.
        (RunStatus::Cancelled(_), ..) => {
            run.parent.is_some_and(|id| engine.run(id).is_none_or(|parent| parent.status == run.status))
        }
        _ => false,
    }
}

/// A finished step holds what was reported about it, a signal that was sent and not delivered before, or what became
/// of its sub-agents. Takes the signal out of the mail.
fn is_as_told(book: &mut Book, id: RunId, step: &StepRecord, result: &Outcome, engine: &Engine, cmd: &Command) -> bool {
    if step.kind.is_some() {
        return match cmd {
            Command::StepEnd { run, seq, result: told, .. }
            | Command::StepResolve { run, seq, happened: Some(told), .. } => {
                (*run, *seq, told) == (id, step.seq, result)
            }
            _ => false,
        };
    }
    if let Some(name) = step.name.strip_prefix("signal:") {
        let Ok(payload) = result else { return result.as_ref().is_err_and(|e| e == "timeout") };
        let Some(waiting) = book.mail.get_mut(name) else { return false };
        let next = waiting.remove(0);
        if waiting.is_empty() {
            book.mail.remove(name);
        }
        return next == *payload;
    }
    if step.name == "spawn" {
        let ends: Vec<Value> = book.wait.children.iter().map(|child| end_of(engine.run(*child))).collect();
        return result
            .as_ref()
            .is_ok_and(|text| serde_json::from_str::<Vec<Value>>(text).is_ok_and(|told| told == ends));
    }
    *result == Ok(String::new())
}

/// What a parent hears of a sub-agent.
fn end_of(child: Option<&Run>) -> Value {
    match child.map(|run| &run.status) {
        Some(RunStatus::Done(Ok(text))) => json!({ "ok": text }),
        Some(RunStatus::Done(Err(why))) => json!({ "err": why }),
        Some(RunStatus::Cancelled(why)) => json!({ "err": format!("cancelled: {why}") }),
        _ => Value::Null,
    }
}

fn result_of(step: &StepRecord) -> Option<&Outcome> {
    match &step.state {
        StepState::Done(result) => Some(result),
        _ => None,
    }
}

fn is_done(step: &StepRecord) -> bool {
    result_of(step).is_some()
}

/// The run and the epoch of a command that counts only from the worker who has the run.
fn lease(cmd: &Command) -> Option<(RunId, Epoch)> {
    match cmd {
        Command::Heartbeat { run, epoch, .. }
        | Command::StepBegin { run, epoch, .. }
        | Command::StepEnd { run, epoch, .. }
        | Command::StepResolve { run, epoch, .. }
        | Command::Sleep { run, epoch, .. }
        | Command::AwaitSignal { run, epoch, .. }
        | Command::SpawnAll { run, epoch, .. }
        | Command::Finish { run, epoch, .. } => Some((*run, *epoch)),
        _ => None,
    }
}

/// Such a signal is an answer about a step in doubt. The run has no use for it once the step is settled.
fn settles(signal: &str) -> bool {
    signal.starts_with("resolve:")
}

fn answer_about(seq: u32, attempt: u32) -> String {
    format!("resolve:{seq}:{attempt}")
}

/// The name under which a run keeps a signal. An answer that does not say which attempt it is about means the first.
fn kept_as(signal: &str) -> String {
    let short = signal.strip_prefix("resolve:").is_some_and(|seq| seq.parse::<u32>().is_ok());
    if short {
        format!("{signal}:1")
    } else {
        signal.to_owned()
    }
}

fn step_of(cmd: &Command) -> Option<u32> {
    match cmd {
        Command::StepBegin { seq, .. }
        | Command::StepEnd { seq, .. }
        | Command::StepResolve { seq, .. }
        | Command::Sleep { seq, .. }
        | Command::AwaitSignal { seq, .. }
        | Command::SpawnAll { seq, .. } => Some(*seq),
        _ => None,
    }
}

/// Each rule fails when the engine does something else than the log says. Here the log lies instead of the engine.
#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone)]
    struct Game {
        engine: Engine,
        checker: Checker,
        seq: u64,
        time: Millis,
    }

    impl Game {
        /// Run 1 is an agent `a`, and worker 1 has it for 100 ms.
        fn new() -> Game {
            let mut game = Game { engine: Engine::default(), checker: Checker::new(1), seq: 0, time: 0 };
            game.tell(submit("a", "job"));
            game.tell(poll(1));
            game
        }

        /// The engine does `done`, and the log says `said`.
        fn lie(&mut self, done: Command, said: Command) -> Reply {
            self.seq += 1;
            self.time += 1;
            let mut env = Envelope { client: 1, seq: self.seq, now: self.time, cmd: done };
            let reply = self.engine.apply(&env);
            env.cmd = said;
            self.checker.applied(0, &env, &reply, &self.engine);
            reply
        }

        fn tell(&mut self, cmd: Command) -> Reply {
            self.lie(cmd.clone(), cmd)
        }

        fn later(&mut self, ms: Millis) {
            self.time += ms;
            self.tell(Command::Tick);
        }

        fn broken(&self) -> Vec<&str> {
            self.checker.violations.iter().map(|v| v.rule.as_str()).collect()
        }

        fn first_broken(&self) -> Option<&str> {
            self.broken().first().copied()
        }
    }

    fn submit(agent: &str, key: &str) -> Command {
        Command::Submit { key: key.into(), agent: agent.into(), input: "i".into(), token_budget: 100 }
    }

    fn poll(worker: WorkerId) -> Command {
        Command::Poll { worker, agents: vec![], lease_ms: 100 }
    }

    fn begin(run: RunId, seq: u32) -> Command {
        let (name, input) = ("model:think".into(), "i".into());
        Command::StepBegin { run, epoch: 1, seq, name, kind: StepKind::Idempotent, input }
    }

    fn end(result: Outcome, tokens: u64) -> Command {
        Command::StepEnd { run: 1, epoch: 1, seq: 0, result, tokens, retry_ms: None }
    }

    fn finish(run: RunId, result: Outcome) -> Command {
        Command::Finish { run, epoch: 1, result }
    }

    fn wait(timeout_ms: Millis) -> Command {
        Command::AwaitSignal { run: 1, epoch: 1, seq: 0, name: "approve".into(), timeout_ms: Some(timeout_ms) }
    }

    fn signal(name: &str, payload: &str) -> Command {
        Command::Signal { run: 1, name: name.into(), payload: payload.into() }
    }

    fn spawn(agents: [&str; 2]) -> Command {
        let children = agents.map(|agent| (agent.into(), "i".into(), 100)).to_vec();
        Command::SpawnAll { run: 1, epoch: 1, seq: 0, children }
    }

    fn ok(text: &str) -> Outcome {
        Ok(text.into())
    }

    /// Plays `before`, then the lie. `done` in its place has to be fine.
    fn broken_by(before: &[Command], done: Command, said: Command) -> Option<String> {
        let mut game = Game::new();
        before.iter().for_each(|cmd| drop(game.tell(cmd.clone())));
        let mut honest = game.clone();
        honest.tell(done.clone());
        honest.later(1);
        assert_eq!(honest.checker.violations, []);
        game.lie(done, said);
        game.first_broken().map(str::to_owned)
    }

    #[test]
    fn a_run_holds_what_was_reported_and_nothing_else() {
        let told = Some("recorded_as_told".to_owned());
        let begun = [begin(1, 0)];
        assert_eq!(broken_by(&begun, end(ok("half"), 0), end(ok("half an answer"), 0)), told);
        assert_eq!(broken_by(&begun, end(Err("no".into()), 0), end(ok("no"), 0)), told);
        assert_eq!(broken_by(&[], finish(1, ok("")), finish(1, ok("the result"))), told);
        assert_eq!(broken_by(&[], begin(1, 0), Command::Heartbeat { run: 1, epoch: 1, lease_ms: 100 }), told);
        assert_eq!(broken_by(&[], submit("a", "b"), submit("b", "b")), Some("submit_once".into()));
        assert_eq!(broken_by(&begun, end(ok(""), 5), end(ok(""), 50)), Some("budget_kept".into()));
    }

    #[test]
    fn a_wait_ends_with_the_signal_it_was_for() {
        let told = Some("recorded_as_told".to_owned());
        for before in [vec![wait(1_000)], vec![wait(1_000), signal("comment", "yes")]] {
            assert_eq!(broken_by(&before, signal("approve", "yes"), signal("comment", "yes")), told);
            assert_eq!(broken_by(&before, signal("approve", "yes"), signal("approve", "no")), told);
        }
        // One that came before the wait.
        let early = |payload| signal("approve", payload);
        assert_eq!(broken_by(&[early("no"), early("yes")], wait(1_000), wait(1_000)), None);
        assert_eq!(broken_by(&[], early("yes"), early("no")), Some("request_once".into()));
        // One that was acknowledged and is gone.
        assert_eq!(
            broken_by(&[], Command::Heartbeat { run: 1, epoch: 1, lease_ms: 9 }, early("no")).as_deref(),
            Some("request_once")
        );
    }

    #[test]
    fn nobody_waits_for_a_signal_that_is_there() {
        let mut game = Game::new();
        game.lie(signal("comment", "yes"), signal("approve", "yes"));
        assert_eq!(game.checker.violations.len(), 1);
        game.tell(wait(20));
        assert_eq!(game.checker.violations.last().unwrap().text, "run 1 waits for a signal that was sent already");

        // One that comes when the time is just up is too late, and stays for the next wait.
        let mut late = Game::new();
        late.tell(wait(20));
        late.time += 50;
        late.tell(signal("approve", "yes"));
        assert_eq!(late.checker.violations, []);
        assert_eq!(late.checker.runs[&1].finished.len(), 1);
    }

    #[test]
    fn a_worker_hears_what_was_answered_about_its_step_in_doubt() {
        let once = |epoch| {
            let (name, input) = ("mail:send".into(), "i".into());
            Command::StepBegin { run: 1, epoch, seq: 0, name, kind: StepKind::AtMostOnce, input }
        };
        let ask = Command::AwaitSignal { run: 1, epoch: 2, seq: 0, name: "resolve:0".into(), timeout_ms: None };
        let resolve = Command::StepResolve { run: 1, epoch: 2, seq: 0, happened: None };
        for name in ["resolve:0", "resolve:0:1"] {
            let mut game = Game::new();
            [once(1), poll(1), once(2)].into_iter().for_each(|cmd| drop(game.tell(cmd)));
            let mut other = game.clone();
            game.tell(signal(name, "no"));
            game.tell(signal("resolve:0:2", "about an attempt that never was"));
            assert_eq!(game.tell(ask.clone()), Reply::Recorded(ok("no")));
            // The run has no use for the answer any more.
            game.tell(resolve.clone());
            assert_eq!(game.checker.violations, []);

            other.lie(signal(name, "sent"), signal(name, "no"));
            assert_eq!(other.broken(), ["request_once"]);
            other.tell(ask.clone());
            assert!(other.broken().contains(&"recorded_as_told"));
        }
    }

    /// The engine forgot the client. The log has the request twice all the same.
    #[test]
    fn a_repeated_request_does_nothing_twice() {
        for cmd in [signal("s", "p"), begin(1, 0)] {
            let mut game = Game::new();
            game.tell(cmd.clone());
            let env = Envelope { client: 1, seq: game.seq, now: game.time, cmd };
            let mut honest = game.clone();
            let reply = honest.engine.apply(&env);
            honest.checker.applied(0, &env, &reply, &honest.engine);
            assert_eq!(honest.checker.violations, []);

            let reply = game.engine.apply(&Envelope { client: 2, seq: 1, ..env.clone() });
            game.checker.applied(0, &env, &reply, &game.engine);
            assert_eq!(game.first_broken(), Some("request_once"));
        }
    }

    #[test]
    fn a_repeated_permission_ends_with_the_lease() {
        let beat = Command::Heartbeat { run: 1, epoch: 1, lease_ms: 100 };
        for cmd in [poll(1), begin(1, 0), beat] {
            let mut game = Game::new();
            game.tell(submit("a", "another job"));
            let reply = game.tell(cmd.clone());
            for (ms, broken) in [(10, None), (200, Some("go_ahead"))] {
                let env = Envelope { client: 1, seq: game.seq, now: game.time + ms, cmd: cmd.clone() };
                game.engine.apply(&Envelope { client: 0, seq: 0, cmd: Command::Tick, ..env });
                game.checker.applied(0, &env, &reply, &game.engine);
                assert_eq!(game.first_broken(), broken, "{cmd:?}");
            }
        }
    }

    #[test]
    fn a_wait_lasts_as_long_as_was_asked_for() {
        let sleep = |ms| Command::Sleep { run: 1, epoch: 1, seq: 0, ms };
        let busy = || Err("busy".into());
        let retry = |ms| Command::StepEnd { run: 1, epoch: 1, seq: 0, result: busy(), tokens: 0, retry_ms: Some(ms) };
        let waits = |ms| [(vec![], sleep(ms)), (vec![], wait(ms)), (vec![begin(1, 0)], retry(ms))];
        for (ms, rule) in [(200, None), (20, Some("sleep_lasts")), (2_000, Some("timers_fire"))] {
            for ((before, done), (_, said)) in waits(ms).into_iter().zip(waits(200)) {
                let mut game = Game::new();
                before.into_iter().for_each(|cmd| drop(game.tell(cmd)));
                game.lie(done.clone(), said);
                game.later(50);
                game.tell(poll(2));
                game.later(200);
                assert_eq!(game.first_broken(), rule, "{done:?}");
            }
        }
        // It ends too early, and the first look at it is after the time that was asked for.
        for (done, said) in [(sleep(20), sleep(40)), (wait(20), wait(40))] {
            let mut game = Game::new();
            game.lie(done, said);
            game.later(25);
            game.later(25);
            assert_eq!(game.broken(), ["sleep_lasts"]);
        }
    }

    #[test]
    fn a_parent_hears_what_became_of_its_children_in_their_order() {
        let mut game = Game::new();
        assert_eq!(broken_by(&[], spawn(["a", "b"]), spawn(["b", "a"])), Some("recorded_as_told".into()));
        game.tell(spawn(["a", "b"]));
        game.tell(poll(1));
        game.tell(poll(2));
        game.tell(finish(3, ok("second")));
        let mut mixed_up = game.clone();
        mixed_up.checker.runs.get_mut(&1).unwrap().wait.children.reverse();
        let last = finish(2, Err("first".into()));
        for (mut game, broken) in [(game, vec![]), (mixed_up, vec!["recorded_as_told"])] {
            game.tell(last.clone());
            assert_eq!(game.broken(), broken);
            assert_eq!(game.checker.runs[&1].finished.len(), 1);
        }
        assert_eq!(end_of(None), Value::Null);
    }

    #[test]
    fn a_lease_lasts_as_long_as_was_promised() {
        let beat = |epoch| Command::Heartbeat { run: 1, epoch, lease_ms: 100 };
        for (done, broken) in [(beat(1), None), (Command::Tick, Some("lease_exclusive"))] {
            let mut game = Game::new();
            game.later(60);
            game.lie(done.clone(), beat(1));
            game.later(60);
            // Somebody else gets it, or the worker that has it is turned away.
            let mut other = game.clone();
            other.tell(poll(2));
            assert_eq!(other.first_broken(), broken, "{done:?}");
            game.tell(begin(1, 0));
            assert_eq!(game.first_broken(), broken, "{done:?}");
        }
    }

    /// A worker that woke up asks for the run it had, and another one has that by now.
    #[test]
    fn a_worker_that_lost_its_run_cannot_give_it_back_for_another() {
        let mut game = Game::new();
        game.later(200);
        game.tell(poll(2));
        let claim = |worker| Command::Claim { run: 1, worker, epoch: None, lease_ms: 100 };
        let mut honest = game.clone();
        assert!(matches!(honest.tell(claim(1)), Reply::Fenced { .. }));
        honest.tell(claim(2));
        assert_eq!(honest.checker.violations, []);
        game.lie(claim(2), claim(1));
        assert_eq!(game.broken(), ["lease_exclusive"]);
    }

    #[test]
    fn an_old_epoch_changes_nothing() {
        let sleep = |epoch| Command::Sleep { run: 1, epoch, seq: 0, ms: 5 };
        let result = || ok("");
        let commands: [fn(Epoch) -> Command; 4] = [
            |epoch| Command::Finish { run: 1, epoch, result: Ok(String::new()) },
            |epoch| Command::Heartbeat { run: 1, epoch, lease_ms: 100 },
            |epoch| Command::SpawnAll { run: 1, epoch, seq: 0, children: vec![] },
            |epoch| Command::AwaitSignal { run: 1, epoch, seq: 0, name: "s".into(), timeout_ms: None },
        ];
        for cmd in commands.into_iter().map(|cmd| (cmd(2), cmd(1))).chain([(sleep(2), sleep(1))]) {
            let mut game = Game::new();
            game.later(200);
            game.tell(poll(2));
            game.lie(cmd.0, cmd.1.clone());
            assert_eq!(game.first_broken(), Some("go_ahead"), "{:?}", cmd.1);
        }
        assert_eq!(broken_by(&[begin(1, 0)], end(result(), 0), end(result(), 0)), None);
    }

    #[test]
    fn a_worker_gets_only_what_it_can_run() {
        let ask = |agent: &str| Command::Poll { worker: 2, agents: vec![agent.into()], lease_ms: 100 };
        assert_eq!(broken_by(&[submit("b", "k")], ask("b"), ask("a")), Some("right_agent".into()));
    }

    #[test]
    fn what_is_over_stays_as_it_is() {
        let mut game = Game::new();
        let mut other = game.engine.clone();
        game.tell(finish(1, ok("done")));
        game.checker.is_news(game.seq);
        game.checker.sweep(0, game.seq, &game.engine);
        assert_eq!(game.checker.violations, []);
        let cmd = Command::Cancel { run: 1, reason: "late".into() };
        other.apply(&Envelope { client: 1, seq: game.seq, now: game.time, cmd });
        game.checker.sweep(0, game.seq, &other);
        assert_eq!(game.broken(), ["journal_immutable"]);
    }

    #[test]
    fn an_answer_belongs_to_the_request() {
        let mut game = Game::new();
        let cmd = begin(1, 0);
        let reply = game.tell(cmd.clone());
        game.checker.told(0, 1, game.seq, &cmd, &reply);
        game.checker.told(0, 2, 1, &poll(2), &Reply::Assigned(None));
        assert_eq!(game.checker.violations, []);
        // The reply to somebody else, and one to a request that never got into the log.
        game.checker.told(0, 1, game.seq, &cmd, &Reply::Ok);
        game.checker.told(0, 1, game.seq + 1, &cmd, &reply);
        assert_eq!(game.broken(), ["own_answer"; 2]);
    }
}
