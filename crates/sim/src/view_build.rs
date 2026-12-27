//! Draws the universe as it is now, in plain words where words are needed.
use crate::agents::{title, APPROVAL_SIGNAL};
use crate::check::{bowl, Checker};
use crate::ctx::Event;
use crate::net::{Faults, Packet};
use crate::node::Node;
use crate::op::{Micros, Service};
use crate::story::{bowls, capital, is_open, seconds};
use crate::view::*;
use crate::worker::Worker;
use crate::world::World;
use kintsugi_core::engine::{
    Engine, Millis, Query, QueryReply, Run, RunStatus, Stats, StepKind, StepRecord, StepState,
};
use kintsugi_core::raft::{NodeId, Role};

const RUNS: u32 = 40;
/// Entries of the record that a bowl shows.
pub const TAIL: usize = 24;
/// How long a mended or broken part stays the news of the day.
const NEWS: Micros = 6_000_000;

impl World {
    pub fn view(&self) -> View {
        let engine = self.latest_engine();
        let QueryReply::Stats(stats) = engine.query(&Query::Stats) else { unreachable!("asked for stats") };
        let newest = Query::Runs { limit: RUNS, before: None };
        let QueryReply::Runs(runs) = engine.query(&newest) else { unreachable!("asked for runs") };
        // Deadlines are the leader's business.
        let judge = self.leader().and_then(|id| self.nodes.iter().find(|n| n.id == id));
        let judge = judge.or_else(|| self.nodes.iter().find(|n| n.live.is_some()));
        let clock = judge.and_then(|n| n.engine_time(self.ctx.now)).unwrap_or(engine.clock());
        View {
            now: self.ctx.now,
            headline: self.headline(engine, &stats),
            nodes: self.nodes.iter().map(|n| node(n, &self.ctx.check)).collect(),
            messages: self.packets().map(message).collect(),
            cuts: self.ctx.net.cuts.iter().copied().collect(),
            workers: self.workers.iter().map(worker).collect(),
            runs: runs.iter().map(|r| self.run_view(r, clock)).collect(),
            services: self.services.view(self.ctx.now),
            events: self.ctx.story.events.iter().map(|e| EventView::clone(e)).collect(),
            violations: self.ctx.check.violations().to_vec(),
            totals: self.totals(&stats),
        }
    }

    /// Everything on its way through the network.
    pub(crate) fn packets(&self) -> impl Iterator<Item = &Packet> {
        self.ctx.queue.values().filter_map(|event| match event {
            Event::Deliver(packet) => Some(&**packet),
            _ => None,
        })
    }

    fn totals(&self, stats: &Stats) -> Totals {
        Totals {
            runs_done: stats.done,
            runs_open: stats.ready + stats.leased + stats.waiting + stats.paused,
            crashes: self.nodes.iter().map(|n| u64::from(n.crashes)).sum::<u64>() + self.worker_crashes,
            elections: self.ctx.check.elections(),
            takeovers: stats.takeovers,
            fenced: self.ctx.story.fenced,
            tokens: self.services.tokens_billed(),
            tokens_saved: self.ctx.story.tokens_saved,
            tokens_respent: self.ctx.story.tokens_respent,
            checks: self.ctx.check.checks(),
        }
    }

    fn run_view(&self, run: &Run, clock: Millis) -> RunView {
        RunView { note: self.note(run, clock), ..RunView::from(run) }
    }

    fn note(&self, run: &Run, clock: Millis) -> Option<String> {
        if !is_open(run) {
            return None;
        }
        waits_for(run, clock).or_else(|| self.ctx.story.notes.get(&run.id).map(|(_, note)| note.clone()))
    }

    /// The most urgent thing first.
    fn headline(&self, engine: &Engine, stats: &Stats) -> Headline {
        let say = |title: String, detail: String| Headline { title, detail };
        let now = self.ctx.now;
        if let Some(v) = self.ctx.check.violations().last() {
            return say("A promise is broken.".into(), format!("{}.", capital(&v.text)));
        }

        let down: Vec<NodeId> = self.nodes.iter().filter(|n| n.live.is_none()).map(|n| n.id).collect();
        let (all, majority) = (self.nodes.len(), self.nodes.len() / 2 + 1);
        if all - down.len() < majority {
            let title = format!("{} broken. That is too many.", are(&down));
            let missing = majority - (all - down.len());
            let detail = format!("Nothing is lost, but nothing moves until {missing} more can vote.");
            return say(title, detail);
        }
        let last_broken = self.nodes.iter().filter(|n| n.live.is_none()).max_by_key(|n| n.down_since);
        let Some(leader) = self.leader() else {
            return match last_broken {
                Some(n) if now < n.down_since + NEWS => {
                    say(format!("{} broke.", capital(&bowl(n.id))), "The others are choosing a new leader.".into())
                }
                _ if self.ctx.check.elections() == 0 => {
                    say("The bowls wake up.".into(), "They are choosing their first leader.".into())
                }
                _ if !self.ctx.net.cuts.is_empty() => say("The network is cut.".into(), self.without_leader()),
                _ => say("The bowls lost their leader.".into(), "They are choosing a new one.".into()),
            };
        };
        if !self.ctx.net.cuts.is_empty() {
            let reached = self.reached(leader);
            let cut_off: Vec<NodeId> =
                self.nodes.iter().filter(|n| n.live.is_some() && !reached.contains(&n.id)).map(|n| n.id).collect();
            let name = capital(&bowl(leader));
            let detail = if reached.len() < majority {
                format!("{name} has lost the majority and will step down. {}", self.without_leader())
            } else if cut_off.is_empty() {
                format!("{name} still reaches everybody, so work goes on.")
            } else {
                let rest = capital(&bowls(&cut_off));
                format!("{name} leads the bigger side and work goes on. {rest} cannot follow until the cut heals.")
            };
            return say("The network is cut.".into(), detail);
        }

        let gone = self.workers.iter().find(|w| w.mind.is_none());
        let frozen = self.workers.iter().find(|w| w.paused_until.is_some());
        let asks = engine.runs().find(|r| {
            matches!(r.journal.last(), Some(s) if matches!(s.state, StepState::InDoubt { .. })) && is_open(r)
        });
        if let Some(run) = asks {
            let detail = format!("{} lost its worker while sending. The next one asks before it acts.", name(run));
            return say("Did the mail go out?".into(), detail);
        }
        let taken = self.ctx.story.notes.iter().max_by_key(|(_, (at, _))| *at);
        if let Some((id, (_, note))) = taken.filter(|(_, (at, _))| now < at + NEWS) {
            return say(format!("{} goes on.", engine.run(*id).map_or(format!("Run {id}"), name)), note.clone());
        }
        if let Some(w) = gone.or(frozen) {
            let title = if w.mind.is_none() { "vanished" } else { "is frozen" };
            let holds = engine.runs().any(|r| matches!(r.status, RunStatus::Leased { worker, .. } if worker == w.id));
            let able = self.workers.iter().any(|o| o.mind.is_some() && o.paused_until.is_none());
            let detail = match (able, holds) {
                (false, _) => "Nobody is left to work. The runs wait, and nothing is forgotten.",
                (true, true) => "As soon as its lease runs out, another worker takes over.",
                (true, false) => "The others do the work.",
            };
            return say(format!("Worker {} {title}.", w.id), detail.into());
        }
        if !down.is_empty() {
            let detail = format!("The other {} hold the same journal, so work goes on.", all - down.len());
            return say(format!("{} in pieces.", are(&down)), detail);
        }
        for (service, name) in
            [(Service::Model, "The model"), (Service::Bank, "The bank"), (Service::Mail, "The mail service")]
        {
            if self.services.is_down(service, now) {
                let detail = "Runs that need it wait and try again.".into();
                return say(format!("{name} is down."), detail);
            }
        }
        if self.ctx.net.faults != Faults::default() {
            let detail = "Messages are lost, late or doubled. Everybody asks again until there is an answer.".into();
            return say("The network is rough.".into(), detail);
        }
        if let Some(run) = engine.runs().find(|r| needs_approval(r)) {
            let detail =
                format!("{} waits for a person. It keeps no worker busy, but it does not wait for ever.", name(run));
            return say("Somebody has to say yes.".into(), detail);
        }
        if let Some(event) = self.ctx.story.events.iter().rev().find(|e| e.kind == "restart") {
            if now < event.at + NEWS {
                return say("Mended.".into(), event.text.clone());
            }
        }
        let open = stats.ready + stats.leased + stats.waiting + stats.paused;
        match open {
            0 => say("All is calm.".into(), format!("{} hold the same journal. Break one.", count(all))),
            1 => say("One run is under way.".into(), "Every step is written down before it is taken.".into()),
            n => say(format!("{n} runs are under way."), "Every step is written down before it is taken.".into()),
        }
    }

    /// The nodes that are up and can talk with `id` both ways, itself included.
    fn reached(&self, id: NodeId) -> Vec<NodeId> {
        let cut = |a, b| self.ctx.net.cuts.contains(&(a, b)) || self.ctx.net.cuts.contains(&(b, a));
        self.nodes.iter().filter(|n| n.live.is_some() && !cut(id, n.id)).map(|n| n.id).collect()
    }

    /// What becomes of a cluster that is cut and has no leader who can do anything.
    fn without_leader(&self) -> String {
        let majority = self.nodes.len() / 2 + 1;
        if self.nodes.iter().any(|n| self.reached(n.id).len() >= majority) {
            "The bigger side is choosing a leader.".into()
        } else {
            "No side is big enough to decide anything, so everything waits until the cut heals.".into()
        }
    }

    /// The leader with the highest term: an older one may not have noticed yet that it is over.
    pub fn leader(&self) -> Option<NodeId> {
        let leaders = self.nodes.iter().filter_map(|n| n.live.as_ref().filter(|l| l.is_leader()).map(|l| (l, n.id)));
        leaders.max_by_key(|(live, _)| live.raft.term()).map(|(_, id)| id)
    }
}

/// What an open run waits for, and until when, if its journal says so.
pub fn waits_for(run: &Run, clock: Millis) -> Option<String> {
    let left = |until: Millis| seconds(until.saturating_sub(clock) * 1_000);
    let text = match (&run.status, run.journal.last().map(|s| &s.state)) {
        (RunStatus::Done(_) | RunStatus::Cancelled(_), _) => return None,
        (RunStatus::Paused, _) => "Its token budget is used up.".into(),
        (_, Some(StepState::InDoubt { .. })) => "Nobody knows yet whether the last step happened.".into(),
        (RunStatus::Leased { .. }, _) => return None,
        (_, Some(StepState::Backoff { until, error })) if *until <= clock => {
            format!("{}. Now it can try again.", capital(error))
        }
        (_, Some(StepState::Backoff { until, error })) => {
            format!("{}. Tries again in {}.", capital(error), left(*until))
        }
        (_, Some(StepState::AwaitingSignal { until: Some(until), .. })) if needs_approval(run) => {
            format!("Decide within {} s.", until.saturating_sub(clock).div_ceil(1_000))
        }
        (_, Some(StepState::AwaitingChildren { .. })) => "Waits for its readers.".into(),
        (_, Some(StepState::Sleeping { until })) => format!("Sleeps for {}.", left(*until)),
        _ => return None,
    };
    Some(text)
}

fn are(ids: &[NodeId]) -> String {
    format!("{} {}", capital(&bowls(ids)), if ids.len() == 1 { "is" } else { "are" })
}

/// How the headline calls a run. The page lists sub-agents under their parent.
fn name(run: &Run) -> String {
    match run.parent {
        Some(parent) => format!("A reader of run {parent}"),
        None => format!("Run {}", run.id),
    }
}

fn count(n: usize) -> String {
    let words = ["No bowls", "One bowl", "Two bowls", "Three bowls", "Four bowls", "Five bowls", "Six bowls"];
    words.get(n).map_or_else(|| format!("{n} bowls"), |w| w.to_string())
}

/// Everything but the note, which is not in the run itself.
impl From<&Run> for RunView {
    fn from(run: &Run) -> RunView {
        let (status, result) = match &run.status {
            RunStatus::Ready => ("ready", None),
            RunStatus::Leased { .. } => ("leased", None),
            RunStatus::Waiting => ("waiting", None),
            RunStatus::Paused => ("paused", None),
            RunStatus::Done(Ok(text)) => ("done", Some(text)),
            RunStatus::Done(Err(text)) => ("failed", Some(text)),
            RunStatus::Cancelled(text) => ("cancelled", Some(text)),
        };
        let worker = match run.status {
            RunStatus::Leased { worker, .. } => Some(worker),
            _ => None,
        };
        RunView {
            id: run.id,
            agent: run.agent.clone(),
            title: title(&run.agent, &run.input),
            status: status.into(),
            worker,
            parent: run.parent,
            epoch: run.epoch,
            tokens: run.tokens_used,
            budget: run.token_budget,
            result: result.cloned(),
            needs_approval: needs_approval(run),
            planned: planned(run),
            note: None,
            steps: run.journal.iter().map(step).collect(),
        }
    }
}

fn needs_approval(run: &Run) -> bool {
    is_open(run)
        && run
            .journal
            .last()
            .is_some_and(|s| matches!(&s.state, StepState::AwaitingSignal { name, .. } if name == APPROVAL_SIGNAL))
}

/// Steps a run of this agent usually takes, corrected by what is known already.
fn planned(run: &Run) -> u32 {
    let has = |name: &str| run.journal.iter().any(|s| s.name == name);
    let so_far = run.journal.len() as u32;
    if !is_open(run) {
        return so_far;
    }
    let usual = match run.agent.as_str() {
        "refund" if has("mail:decline") => so_far,
        "refund" if has("signal:approve") => 6,
        "refund" => 5,
        "research" | "trip" => 3,
        "reader" => 4,
        _ => 0,
    };
    usual.max(so_far)
}

fn node(node: &Node, check: &Checker) -> NodeView {
    let shared = NodeView {
        id: node.id,
        durable_index: node.disk.durable_index(),
        crashes: node.crashes,
        clock_skew_ms: node.skew_ms,
        ..NodeView::default()
    };
    let Some(live) = &node.live else { return NodeView { role: "follower".into(), ..shared } };
    let raft = &live.raft;
    let role = match raft.role() {
        Role::Follower => "follower",
        Role::PreCandidate => "pre_candidate",
        Role::Candidate => "candidate",
        Role::Leader => "leader",
    };
    let entries = raft.entries();
    let own = &entries[entries.len().saturating_sub(TAIL)..];
    let mut tail_terms = check.terms_before(raft.first_index(), TAIL - own.len());
    tail_terms.extend(own.iter().map(|e| e.term));
    NodeView {
        up: true,
        role: role.into(),
        term: raft.term(),
        voted_for: raft.hard_state().voted_for,
        first_index: raft.first_index(),
        last_index: raft.last_index(),
        commit: raft.commit(),
        applied: live.applied,
        tail_terms,
        fsyncing: live.is_syncing(),
        digest: format!("{:016x}", live.digest()),
        ..shared
    }
}

fn worker(worker: &Worker) -> WorkerView {
    let task = worker.mind.as_ref().and_then(|m| m.task.as_ref());
    let state = match (&worker.mind, task) {
        (None, _) => "down",
        _ if worker.paused_until.is_some() => "paused",
        (_, Some(_)) => "busy",
        _ => "idle",
    };
    WorkerView {
        id: worker.id,
        state: state.into(),
        run: task.map(|t| t.run),
        epoch: task.map_or(0, |t| t.epoch),
        doing: worker.doing(),
    }
}

fn message(p: &Packet) -> MsgView {
    MsgView {
        id: p.id,
        from: p.from.to_string(),
        to: p.to.to_string(),
        kind: p.body.kind().into(),
        sent: p.sent,
        arrives: p.arrives,
        lost: p.lost,
    }
}

fn step(step: &StepRecord) -> StepView {
    let kind = match step.kind {
        Some(StepKind::Idempotent) => "idempotent",
        Some(StepKind::Keyed) => "keyed",
        Some(StepKind::AtMostOnce) => "at_most_once",
        None => "wait",
    };
    let (state, result) = match &step.state {
        StepState::Started { .. } => ("started", None),
        StepState::InDoubt { .. } => ("in_doubt", None),
        StepState::Backoff { error, .. } => ("backoff", Some(error)),
        StepState::Sleeping { .. } | StepState::AwaitingSignal { .. } | StepState::AwaitingChildren { .. } => {
            ("waiting", None)
        }
        StepState::Done(Ok(text)) => ("done", Some(text)),
        StepState::Done(Err(text)) => ("failed", Some(text)),
    };
    StepView {
        name: step.name.clone(),
        kind: kind.into(),
        state: state.into(),
        attempts: step.attempts,
        tokens: step.tokens,
        result: result.cloned(),
    }
}
