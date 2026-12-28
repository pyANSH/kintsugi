//! The opponent: watches a world and strikes where it hurts. Everything it does goes through [`World::act`], so the
//! world's own history is all that is needed to see it again.
//!
//! No two are alike. Each has some of the ways to make trouble, never all of them, because one kind of fault can hide
//! what another would show. Most have an aim besides: a moment that is too rare to be hit by chance, so they wait for it.
//! None of them knows which bug is planted. The correct build faces the same ones.
use crate::net::{Addr, Body};
use crate::node::{Live, Node};
use crate::op::{Micros, Op, Pace, Scenario, Service};
use crate::story::is_open;
use crate::worker::NEVER_HAPPENED;
use crate::World;
use kintsugi_core::engine::{Run, RunId, RunStatus, StepKind, StepState, WorkerId};
use kintsugi_core::mutants::Mutant;
use kintsugi_core::raft::{Index, Msg, NodeId, Role, Term};
use kintsugi_core::rng::Rng;
use std::collections::BTreeSet;

const MS: Micros = 1_000;
const SECOND: Micros = 1_000 * MS;

pub struct Nemesis {
    rng: Rng,
    aim: Aim,
    /// What it may do at random.
    faults: Vec<Fault>,
    next_fault: Micros,
    /// From one random fault to the next, at most.
    pause: Micros,
    /// How long damage lasts, at most.
    lasting: Micros,
    /// What it is going to do and when. Repairs, mostly.
    plans: Vec<(Micros, Op)>,
    /// When the world may recover.
    ends: Micros,
    recovering: bool,
    /// A minority stays down until the others have done all the work without it.
    short: bool,
    /// Lab time is this much slower.
    scale: Micros,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Fault {
    Crash,
    Cut,
    Net,
    SlowDisk,
    Clock,
    Vanish,
    Freeze,
    Outage,
    Errand,
}

/// What it waits for.
enum Aim {
    Nothing,
    /// A worker may begin a step now. It vanishes, or freezes for longer than its lease, then or a little later.
    /// Holds the attempts that were looked at.
    Steps(BTreeSet<Attempt>),
    /// A worker may begin a step now. Its call to the service gets a slow message, it vanishes, and it is back long
    /// before its lease ends, so that it may meet its own old call. Holds the attempts that were looked at, and the
    /// worker whose call is to be slow, until when.
    OldCalls(BTreeSet<Attempt>, Option<(WorkerId, Micros)>),
    /// A new leader, after this term. It breaks soon, and the one before comes back and may stand again.
    Leaders(Term),
    /// The same, and a voter that two candidates of one term ask. It breaks after its answer to the first. Holds the
    /// last voter that did, too.
    Votes(Term, (Term, NodeId)),
    OldEntries(Coup),
    /// Votes for a candidate. They get stuck until it stands in a later term, and arrive when nobody else can hear it.
    /// They must not count for that term. New leaders break soon, so that there are votes. Holds the last term of one.
    LateVotes(Term, Option<Stuck>),
}

/// Votes for `candidate` in `term`, on their way from `voters`.
struct Stuck {
    candidate: NodeId,
    term: Term,
    voters: Vec<NodeId>,
    /// When to give up.
    until: Micros,
}

type Attempt = (RunId, u32, u32);

/// What an aim was waiting for.
#[derive(Clone, Copy)]
enum Chance {
    Step {
        worker: WorkerId,
        attempt: Attempt,
        kind: StepKind,
    },
    /// The call has left, or there will be none.
    Call {
        worker: WorkerId,
        left: bool,
    },
    Leader {
        node: NodeId,
        term: Term,
    },
    Voter(Term, NodeId),
    /// `voter` has just voted for `candidate`.
    Vote {
        voter: NodeId,
        candidate: NodeId,
        term: Term,
    },
    /// The candidate whose votes are stuck stands again, or it is too late for that.
    Overdue {
        stands: bool,
    },
    Coup(Option<NodeId>),
}

impl Nemesis {
    /// A world, and who it is up against.
    pub fn new(seed: u64, mutant: Option<Mutant>) -> (World, Nemesis) {
        let mut rng = Rng::new(seed ^ 0x4E45_4D45);
        let lab = rng.chance(100_000);
        let most = if rng.chance(100_000) { 40 } else { 16 };
        let world = World::new(Scenario {
            seed,
            nodes: [3, 3, 3, 5, 5, 5, 7, 1][rng.range(0, 8) as usize],
            workers: rng.range(1, 6) as u8,
            load: rng.range(2, most) as u32,
            auto_approve: true,
            timing: if lab { Pace::Lab } else { Pace::Fast },
            mutants: mutant.into_iter().collect(),
            ops: vec![],
        });
        let aim = match seed % 10 {
            0 => Aim::Steps(BTreeSet::new()),
            5 => Aim::OldCalls(BTreeSet::new(), None),
            1 | 6 => Aim::Votes(0, (0, 0)),
            2 | 7 => Aim::Leaders(0),
            // Out of reach when all that a leader has to say fits into one message.
            3 | 8 if world.ctx.timing.max_batch <= 4 => Aim::OldEntries(Coup::default()),
            4 if world.ctx.nodes > 1 => Aim::LateVotes(0, None),
            _ => Aim::Nothing,
        };
        // Coups are easily disturbed. Whoever has no aim needs another pastime.
        let idle = match aim {
            Aim::Nothing => false,
            Aim::OldEntries(_) => true,
            _ => rng.chance(500_000),
        };
        use Fault::*;
        let mut faults = vec![Crash, Cut, Net, SlowDisk, Clock, Vanish, Freeze, Outage, Errand];
        faults.retain(|_| !idle && rng.chance(400_000));
        let scale = world.ctx.timing.tick / (10 * MS);
        let mut nemesis = Nemesis {
            aim,
            faults,
            next_fault: 0,
            pause: scale * [20, 100, 400][rng.range(0, 3) as usize] * MS,
            lasting: scale * [5, 100, 500, 3_000][rng.range(0, 4) as usize] * MS,
            plans: vec![],
            ends: scale * rng.range(SECOND, 8 * SECOND),
            recovering: false,
            short: false,
            scale,
            rng,
        };
        nemesis.choose_circumstances();
        (world, nemesis)
    }

    /// What is unusual in this world.
    fn choose_circumstances(&mut self) {
        let rng = &mut self.rng;
        if rng.chance(150_000) {
            self.plans.push((0, Op::Budget { tokens: rng.range(200, 4_000) }));
        }
        // Most mails in doubt are the work of these two.
        let doubts = matches!(self.aim, Aim::Steps(_) | Aim::OldCalls(..));
        if rng.chance(if doubts { 500_000 } else { 50_000 }) {
            self.plans.push((0, Op::AskPeople));
        }
    }

    /// Lets a little time pass and may do something. False when the world has got over all of it.
    pub fn strike(&mut self, world: &mut World) -> bool {
        self.answer_people(world);
        let now = world.now();
        if self.recovering {
            world.run_until(now + 100 * MS);
            if self.short && world.left().is_none() {
                self.short = false;
                world.repair();
            }
            return self.short || !world.is_settled();
        }
        if now >= self.ends {
            world.repair();
            self.recovering = true;
            self.short = self.rng.chance(250_000);
            if self.short {
                self.leave_the_least(world);
            }
            return true;
        }
        let planned = self.plans.iter().map(|(at, _)| *at).min().unwrap_or(self.ends);
        let next = self.ends.min(planned).min(now + 20 * MS);
        if let Some(chance) = world.run_until_seen(next, |world| self.aim.look(world)) {
            self.take(world, chance);
        }
        self.plans.sort_by_key(|(at, _)| *at);
        let due = self.plans.partition_point(|(at, _)| *at <= world.now());
        self.plans.drain(..due).for_each(|(_, op)| world.act(op));
        if world.now() >= self.next_fault {
            self.next_fault = world.now() + self.rng.range(0, self.pause);
            if !self.faults.is_empty() {
                let fault = self.faults[self.rng.range(0, self.faults.len() as u64) as usize];
                self.strike_at_random(world, fault);
            }
        }
        true
    }

    /// As few nodes and workers as can do all the work.
    fn leave_the_least(&mut self, world: &mut World) {
        let nodes = world.ctx.nodes;
        let first = self.rng.range(0, nodes.into()) as NodeId;
        (0..nodes / 2).for_each(|n| world.act(Op::CrashNode { node: (first + n) % nodes, torn: false }));
        // Worker 1 can run everything.
        (2..=world.workers.len() as WorkerId).for_each(|worker| world.act(Op::CrashWorker { worker }));
    }

    fn plan(&mut self, at: Micros, op: Op) {
        self.plans.push((at, op));
    }

    fn take(&mut self, world: &mut World, chance: Chance) {
        let now = world.now();
        match (chance, &mut self.aim) {
            (Chance::Step { worker, attempt, kind }, Aim::OldCalls(seen, slow)) => {
                seen.insert(attempt);
                if self.rng.chance(if kind == StepKind::AtMostOnce { 800_000 } else { 50_000 }) {
                    *slow = Some((worker, now + 10 * world.ctx.timing.tick));
                    world.act(Op::NetFaults { drop_ppm: 0, dup_ppm: 0, slow_ppm: 1_000_000 });
                }
            }
            (Chance::Call { worker, left }, Aim::OldCalls(_, slow)) => {
                *slow = None;
                world.act(Op::NetFaults { drop_ppm: 0, dup_ppm: 0, slow_ppm: 0 });
                if left {
                    world.act(Op::CrashWorker { worker });
                    let back = now + self.rng.range(0, 50 * MS) * self.scale;
                    self.plan(back, Op::RestartWorker { worker });
                }
            }
            (Chance::Step { worker, attempt, kind }, Aim::Steps(seen)) => {
                seen.insert(attempt);
                // Somebody has to be there to take over.
                let others = world.workers.iter().filter(|w| w.id != worker && w.mind.is_some());
                let helped = others.filter(|w| w.paused_until.is_none()).count() > 0;
                if !helped || !self.rng.chance(if kind == StepKind::Idempotent { 50_000 } else { 500_000 }) {
                    return;
                }
                let lease = world.ctx.timing.lease_ms * MS;
                let away = self.rng.range(lease, 2 * lease);
                // At once, or while the service has the call, or with the answer on its way.
                let at = now + self.rng.range(0, 4) * self.rng.range(0, 20 * MS) * self.scale;
                if self.rng.chance(500_000) {
                    self.plan(at, Op::PauseWorker { worker, us: away });
                } else {
                    self.plan(at, Op::CrashWorker { worker });
                    self.plan(at + away, Op::RestartWorker { worker });
                }
            }
            (Chance::Leader { node, term }, Aim::Leaders(last)) => {
                *last = term;
                self.plans.iter_mut().for_each(|(at, _)| *at = now);
                let at = now + self.rng.range(0, 60 * MS) * self.scale;
                let torn = self.rng.chance(500_000);
                self.plan(at, Op::CrashNode { node, torn });
                self.plan(at + self.scale * SECOND, Op::RestartNode { node });
            }
            (Chance::Leader { node, term }, Aim::Votes(last, _) | Aim::LateVotes(last, _)) => {
                *last = term;
                let at = now + self.rng.range(0, 60 * MS) * self.scale;
                self.plan(at, Op::CrashNode { node, torn: false });
                self.plan(at, Op::RestartNode { node });
            }
            (Chance::Voter(term, node), Aim::Votes(_, last)) => {
                *last = (term, node);
                flicker(world, node);
            }
            (Chance::Vote { voter, candidate, term }, Aim::LateVotes(_, stuck)) => {
                let until = now + 100 * world.ctx.timing.tick;
                let stuck = stuck.get_or_insert(Stuck { candidate, term, voters: vec![], until });
                stuck.voters.push(voter);
                world.act(Op::Delay { from: voter, to: candidate, us: 2 * (until - now) });
            }
            (Chance::Overdue { stands }, Aim::LateVotes(_, stuck)) => {
                let Some(Stuck { candidate, voters, .. }) = stuck.take().filter(|_| stands) else { return };
                let others = (0..world.ctx.nodes).filter(|node| *node != candidate).collect();
                world.act(Op::Partition { groups: vec![vec![candidate], others] });
                voters.into_iter().for_each(|from| world.act(Op::Delay { from, to: candidate, us: 0 }));
                self.plan(now + 60 * world.ctx.timing.tick, Op::Heal);
            }
            (Chance::Coup(node), Aim::OldEntries(coup)) => coup.go_on(world, node),
            _ => {}
        }
    }

    /// Somebody has to look what became of a mail that workers cannot ask about. Now and then they do it unasked.
    fn answer_people(&mut self, world: &mut World) {
        if !world.ctx.ask_people || !self.rng.chance(200_000) {
            return;
        }
        let unasked = self.rng.chance(100_000);
        let doubt = world.latest_engine().runs().filter(|run| is_open(run)).find_map(|run| {
            let step = run.journal.last().filter(|step| matches!(step.state, StepState::InDoubt { .. }))?;
            let before = format!("resolve:{}:{}", step.seq, step.attempts.saturating_sub(1));
            (run.status == RunStatus::Waiting || unasked).then_some((run.id, before))
        });
        let Some((run, before)) = doubt else { return };
        // What somebody says about the attempt before must not settle this one.
        if self.rng.chance(200_000) {
            world.act(Op::Signal { run, name: before, payload: NEVER_HAPPENED.into() });
        }
        world.act(Op::LookUp { run });
    }

    fn strike_at_random(&mut self, world: &mut World, fault: Fault) {
        let (nodes, workers) = (world.ctx.nodes, world.workers.len() as u64);
        let rng = &mut self.rng;
        // Leaders get more than their share.
        let node = world.leader().filter(|_| rng.chance(400_000));
        let node = node.unwrap_or_else(|| rng.range(0, nodes.into()) as NodeId);
        let worker = rng.range(1, workers + 1);
        let ends = world.now() + rng.range(0, self.lasting);
        let scale = self.scale;
        match fault {
            Fault::Crash => {
                world.act(Op::CrashNode { node, torn: rng.chance(500_000) });
                self.plan(ends, Op::RestartNode { node });
            }
            Fault::Cut => {
                match rng.range(0, 5) {
                    0 => {
                        let mut groups = vec![vec![], vec![]];
                        (0..nodes).for_each(|n| groups[rng.range(0, 2) as usize].push(n));
                        world.act(Op::Partition { groups });
                    }
                    // It keeps some company, but too little.
                    1 | 2 => {
                        let company = rng.range(1, u64::from(nodes) / 2 + 1) as u8;
                        let (few, many) = (0..nodes).partition(|n| (n + nodes - node) % nodes < company);
                        world.act(Op::Partition { groups: vec![few, many] });
                    }
                    3 => mute(world, node),
                    _ => {
                        let other = rng.range(0, nodes.into()) as NodeId;
                        let (from, to) = if rng.chance(500_000) { (node, other) } else { (other, node) };
                        world.act(Op::CutLink { from, to });
                    }
                }
                self.plan(ends, Op::Heal);
            }
            Fault::Net => {
                let mut some = |most| if rng.chance(500_000) { rng.range(0, most) as u32 } else { 0 };
                world.act(Op::NetFaults { drop_ppm: some(200_000), dup_ppm: some(200_000), slow_ppm: some(300_000) });
                self.plan(ends, Op::NetFaults { drop_ppm: 0, dup_ppm: 0, slow_ppm: 0 });
            }
            Fault::SlowDisk => {
                world.act(Op::SlowDisk { node, fsync_us: scale * rng.range(MS, 80 * MS) });
                self.plan(ends, Op::SlowDisk { node, fsync_us: 0 });
            }
            Fault::Clock => {
                // Up to seconds, minutes or hours, in either direction.
                let far = [2_000, 60_000, 7_200_000][rng.range(0, 3) as usize];
                world.act(Op::SkewClock { node, ms: rng.range(0, 2 * far) as i64 - far as i64 });
            }
            Fault::Vanish => {
                world.act(Op::CrashWorker { worker });
                self.plan(ends, Op::RestartWorker { worker });
            }
            Fault::Freeze => world.act(Op::PauseWorker { worker, us: scale * rng.range(10 * MS, 3 * SECOND) }),
            Fault::Outage => {
                let service = [Service::Model, Service::Bank, Service::Mail][rng.range(0, 3) as usize];
                world.act(Op::ServiceDown { service, us: scale * rng.range(10 * MS, 1_500 * MS) });
            }
            Fault::Errand => {
                let run = rng.range(1, 20);
                world.act(match rng.range(0, 6) {
                    0 | 1 => Op::Cancel { run },
                    2 | 3 => return send_signals(rng, world, run),
                    4 => Op::List { limit: rng.range(1, 20) as u32 },
                    _ => {
                        let agent = ["refund", "trip", "research", "nobody"][rng.range(0, 4) as usize].into();
                        Op::Submit { agent, input: String::new() }
                    }
                });
            }
        }
    }
}

/// Signals of any name, once or more often, wanted or not. `run` gets them if no other one is a better choice.
fn send_signals(rng: &mut Rng, world: &mut World, run: RunId) {
    let engine = world.latest_engine();
    let mut any = |wanted: &dyn Fn(&&Run) -> bool| {
        let runs: Vec<RunId> = engine.runs().filter(|run| is_open(run)).filter(wanted).map(|run| run.id).collect();
        runs.get(rng.range(0, runs.len() as u64) as usize).copied()
    };
    let paused = any(&|run| run.status == RunStatus::Paused);
    // It waits for an approval, or soon will.
    let refund = any(&|run| run.agent == "refund");
    let (run, name) = match (paused, refund) {
        (Some(run), _) if rng.chance(700_000) => (run, "budget"),
        (_, refund) => {
            let names = ["approve", "note", "Approve", "budget"];
            let run = refund.filter(|_| rng.chance(800_000)).unwrap_or(run);
            (run, names[rng.range(0, names.len() as u64) as usize])
        }
    };
    for _ in 0..rng.range(1, 4) {
        let payloads = if name == "budget" { ["20000", "300", "lots"] } else { ["yes", "no", ""] };
        let payload = payloads[rng.range(0, 3) as usize].into();
        world.act(Op::Signal { run, name: name.into(), payload });
    }
}

impl Aim {
    fn look(&self, world: &World) -> Option<Chance> {
        match self {
            Aim::Nothing => None,
            Aim::Steps(seen) | Aim::OldCalls(seen, None) => begins_step(world, seen),
            Aim::OldCalls(_, Some((worker, until))) => calls(world, *worker, *until),
            Aim::Leaders(last) => new_leader(world, *last),
            Aim::Votes(last, voter) => asked_twice(world, *voter).or_else(|| new_leader(world, *last)),
            Aim::OldEntries(coup) => coup.look(world).map(Chance::Coup),
            Aim::LateVotes(last, stuck) => late_vote(world, stuck.as_ref()).or_else(|| new_leader(world, *last)),
        }
    }
}

/// The journal has the intent of a step, and its worker has not called the service yet.
fn begins_step(world: &World, seen: &BTreeSet<Attempt>) -> Option<Chance> {
    let engine = world.latest_engine();
    world.workers.iter().filter(|w| w.paused_until.is_none()).find_map(|w| {
        let mind = w.mind.as_ref().filter(|mind| mind.call.is_none())?;
        let task = mind.task.as_ref().filter(|task| task.step.is_some())?;
        let run = engine.run(task.run).filter(|r| r.epoch == task.epoch)?;
        let step = run.journal.last().filter(|s| matches!(s.state, StepState::Started { .. }))?;
        let attempt = (run.id, step.seq, step.attempts);
        let begins = matches!(run.status, RunStatus::Leased { .. }) && !seen.contains(&attempt);
        begins.then_some(Chance::Step { worker: w.id, attempt, kind: step.kind? })
    })
}

/// What became of the call that this worker was about to make.
fn calls(world: &World, worker: WorkerId, until: Micros) -> Option<Chance> {
    let mind = world.workers.iter().find(|w| w.id == worker)?.mind.as_ref();
    let left = mind.is_some_and(|mind| mind.call.is_some());
    (left || mind.is_none() || world.now() > until).then_some(Chance::Call { worker, left })
}

fn new_leader(world: &World, last: Term) -> Option<Chance> {
    let node = world.leader()?;
    let term = live(world, node)?.raft.term();
    (term > last).then_some(Chance::Leader { node, term })
}

/// A node that has promised its vote, while another candidate of the same term is asking for it too.
fn asked_twice(world: &World, last: (Term, NodeId)) -> Option<Chance> {
    let candidate = |n: &&Node| n.live.as_ref().is_some_and(|l| l.raft.role() == Role::Candidate);
    if world.nodes.iter().filter(candidate).count() < 2 {
        return None;
    }
    messages(world).find_map(|(from, to, msg)| {
        let Msg::Vote { term, .. } = msg else { return None };
        let voter = live(world, to)?;
        let choice = voter.raft.hard_state().voted_for?;
        let promised = voter.raft.term() == *term && choice != from && choice != to && !voter.is_syncing();
        (promised && last != (*term, to)).then_some(Chance::Voter(*term, to))
    })
}

/// Votes that would count, until the first is stuck, and after that only those for the same candidate in the same term.
fn late_vote(world: &World, stuck: Option<&Stuck>) -> Option<Chance> {
    let stands = |node| live(world, node).filter(|l| l.raft.role() == Role::Candidate).map(|l| l.raft.term());
    if let Some(stuck) = stuck {
        let again = stands(stuck.candidate).is_some_and(|term| term > stuck.term);
        if again || world.now() > stuck.until {
            return Some(Chance::Overdue { stands: again });
        }
    }
    messages(world).find_map(|(voter, candidate, msg)| {
        let Msg::VoteResp { term, granted: true } = *msg else { return None };
        let new = stuck.is_none_or(|s| (s.candidate, s.term) == (candidate, term) && !s.voters.contains(&voter));
        (new && stands(candidate) == Some(term)).then_some(Chance::Vote { voter, candidate, term })
    })
}

/// Raft messages on their way that will arrive.
fn messages(world: &World) -> impl Iterator<Item = (NodeId, NodeId, &Msg)> {
    world.packets().filter_map(|packet| match (packet.from, packet.to, &packet.body) {
        (Addr::Node(from), Addr::Node(to), Body::Raft(msg)) if !packet.lost => Some((from, to, msg)),
        _ => None,
    })
}

fn live(world: &World, node: NodeId) -> Option<&Live> {
    world.nodes.get(usize::from(node))?.live.as_ref()
}

/// Off and on again.
fn flicker(world: &mut World, node: NodeId) {
    world.act(Op::CrashNode { node, torn: false });
    world.act(Op::RestartNode { node });
}

/// Figure 8 of the Raft paper: an entry of an old term reaches a majority, its leader breaks before anything of its own
/// term does, and then somebody wins who never had that entry. It must not have counted as decided.
///
/// `first` writes entries that nobody else hears of. After it `second` does the same, in a newer term. Then `first`
/// comes back and spreads what it has, and at last `second` returns.
#[derive(Default)]
struct Coup {
    stage: Stage,
    first: NodeId,
    second: NodeId,
    /// When to give up on this stage.
    until: Micros,
}

#[derive(Clone, Copy, Default, PartialEq)]
enum Stage {
    /// Until somebody leads.
    #[default]
    Idle,
    /// Until `first` has more entries of its own than fit into one message.
    Hoard,
    /// Until somebody else asks for votes.
    Rival,
    /// Until `second` has written the entry that opens its term.
    Crown,
    /// Until `first` leads again.
    Return,
    /// Until its old entries are on their way to a majority. Of its new term nobody hears.
    Spread,
    /// Until a majority has them.
    Confirm,
    /// Until `second` leads again.
    Overthrow,
}

impl Coup {
    /// `Some(Some(node))`: this stage has got what it wants from `node`. `Some(None)`: it failed.
    fn look(&self, world: &World) -> Option<Option<NodeId>> {
        if self.stage != Stage::Idle && world.now() > self.until {
            return Some(None);
        }
        let leads = |node: NodeId| live(world, node).is_some_and(Live::is_leader);
        let durable = |node: NodeId| world.nodes[usize::from(node)].disk.durable_index();
        let majority = world.nodes.len() / 2 + 1;
        let node = match self.stage {
            Stage::Idle => world.leader(),
            Stage::Hoard => {
                let raft = &live(world, self.first)?.raft;
                let own = durable(self.first).saturating_sub(raft.commit());
                (own >= world.ctx.timing.max_batch as Index).then_some(self.first)
            }
            Stage::Rival => {
                let asks =
                    |n: &&Node| n.live.as_ref().is_some_and(|l| l.raft.role() == Role::Candidate && !l.is_syncing());
                world.nodes.iter().find(asks).map(|n| n.id)
            }
            Stage::Crown => {
                let raft = &live(world, self.second)?.raft;
                (leads(self.second) && durable(self.second) == raft.last_index()).then_some(self.second)
            }
            Stage::Return | Stage::Overthrow => {
                let heir = if self.stage == Stage::Return { self.first } else { self.second };
                let stands = |n: &&Node| {
                    let role = n.live.as_ref().map(|l| l.raft.role());
                    n.id != heir && role.is_some_and(|role| role != Role::Follower)
                };
                let rival = || world.nodes.iter().find(stands).map(|n| n.id);
                if leads(heir) {
                    Some(heir)
                } else {
                    rival()
                }
            }
            Stage::Spread => messages(world).find_map(|(from, to, msg)| {
                let Msg::Append { term, entries, .. } = msg else { return None };
                let old = !entries.is_empty() && entries.iter().all(|e| e.term < *term);
                (old && from == self.first && !world.ctx.net.cuts.contains(&(from, to))).then_some(to)
            }),
            Stage::Confirm => {
                let raft = &live(world, self.first)?.raft;
                let old = raft.entries().iter().rev().find(|e| e.term < raft.term())?.index;
                let copies = raft.progress().iter().filter(|(_, index)| *index >= old).count();
                (copies >= majority).then_some(self.first)
            }
        };
        node.map(Some)
    }

    fn go_on(&mut self, world: &mut World, node: Option<NodeId>) {
        let next = match (self.stage, node) {
            (Stage::Idle, Some(node)) => {
                self.first = node;
                mute(world, node);
                Stage::Hoard
            }
            (Stage::Hoard, Some(_)) => {
                world.act(Op::CrashNode { node: self.first, torn: false });
                world.act(Op::Heal);
                Stage::Rival
            }
            (Stage::Rival, Some(node)) => {
                self.second = node;
                mute(world, node);
                Stage::Crown
            }
            (Stage::Crown, Some(_)) => {
                world.act(Op::CrashNode { node: self.second, torn: false });
                world.act(Op::Heal);
                world.act(Op::RestartNode { node: self.first });
                Stage::Return
            }
            (Stage::Return, Some(node)) if node == self.first => Stage::Spread,
            (Stage::Spread, Some(to)) => {
                world.act(Op::CutLink { from: self.first, to });
                if world.ctx.net.cuts.len() < world.nodes.len() / 2 {
                    return;
                }
                mute(world, self.first);
                Stage::Confirm
            }
            (Stage::Confirm, Some(_)) => {
                world.act(Op::CrashNode { node: self.first, torn: false });
                world.act(Op::Heal);
                world.act(Op::RestartNode { node: self.second });
                Stage::Overthrow
            }
            (Stage::Overthrow, Some(node)) if node == self.second => {
                world.act(Op::RestartNode { node: self.first });
                Stage::Idle
            }
            // Somebody else stands for election.
            (Stage::Return | Stage::Overthrow, Some(node)) => return flicker(world, node),
            (_, None) => {
                world.repair();
                Stage::Idle
            }
        };
        self.stage = next;
        self.until = world.now() + 100 * world.ctx.timing.tick;
    }
}

/// From now on nobody hears `node`.
fn mute(world: &mut World, node: NodeId) {
    for to in 0..world.ctx.nodes {
        if to != node && !world.ctx.net.cuts.contains(&(node, to)) {
            world.act(Op::CutLink { from: node, to });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::TOKEN_BUDGET;
    use kintsugi_core::engine::{Command, Engine, Envelope};
    use std::collections::BTreeMap;

    /// A hunt proves little if its opponents never get to the places where bugs hide.
    #[test]
    fn the_opponents_reach_the_dark_corners() {
        let mut reached = BTreeMap::<String, u32>::new();
        for seed in 1..=200 {
            let (mut world, mut nemesis) = Nemesis::new(seed, None);
            let mut been = BTreeSet::new();
            loop {
                let rival = match &nemesis.aim {
                    Aim::OldEntries(coup) if coup.stage == Stage::Overthrow => Some(coup.second),
                    _ => None,
                };
                let goes_on = nemesis.strike(&mut world);
                let engine = world.latest_engine();
                for run in engine.runs() {
                    let mut seen = |what, yes| yes && been.insert(what);
                    seen("a budget is used up", run.status == RunStatus::Paused);
                    seen("more tokens", run.parent.is_none() && run.token_budget > TOKEN_BUDGET);
                    seen("a signal of another name", run.mailbox.contains_key("note"));
                    seen("an answer about a mail", run.mailbox.keys().any(|name| name.starts_with("resolve:")));
                    let doubt = matches!(run.journal.last().map(|s| &s.state), Some(StepState::InDoubt { .. }));
                    seen("a mail waits for a person", doubt && run.status == RunStatus::Waiting);
                }
                match &nemesis.aim {
                    Aim::Votes(_, (1.., _)) => drop(been.insert("a voter forgets")),
                    Aim::OldEntries(Coup { stage: Stage::Idle, .. }) if rival.is_some() && world.leader() == rival => {
                        been.insert("a coup succeeds");
                    }
                    _ => {}
                }
                if !goes_on || !world.violations().is_empty() {
                    break;
                }
            }
            assert_eq!(world.violations(), [], "seed {seed}");
            if matches!(nemesis.aim, Aim::OldCalls(..)) && world.view().services[2].absorbed > 0 {
                been.insert("a worker meets its own old mail");
            }
            for op in world.ops() {
                match op.op {
                    Op::Delay { us: 0, .. } => drop(been.insert("a vote comes too late")),
                    Op::List { .. } => drop(been.insert("a list of runs")),
                    _ => {}
                }
            }
            let kinds: BTreeSet<_> = world.events().map(|e| e.kind.as_str()).collect();
            been.into_iter().chain(kinds).for_each(|what| *reached.entry(what.into()).or_default() += 1);
        }
        let corners =
            ["a voter forgets", "a coup succeeds", "a vote comes too late", "a worker meets its own old mail"];
        let signals = ["a signal of another name", "a budget is used up", "more tokens", "a list of runs"];
        let people = ["a mail waits for a person", "an answer about a mail"];
        let others = ["takeover", "fenced", "in_doubt", "snapshot", "failed"];
        for what in [&corners[..], &signals, &people, &others].concat() {
            assert!(reached.get(what).is_some_and(|times| *times >= 3), "{what}: {reached:?}");
        }
    }

    #[test]
    fn a_run_that_has_its_answer_is_not_excused() {
        let (world, _) = Nemesis::new(1, None);
        let mut engine = Engine::default();
        let (run, epoch, seq, name) = (1, 1, 0, "mail".to_owned());
        let (kind, input) = (StepKind::AtMostOnce, String::new());
        let poll = || Command::Poll { worker: 1, agents: vec![], lease_ms: 9 };
        let cmds = [
            Command::Submit { key: name.clone(), agent: name.clone(), input: input.clone(), token_budget: 9 },
            poll(),
            Command::StepBegin { run, epoch, seq, name, kind, input },
            // The worker has forgotten what it did.
            poll(),
            Command::AwaitSignal { run, epoch: 2, seq, name: "resolve:0".into(), timeout_ms: None },
        ];
        for (seq, cmd) in (1..).zip(cmds) {
            engine.apply(&Envelope { client: 1, seq, now: 0, cmd });
        }
        let mut waiting = engine.run(run).unwrap().clone();
        waiting.mailbox.insert("note".into(), vec!["no".into()]);
        assert!(world.is_excused(&waiting));
        // Somebody has answered, but nothing woke the run.
        waiting.mailbox.insert("resolve:0:1".into(), vec!["no".into()]);
        assert!(!world.is_excused(&waiting));
    }
}
