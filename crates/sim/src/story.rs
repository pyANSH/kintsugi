//! Tells people what happens, one plain sentence at a time, and keeps the counts that only a storyteller
//! needs. Nothing in the simulation depends on it.
use crate::agents::{title, APPROVAL_SIGNAL, APPROVED};
use crate::check::{bowl, subject};
use crate::op::{Micros, Op, Service};
use crate::services::{Answer, Effect, Outcome, StepCall};
use crate::session::worker_of;
use crate::view::{EventView, ViolationView};
use kintsugi_core::engine::{
    Command, Engine, Envelope, Epoch, Query, QueryReply, Reply, Run, RunId, RunStatus, StepState, WorkerId,
};
use kintsugi_core::raft::{Index, NodeId, Term};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;

const EVENTS: usize = 200;
/// The fate of a worker that has woken up and not been heard since.
const SLEPT: &str = "was frozen";

#[derive(Clone, Debug)]
pub struct Story {
    /// Newest last.
    pub events: VecDeque<Arc<EventView>>,
    last_id: u64,
    /// Runs that were taken over and when, as long as the new worker has them.
    pub notes: BTreeMap<RunId, (Micros, String)>,
    /// Who got the run last, and with which epoch.
    holders: BTreeMap<RunId, (WorkerId, Epoch)>,
    /// What befell a worker since it last got a run, or since it last did something after a pause.
    fates: BTreeMap<WorkerId, &'static str>,
    takeovers: u64,
    /// Times a worker that had been replaced was turned away.
    pub fenced: u64,
    /// Model steps that were answered once already.
    answered: BTreeSet<(RunId, u32)>,
    pub tokens_saved: u64,
    pub tokens_respent: u64,
    /// Fingerprint of everything that has happened.
    trace: u64,
}

impl Default for Story {
    fn default() -> Story {
        Story {
            events: VecDeque::new(),
            last_id: 0,
            notes: BTreeMap::new(),
            holders: BTreeMap::new(),
            fates: BTreeMap::new(),
            takeovers: 0,
            fenced: 0,
            answered: BTreeSet::new(),
            tokens_saved: 0,
            tokens_respent: 0,
            trace: 0xCBF2_9CE4_8422_2325,
        }
    }
}

impl Story {
    /// FNV-1a over whole words.
    pub fn mix(&mut self, word: u64) {
        self.trace = (self.trace ^ word).wrapping_mul(0x0000_0100_0000_01B3).rotate_left(23);
    }

    pub fn trace(&self) -> u64 {
        self.trace
    }

    pub fn tell(&mut self, at: Micros, kind: &str, text: impl Into<String>, about: &[String]) {
        self.last_id += 1;
        let (id, kind, text, about) = (self.last_id, kind.into(), text.into(), about.to_vec());
        self.events.push_back(Arc::new(EventView { id, at, kind, text, about }));
        if self.events.len() > EVENTS {
            self.events.pop_front();
        }
    }

    pub fn elected(&mut self, now: Micros, id: NodeId, term: Term) {
        self.tell(now, "leader", format!("{} leads now, in term {term}.", capital(&bowl(id))), &[node(id)]);
    }

    pub fn compacted(&mut self, now: Micros, id: NodeId, index: Index) {
        let text = format!("{} folded its journal up to entry {index} into a snapshot.", capital(&bowl(id)));
        self.tell(now, "snapshot", text, &[node(id)]);
    }

    pub fn restored(&mut self, now: Micros, id: NodeId, index: Index) {
        let text = format!("{} was far behind and got a snapshot up to entry {index}.", capital(&bowl(id)));
        self.tell(now, "snapshot", text, &[node(id)]);
    }

    pub fn violated(&mut self, now: Micros, violation: &ViolationView) {
        self.tell(now, "violation", format!("{}: {}.", violation.rule, violation.text), &[]);
    }

    pub fn answered(&mut self, call: &StepCall, answer: &Answer) {
        let Answer::Step { result: Ok(_), tokens: tokens @ 1.., .. } = answer else { return };
        if !self.answered.insert((call.run, call.seq)) {
            self.tokens_respent += tokens;
        }
    }

    pub fn happened(&mut self, effect: &Effect) {
        let (id, text) = match effect.service {
            Service::Model => ("model", effect.what.clone()),
            Service::Bank => ("bank", format!("Bank: {}.", effect.what)),
            Service::Mail => ("mail", format!("Mail sent: {}.", effect.what)),
        };
        self.tell(effect.at, "effect", text, &[id.into(), run(effect.run)]);
    }

    /// Something was done from outside. Called only if it made a difference.
    pub fn op(&mut self, now: Micros, op: &Op) {
        let (kind, text, about) = match op {
            Op::CrashNode { node: id, torn } => {
                let how = if *torn { "in the middle of a write" } else { "and lost its memory" };
                ("crash", format!("{} broke {how}.", capital(&bowl(*id))), node(*id))
            }
            Op::RestartNode { node: id } => {
                let text = format!("{} is mended and reads its journal.", capital(&bowl(*id)));
                ("restart", text, node(*id))
            }
            Op::Partition { groups } => ("partition", format!("The network is cut: {}.", sides(groups)), String::new()),
            Op::CutLink { from, to } => {
                let text = format!("{} cannot reach {} any more.", capital(&bowl(*from)), bowl(*to));
                ("partition", text, node(*from))
            }
            Op::Heal => ("heal", "The network is whole again.".into(), String::new()),
            Op::NetFaults { drop_ppm: 0, dup_ppm: 0, slow_ppm: 0 } => {
                ("heal", "Messages travel safely again.".into(), String::new())
            }
            Op::NetFaults { .. } => {
                ("info", "The network gets rough: messages are lost, late or doubled.".into(), String::new())
            }
            Op::SlowDisk { node: id, fsync_us: 0 } => {
                ("info", format!("The disk of {} is quick again.", bowl(*id)), node(*id))
            }
            Op::SlowDisk { node: id, fsync_us } => {
                let text = format!("The disk of {} needs {} ms for a write now.", bowl(*id), fsync_us / 1_000);
                ("info", text, node(*id))
            }
            Op::SkewClock { node: id, ms } => {
                let text = match ms {
                    0 => format!("The clock of {} is right again.", bowl(*id)),
                    1.. => format!("The clock of {} is {ms} ms fast.", bowl(*id)),
                    _ => format!("The clock of {} is {} ms late.", bowl(*id), ms.unsigned_abs()),
                };
                ("info", text, node(*id))
            }
            Op::CrashWorker { worker: id } => {
                self.fates.insert(*id, "vanished");
                ("crash", format!("Worker {id} vanished."), worker(*id))
            }
            Op::RestartWorker { worker: id } => {
                ("restart", format!("Worker {id} is back and remembers nothing."), worker(*id))
            }
            Op::PauseWorker { worker: id, us } => {
                self.fates.insert(*id, "is frozen");
                ("info", format!("Worker {id} freezes for {}.", seconds(*us)), worker(*id))
            }
            Op::ServiceDown { service, us } => {
                let (id, name) = match service {
                    Service::Model => ("model", "The model"),
                    Service::Bank => ("bank", "The bank"),
                    Service::Mail => ("mail", "The mail service"),
                };
                ("info", format!("{name} is down for {}.", seconds(*us)), id.into())
            }
            Op::Delay { from, to, us: ..1_000 } => {
                let text = format!("What was on its way from {} to {} gets through.", bowl(*from), bowl(*to));
                ("info", text, node(*to))
            }
            Op::Delay { from, to, us } => {
                let (from, to, late) = (bowl(*from), bowl(*to), seconds(*us));
                ("info", format!("What is on its way from {from} to {to} is held up for {late}."), String::new())
            }
            Op::Budget { tokens } => ("info", format!("New runs may use {tokens} tokens now."), String::new()),
            Op::AskPeople => ("info", "Workers now ask a person what became of a mail.".into(), String::new()),
            // These are told when the cluster has accepted them.
            Op::Submit { .. } | Op::Signal { .. } | Op::Cancel { .. } | Op::List { .. } | Op::LookUp { .. } => return,
        };
        let about = if about.is_empty() { vec![] } else { vec![about] };
        self.tell(now, kind, text, &about);
    }

    pub fn woke(&mut self, now: Micros, id: WorkerId) {
        self.fates.insert(id, SLEPT);
        self.tell(now, "info", format!("Worker {id} wakes up and thinks nothing happened."), &[worker(id)]);
    }

    /// The cluster has decided this command and answered it for the first time.
    pub fn applied(&mut self, now: Micros, env: &Envelope, reply: &Reply, engine: &Engine) {
        let by = worker_of(env.client);
        // It woke up in time.
        if let Some(by) = by.filter(|w| self.fates.get(w) == Some(&SLEPT) && !matches!(reply, Reply::Fenced { .. })) {
            self.fates.remove(&by);
        }
        let Some(of) = subject(&env.cmd, reply).and_then(|id| engine.run(id)) else { return };
        let id = of.id;
        let mut about = vec![run(id)];
        about.extend(by.map(worker));

        let (kind, text) = match (&env.cmd, reply) {
            (Command::Submit { .. }, Reply::Submitted { existing: false, .. }) => {
                ("submit", format!("Run {id} is accepted: {}.", title(&of.agent, &of.input)))
            }
            (Command::Poll { worker, .. } | Command::Claim { worker, .. }, Reply::Assigned(Some(_))) => {
                let Some(text) = self.assigned(now, *worker, of, engine) else { return };
                ("takeover", text)
            }
            (cmd, Reply::Fenced { current }) => {
                let Some(worker) = by.filter(|w| self.is_too_late(*w, id, cmd, *current)) else { return };
                self.fenced += 1;
                let comes = if self.fates.get(&worker) == Some(&SLEPT) { "wakes up" } else { "comes" };
                let text = match self.holders.get(&id) {
                    Some((now, _)) if *now != worker => {
                        format!("Worker {worker} {comes} too late: run {id} belongs to worker {now} now.")
                    }
                    _ => format!("Worker {worker} {comes} too late with run {id} and is turned away."),
                };
                ("fenced", text)
            }
            (Command::StepBegin { .. }, Reply::InDoubt { .. }) => {
                let worker = by.unwrap_or(0);
                ("in_doubt", format!("Run {id}: did the mail go out? Worker {worker} asks instead of guessing."))
            }
            (Command::StepResolve { happened, .. }, Reply::Ok) => {
                let text = match happened {
                    Some(_) => format!("Run {id}: the mail had gone out, so it is not sent again."),
                    None => format!("Run {id}: the mail had not gone out and the old attempt is barred. Now it goes."),
                };
                ("resolved", text)
            }
            (Command::AwaitSignal { name, .. }, Reply::Parked) if name == APPROVAL_SIGNAL => {
                ("approval", format!("Run {id} needs a person to say yes."))
            }
            (Command::Signal { name, payload, .. }, Reply::Ok) if name == APPROVAL_SIGNAL => {
                let said = if APPROVED.contains(&payload.trim()) { "yes" } else { "no" };
                ("approval", format!("Somebody said {said} to run {id}."))
            }
            (Command::Cancel { .. }, Reply::Ok) => ("info", format!("Run {id} is cancelled.")),
            (Command::Finish { result, .. }, Reply::Ok) => {
                self.notes.remove(&id);
                ended(of, result)
            }
            (_, Reply::Diverged(why)) => ("failed", format!("Run {id} stops: {why}.")),
            _ => return,
        };
        self.tell(now, kind, text, &about);
    }

    /// The story of a handover, unless it is an ordinary one.
    fn assigned(&mut self, now: Micros, worker: WorkerId, of: &Run, engine: &Engine) -> Option<String> {
        let before = self.holders.insert(of.id, (worker, of.epoch)).map(|(w, _)| w);
        self.fates.remove(&worker);
        let QueryReply::Stats(stats) = engine.query(&Query::Stats) else { return None };
        if std::mem::replace(&mut self.takeovers, stats.takeovers) == stats.takeovers {
            self.notes.remove(&of.id);
            return None;
        }
        self.tokens_saved += of.tokens_used;
        let step = finished(of) + 1;
        let note = match before {
            Some(old) if old != worker => {
                // Cut off or just too slow: alive, but its lease ran out.
                let what = self.fates.get(&old).unwrap_or(&"lost touch");
                format!("Worker {old} {what}. Worker {worker} carries on from step {step}.")
            }
            _ => format!("Worker {worker} picks it up again at step {step}."),
        };
        self.notes.insert(of.id, (now, note.clone()));
        Some(format!("Run {}: {}", of.id, note))
    }

    /// A late heartbeat after an ordinary goodbye is no news. A worker that was replaced is.
    fn is_too_late(&self, worker: WorkerId, id: RunId, cmd: &Command, current: Epoch) -> bool {
        let epoch = match cmd {
            Command::Heartbeat { epoch, .. } => {
                return *epoch < current
                    && self.notes.contains_key(&id)
                    && self.holders.get(&id).is_some_and(|(now, _)| *now != worker);
            }
            Command::StepBegin { epoch, .. }
            | Command::StepEnd { epoch, .. }
            | Command::StepResolve { epoch, .. }
            | Command::Sleep { epoch, .. }
            | Command::AwaitSignal { epoch, .. }
            | Command::SpawnAll { epoch, .. }
            | Command::Finish { epoch, .. } => *epoch,
            _ => return false,
        };
        epoch < current
    }
}

fn ended(of: &Run, result: &Outcome) -> (&'static str, String) {
    match result {
        Ok(text) => ("done", format!("Run {} is done. {}", of.id, sentence(text))),
        Err(why) => ("failed", format!("Run {} gave up: {}", of.id, sentence(why))),
    }
}

/// Finished steps of a run.
pub fn finished(of: &Run) -> usize {
    of.journal.iter().filter(|s| matches!(s.state, StepState::Done(_))).count()
}

pub fn is_open(of: &Run) -> bool {
    !matches!(of.status, RunStatus::Done(_) | RunStatus::Cancelled(_))
}

fn node(id: NodeId) -> String {
    format!("n{id}")
}

fn worker(id: WorkerId) -> String {
    format!("w{id}")
}

fn run(id: RunId) -> String {
    format!("r{id}")
}

pub fn capital(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map_or(String::new(), |c| c.to_uppercase().chain(chars).collect())
}

fn sentence(text: &str) -> String {
    let end = if text.ends_with(['.', '?', '!']) { "" } else { "." };
    format!("{}{end}", capital(text))
}

pub fn seconds(us: Micros) -> String {
    match us / 1_000 {
        ms @ ..1_000 => format!("{ms} ms"),
        ms if ms % 1_000 == 0 => format!("{} s", ms / 1_000),
        ms => format!("{}.{} s", ms / 1_000, ms % 1_000 / 100),
    }
}

/// "bowls 1, 2 and 3".
pub fn bowls(ids: &[NodeId]) -> String {
    let numbers: Vec<String> = ids.iter().map(|id| (id + 1).to_string()).collect();
    match numbers.as_slice() {
        [one] => format!("bowl {one}"),
        [first @ .., last] => format!("bowls {} and {last}", first.join(", ")),
        [] => "no bowl".into(),
    }
}

/// "bowls 1 and 2 on one side, bowl 3 on the other".
fn sides(groups: &[Vec<NodeId>]) -> String {
    let groups: Vec<String> = groups.iter().filter(|g| !g.is_empty()).map(|g| bowls(g)).collect();
    match groups.as_slice() {
        [] => "every bowl is alone".into(),
        [one] => format!("only {one} can still talk"),
        [a, b] => format!("{a} on one side, {b} on the other"),
        more => more.join(" | "),
    }
}
