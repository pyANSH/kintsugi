//! A universe: its parts, the loop that moves it, and the hands that disturb it.
use crate::agents::{self, sample, sample_input};
use crate::check::settles;
use crate::client::{Client, Errand};
use crate::ctx::{Ctx, Event};
use crate::net::{Addr, Body, Faults, Packet};
use crate::node::Node;
use crate::op::{Micros, Op, Scenario, Service, TimedOp};
use crate::services::{Request, Response, Services};
use crate::story::is_open;
use crate::timing::Timing;
use crate::view::{EventView, ViolationView};
use crate::worker::Worker;
use kintsugi_core::engine::{Engine, Run, RunStatus, StepState};
use kintsugi_core::mutants::Mutants;
use kintsugi_core::raft::Index;
use kintsugi_core::rng::Rng;
use std::sync::Arc;

const WATCH_EVERY: Micros = 500_000;
/// Client 1 does what the ops say. The others bring their own work and look around.
const CLIENTS: u64 = 3;

/// Clones are cheap: long histories are shared, not copied.
#[derive(Clone, Debug)]
pub struct World {
    pub(crate) ctx: Ctx,
    pub(crate) nodes: Vec<Node>,
    pub(crate) workers: Vec<Worker>,
    clients: Vec<Client>,
    pub(crate) services: Services,
    pub(crate) worker_crashes: u64,
    /// What the most advanced node knew when it crashed, to show while nobody knows better.
    remembered: (Index, Arc<Engine>),
    /// Makes up the inputs nobody has given.
    samples: Rng,
    submitted: u64,
    /// `ops` holds everything done so far, then what is still planned.
    scenario: Scenario,
    done: usize,
    /// Violations the story has told.
    reported: usize,
}

impl World {
    pub fn new(mut scenario: Scenario) -> World {
        scenario.nodes = scenario.nodes.clamp(1, 7);
        scenario.ops.sort_by_key(|op| op.at);
        let mutants = scenario.mutants.iter().fold(Mutants::NONE, |set, m| set.with(*m));
        let mut rng = Rng::new(scenario.seed);
        let mut timing = Timing::of(scenario.timing);
        timing.vary(scenario.timing, &mut rng);
        let mut ctx = Ctx::new(timing, mutants, scenario.nodes, &mut rng);
        let services = Services::new(rng.split());
        let nodes = (0..scenario.nodes).map(|id| Node::new(id, &mut rng)).collect();
        let clients = (1..=CLIENTS).map(|id| Client::new(id, scenario.auto_approve, &mut ctx)).collect();
        // Worker 1 can run everything, or some runs might wait for ever. An empty list means the same.
        let mut skills = |id| match agents::names() {
            names if ctx.timing.picky && id > 1 => {
                names.filter(|_| rng.chance(700_000)).map(str::to_owned).collect()
            }
            _ => vec![],
        };
        let workers = (1..=u64::from(scenario.workers)).map(|id| Worker::new(id, skills(id))).collect();
        let mut world = World {
            ctx,
            nodes,
            workers,
            clients,
            services,
            worker_crashes: 0,
            remembered: (0, Arc::default()),
            samples: rng.split(),
            submitted: 0,
            scenario,
            done: 0,
            reported: 0,
        };
        world.begin();
        world
    }

    fn begin(&mut self) {
        let ctx = &mut self.ctx;
        self.nodes.iter_mut().for_each(|n| n.start(ctx));
        self.workers.iter_mut().for_each(|w| w.start(ctx));
        let mut at = ctx.timing.first_submit;
        for _ in 0..self.scenario.load {
            let (agent, input) = sample(&mut self.samples);
            let client = self.ctx.rng.range(2, CLIENTS + 1);
            let errand = self.submission(agent.into(), input);
            self.ctx.after(at, Event::Errand { client, errand });
            at += self.ctx.draw(self.ctx.timing.submit_gap);
        }
        for client in 2..=CLIENTS {
            let first = self.ctx.draw(self.ctx.timing.look);
            self.ctx.after(first, Event::Look { client });
        }
        self.ctx.after(WATCH_EVERY, Event::Watch);
    }

    fn submission(&mut self, agent: String, input: String) -> Errand {
        self.submitted += 1;
        Errand::Submit { key: format!("job-{}", self.submitted), agent, input }
    }

    /// Lets everything happen that happens up to `at`, `at` included.
    pub fn run_until(&mut self, at: Micros) {
        self.run_until_seen(at, |_| None::<()>);
    }

    /// The same, but stops at the first event or op after which `look` sees something, and returns that.
    pub(crate) fn run_until_seen<T>(&mut self, at: Micros, look: impl Fn(&World) -> Option<T>) -> Option<T> {
        loop {
            let event = self.ctx.queue.first_key_value().map(|((at, _), _)| *at);
            let op = self.scenario.ops.get(self.done).map(|op| op.at);
            let first = [event, op].into_iter().flatten().min().filter(|first| *first <= at);
            let Some(first) = first else { break };
            self.ctx.now = self.ctx.now.max(first);
            // At the same time events go first, so that a recorded op replays exactly where it was made.
            if event == Some(first) {
                self.step();
            } else {
                let op = self.scenario.ops[self.done].op.clone();
                self.done += 1;
                self.perform(&op);
            }
            self.report_violations();
            let seen = look(self);
            if seen.is_some() {
                return seen;
            }
        }
        self.ctx.now = self.ctx.now.max(at);
        None
    }

    /// Does something now, and records it.
    pub fn act(&mut self, op: Op) {
        let now = self.ctx.now;
        self.run_until(now);
        self.scenario.ops.insert(self.done, TimedOp { at: now, op });
        self.run_until(now);
    }

    pub fn now(&self) -> Micros {
        self.ctx.now
    }

    /// How long nothing may get done, once nothing is broken any more, before that counts as a violation.
    pub fn patience(&self) -> Micros {
        self.ctx.timing.patience
    }

    /// How long all of the work may take, once nothing is broken any more.
    pub fn bound(&self) -> Micros {
        self.patience() * (10 + self.submitted)
    }

    pub fn violations(&self) -> &[ViolationView] {
        self.ctx.check.violations()
    }

    /// The same history again: `World::new(w.history())`, run up to the same time, is `w`.
    pub fn history(&self) -> Scenario {
        self.scenario.clone()
    }

    /// Everything done to this world so far.
    pub fn ops(&self) -> &[TimedOp] {
        &self.scenario.ops[..self.done]
    }

    /// What the story tells, oldest first. Only the newest events are kept.
    pub fn events(&self) -> impl DoubleEndedIterator<Item = &EventView> {
        self.ctx.story.events.iter().map(|event| &**event)
    }

    /// Plans all that was done in `later`, which has to be this very world after more time: run up to the same time,
    /// this one ends in the same state.
    pub fn retrace(&mut self, later: &World) {
        self.scenario.ops.clone_from(&later.scenario.ops);
    }

    /// Drops what is still planned, so that the future is open.
    pub fn forget_plans(&mut self) {
        self.scenario.ops.truncate(self.done);
    }

    /// Fingerprint of everything that has happened so far.
    pub fn digest(&self) -> u64 {
        self.ctx.story.trace()
    }

    /// Plays what is still planned, repairs everything, and gives the cluster time to finish its work. If it cannot,
    /// that is a violation of `convergence`.
    pub fn settle(&mut self) {
        if let Some(last) = self.scenario.ops.last() {
            self.run_until(last.at);
        }
        self.repair();
        // The watch reports a cluster that is stuck, and one that has not done all of its work within `bound`, so this
        // loop ends.
        while self.violations().is_empty() && !self.is_settled() {
            self.run_until(self.ctx.now + WATCH_EVERY);
        }
        // One last look at the result.
        self.run_until(self.ctx.now + WATCH_EVERY);
    }

    /// Ends all faults that last until somebody ends them, and brings everybody back.
    pub fn repair(&mut self) {
        let mut ops = vec![];
        if !self.ctx.net.cuts.is_empty() {
            ops.push(Op::Heal);
        }
        if self.ctx.net.faults != Faults::default() {
            ops.push(Op::NetFaults { drop_ppm: 0, dup_ppm: 0, slow_ppm: 0 });
        }
        for Node { id: node, live, slow_fsync, .. } in &self.nodes {
            ops.extend(live.is_none().then_some(Op::RestartNode { node: *node }));
            ops.extend(slow_fsync.is_some().then_some(Op::SlowDisk { node: *node, fsync_us: 0 }));
        }
        let down = self.workers.iter().filter(|w| w.mind.is_none());
        ops.extend(down.map(|w| Op::RestartWorker { worker: w.id }));
        ops.into_iter().for_each(|op| self.act(op));
    }

    /// Nothing is broken, nothing is left to do, and all nodes agree.
    pub fn is_settled(&self) -> bool {
        let Some(first) = self.nodes[0].live.as_ref() else { return false };
        self.is_calm()
            && self.scenario.ops.len() == self.done
            && first.applied >= self.ctx.check.newest()
            && self.left().is_none()
            && self
                .nodes
                .iter()
                .all(|n| n.live.as_ref().is_some_and(|l| l.applied == first.applied && l.digest() == first.digest()))
    }

    /// What the cluster still owes somebody, in words. `None`: it has a leader, and all that was asked for is done.
    pub fn left(&self) -> Option<String> {
        if self.leader().is_none() {
            return Some("nobody leads".into());
        }
        if (self.ctx.jobs.len() as u64) < self.submitted {
            return Some("not every submission has an answer".into());
        }
        let run = self.latest_engine().runs().find(|run| is_open(run) && !self.is_excused(run))?;
        Some(format!("run {} is not over", run.id))
    }

    // ------------------------------------------------------------------------------------------ events

    fn step(&mut self) {
        let Some(((_, id), event)) = self.ctx.queue.pop_first() else { return };
        self.ctx.story.mix(self.ctx.now);
        self.ctx.story.mix(id);
        let ctx = &mut self.ctx;
        match event {
            Event::Deliver(packet) => self.deliver(packet),
            Event::Depart { from, to, body } => ctx.send(Addr::Service(from), to, body),
            Event::Tick { node, start } => self.tick_node(node, start),
            Event::DiskDone { node, start } => self.disk_done(node, start),
            Event::Resend { owner: Addr::Client(id), tries, .. } => {
                self.clients[id as usize - 1].on_resend(ctx, tries);
            }
            Event::Resend { owner: Addr::Worker(id), .. }
            | Event::Alarm { worker: id, .. }
            | Event::Beat { worker: id, .. } => self.workers[id as usize - 1].on_event(ctx, event),
            Event::Resend { .. } => {}
            Event::Wake { worker } => {
                if self.workers[worker as usize - 1].wake(ctx) {
                    ctx.story.woke(ctx.now, worker);
                }
            }
            Event::Errand { client, errand } => self.clients[client as usize - 1].add(ctx, errand),
            Event::Look { client } => self.clients[client as usize - 1].look(ctx),
            Event::Watch => self.watch(),
        }
    }

    fn deliver(&mut self, packet: Arc<Packet>) {
        if packet.lost {
            return;
        }
        match packet.to {
            Addr::Node(id) => {
                let Packet { from, body, .. } = Arc::unwrap_or_clone(packet);
                self.deliver_to_node(id, from, body);
            }
            Addr::Worker(id) => self.workers[id as usize - 1].on_event(&mut self.ctx, Event::Deliver(packet)),
            Addr::Client(id) => {
                if let Body::Told { seq, told, .. } = Arc::unwrap_or_clone(packet).body {
                    self.clients[id as usize - 1].on_told(&mut self.ctx, seq, told);
                }
            }
            Addr::Service(service) => self.serve(service, &packet),
        }
    }

    fn serve(&mut self, service: Service, packet: &Packet) {
        let Body::Call { ticket, request } = &packet.body else { return };
        let ctx = &mut self.ctx;
        let known = self.services.effects().len();
        let Response { answer, latency } = self.services.call(ctx.now, request);
        if let Request::Step(call) = &**request {
            ctx.story.answered(call, &answer);
        }
        for effect in &self.services.effects()[known..] {
            ctx.story.happened(effect);
        }
        ctx.check.services(ctx.now, &self.services);
        let body = Body::Result { ticket: *ticket, answer };
        ctx.after(ctx.timing.thinking(latency), Event::Depart { from: service, to: packet.from, body });
    }

    fn report_violations(&mut self) {
        let ctx = &mut self.ctx;
        for violation in &ctx.check.violations()[self.reported..] {
            ctx.story.violated(ctx.now, violation);
        }
        self.reported = ctx.check.violations().len();
    }

    // --------------------------------------------------------------------------------------------- ops

    fn perform(&mut self, op: &Op) {
        let ctx = &mut self.ctx;
        let now = ctx.now;
        let changed = match op {
            Op::CrashNode { node, torn } => {
                let Some(live) = self.nodes.get_mut(usize::from(*node)).and_then(|n| n.crash(now, *torn)) else {
                    return;
                };
                if live.applied > self.remembered.0 {
                    self.remembered = (live.applied, live.engine);
                }
                // What was only promised, not written, shows now.
                self.check_copies(0);
                true
            }
            Op::RestartNode { node } => match self.nodes.get_mut(usize::from(*node)) {
                Some(node) if node.live.is_none() => {
                    node.start(ctx);
                    true
                }
                _ => false,
            },
            Op::Partition { groups } => {
                ctx.net.partition(ctx.nodes, groups);
                true
            }
            Op::CutLink { from, to } => {
                let real = from != to && *from.max(to) < ctx.nodes;
                real && ctx.net.cuts.insert((*from, *to))
            }
            Op::Heal => {
                let any = !ctx.net.cuts.is_empty();
                ctx.net.cuts.clear();
                any
            }
            Op::Delay { from, to, us } => ctx.delay(Addr::Node(*from), Addr::Node(*to), *us),
            Op::NetFaults { drop_ppm, dup_ppm, slow_ppm } => {
                let faults = Faults { drop_ppm: *drop_ppm, dup_ppm: *dup_ppm, slow_ppm: *slow_ppm };
                std::mem::replace(&mut ctx.net.faults, faults) != faults
            }
            Op::SlowDisk { node, fsync_us } => self.nodes.get_mut(usize::from(*node)).is_some_and(|node| {
                let slow = (*fsync_us > 0).then_some(*fsync_us);
                std::mem::replace(&mut node.slow_fsync, slow) != slow
            }),
            Op::SkewClock { node, ms } => self
                .nodes
                .get_mut(usize::from(*node))
                .is_some_and(|node| std::mem::replace(&mut node.skew_ms, *ms) != *ms),
            Op::CrashWorker { worker } => {
                let crashed = find(&mut self.workers, *worker).is_some_and(|w| w.crash());
                self.worker_crashes += u64::from(crashed);
                crashed
            }
            Op::RestartWorker { worker } => match find(&mut self.workers, *worker) {
                Some(worker) if worker.mind.is_none() => {
                    worker.start(ctx);
                    true
                }
                _ => false,
            },
            Op::PauseWorker { worker: id, us } => match find(&mut self.workers, *id) {
                Some(worker) if worker.mind.is_some() => {
                    let until = now.saturating_add(*us);
                    worker.paused_until = worker.paused_until.max(Some(until));
                    ctx.after(*us, Event::Wake { worker: *id });
                    true
                }
                _ => false,
            },
            Op::ServiceDown { service, us } => {
                self.services.take_down(*service, now.saturating_add(*us));
                true
            }
            Op::Submit { agent, input } => {
                // Nobody wants to type JSON: without an input, somebody walks in with a likely one.
                let mut made_up = || sample_input(agent, &mut self.samples).unwrap_or_default();
                let input = if input.is_empty() { made_up() } else { input.clone() };
                let errand = self.submission(agent.clone(), input);
                self.clients[0].add(&mut self.ctx, errand);
                return;
            }
            Op::Signal { run, name, payload } => {
                let errand = Errand::Signal { run: *run, name: name.clone(), payload: payload.clone() };
                return self.clients[0].add(ctx, errand);
            }
            Op::Cancel { run } => return self.clients[0].add(ctx, Errand::Cancel { run: *run }),
            Op::Budget { tokens } => std::mem::replace(&mut ctx.token_budget, *tokens) != *tokens,
            Op::List { limit } => return self.clients[0].add(ctx, Errand::list(*limit)),
            Op::AskPeople => !std::mem::replace(&mut ctx.ask_people, true),
            Op::LookUp { run } => {
                let engine = self.latest_engine().clone();
                let answer = Errand::look_up(now, &engine, &mut self.services, *run);
                answer.into_iter().for_each(|answer| self.clients[0].add(&mut self.ctx, answer));
                return;
            }
        };
        if changed {
            self.ctx.story.op(now, op);
            // It may be over before the next watch.
            self.ctx.check.disturbed(now);
        }
    }

    // ------------------------------------------------------------------------------------- the big picture

    /// The state of the most advanced replica that anybody can still ask.
    pub(crate) fn latest_engine(&self) -> &Arc<Engine> {
        self.latest().1
    }

    /// The same, and the last entry it has seen.
    fn latest(&self) -> (Index, &Arc<Engine>) {
        let live = self.nodes.iter().filter_map(|n| n.live.as_ref()).max_by_key(|l| l.applied);
        match live {
            Some(live) if live.applied >= self.remembered.0 => (live.applied, &live.engine),
            _ => (self.remembered.0, &self.remembered.1),
        }
    }

    /// Nobody is down and nothing is cut, slow or lossy.
    pub(crate) fn is_calm(&self) -> bool {
        let net = &self.ctx.net;
        net.cuts.is_empty()
            && net.faults == Faults::default()
            && self.nodes.iter().all(|n| n.live.is_some() && n.slow_fsync.is_none())
            && self.workers.iter().all(|w| w.mind.is_some() && w.paused_until.is_none())
            && self.are_services_up()
    }

    fn are_services_up(&self) -> bool {
        ![Service::Model, Service::Bank, Service::Mail].into_iter().any(|s| self.services.is_down(s, self.ctx.now))
    }

    /// Whatever is broken, the work has to go on: a majority is up, with good disks and nothing cut between any two of
    /// them, and somebody is there to work.
    pub(crate) fn can_go_on(&self) -> bool {
        let net = &self.ctx.net;
        let fit = |n: &&Node| n.live.is_some() && n.slow_fsync.is_none();
        let hears = |a: &Node, b: &Node| !net.cuts.contains(&(a.id, b.id)) && !net.cuts.contains(&(b.id, a.id));
        let is_whole = |group: &[&Node]| group.iter().all(|a| group.iter().all(|b| hears(a, b)));
        let has_majority = self.nodes.iter().filter(fit).any(|center| {
            let group: Vec<&Node> = self.nodes.iter().filter(fit).filter(|n| hears(center, n)).collect();
            group.len() > self.nodes.len() / 2 && is_whole(&group)
        });
        has_majority
            && net.faults == Faults::default()
            && self.are_services_up()
            && (self.workers.is_empty() || self.workers.iter().any(Worker::takes_anything))
    }

    /// Some runs wait for a person who may never come, or have nobody to work on them.
    pub(crate) fn is_excused(&self, run: &Run) -> bool {
        let last = run.journal.last().map(|s| &s.state);
        let in_doubt = matches!(last, Some(StepState::InDoubt { .. }));
        let answered = run.mailbox.keys().any(|name| settles(name));
        self.workers.is_empty()
            || run.status == RunStatus::Paused
            || run.status == RunStatus::Waiting && in_doubt && !answered
            || !self.scenario.auto_approve && matches!(last, Some(StepState::AwaitingSignal { .. }))
    }

    fn watch(&mut self) {
        self.ctx.after(WATCH_EVERY, Event::Watch);
        let (now, patience) = (self.ctx.now, self.patience());
        if self.is_calm() {
            let live = || self.nodes.iter().filter_map(|n| n.live.as_ref().map(|live| (n.id, live)));
            let applied: Vec<_> = live().map(|(id, live)| (id, live.applied)).collect();
            for (id, live) in live() {
                self.ctx.check.digest(now, id, live.applied, live.digest());
            }
            self.ctx.check.complete(now, patience, &applied);
        } else {
            self.ctx.check.incomplete(now);
        }
        if self.can_go_on() {
            let (bound, left) = (self.bound(), self.left());
            self.ctx.check.moving(now, patience, bound, left);
        } else {
            self.ctx.check.disturbed(now);
        }
        let (index, engine) = self.latest();
        let engine = engine.clone();
        self.ctx.check.sweep(now, index, &engine);
        self.ctx.check.kept(now, &engine);
    }
}

fn find(workers: &mut [Worker], id: u64) -> Option<&mut Worker> {
    workers.iter_mut().find(|w| w.id == id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::op::Pace;

    fn world(load: u32) -> World {
        let (timing, mutants, ops) = (Pace::Fast, vec![], vec![]);
        World::new(Scenario { seed: 1, nodes: 3, workers: 2, load, auto_approve: true, timing, mutants, ops })
    }

    /// From its next start on no node ever stands for election.
    fn never_elect(world: &mut World) {
        world.ctx.timing.election_ticks = 1_000_000;
        (0..3).for_each(|node| world.act(Op::CrashNode { node, torn: false }));
    }

    fn first_text(world: &World) -> Option<&str> {
        world.violations().first().map(|v| v.text.as_str())
    }

    #[test]
    fn a_cluster_that_never_has_a_leader_is_stuck() {
        for down in [0, 1] {
            let mut world = world(3);
            never_elect(&mut world);
            (down..3).for_each(|node| world.act(Op::RestartNode { node }));
            world.run_until(2 * world.patience());
            assert_eq!(first_text(&world), Some("nothing is in the way any more, but nobody leads"), "{down}");
        }
    }

    #[test]
    fn a_submission_without_an_answer_is_not_forgotten() {
        let mut world = world(0);
        world.run_until(1_000_000);
        assert_eq!(world.left(), None);
        world.submitted += 1;
        world.run_until(2 * world.patience());
        assert_eq!(first_text(&world), Some("nothing is in the way any more, but not every submission has an answer"));
    }

    #[test]
    fn a_minority_that_stays_down_is_no_excuse() {
        let mut world = world(6);
        world.act(Op::CrashNode { node: 0, torn: false });
        world.act(Op::CrashWorker { worker: 2 });
        assert!(world.can_go_on() && !world.is_calm());
        world.run_until(world.patience());
        assert_eq!((world.left(), world.violations()), (None, &[][..]));
        world.act(Op::CutLink { from: 1, to: 2 });
        assert!(!world.can_go_on());
        world.act(Op::RestartNode { node: 0 });
        // Bowl 1 hears both, but there is no majority in which all hear each other.
        assert!(world.can_go_on());
        world.act(Op::CutLink { from: 2, to: 0 });
        world.act(Op::CrashWorker { worker: 1 });
        assert!(!world.can_go_on());
    }

    /// The rule has to be right about the correct build too, whichever links stay cut. `SEEDS=3000` for more.
    #[test]
    fn work_goes_on_while_a_minority_is_down_and_links_are_cut() {
        let seeds: u64 = std::env::var("SEEDS").map_or(60, |n| n.parse().unwrap());
        let mut held_back = 0;
        for seed in 1..=seeds {
            let mut rng = Rng::new(seed);
            let nodes = [3, 5, 7][rng.range(0, 3) as usize];
            let mut world = World::new(Scenario { seed, nodes, load: 8, ..world(0).history() });
            world.run_until(rng.range(0, 1_500_000));
            for _ in 0..rng.range(1, 7) {
                let mut node = || rng.range(0, nodes.into()) as u8;
                let (from, to) = (node(), node());
                let crash = rng.chance(300_000);
                let op = if crash { Op::CrashNode { node: from, torn: true } } else { Op::CutLink { from, to } };
                let before = world.clone();
                world.act(op);
                if !world.can_go_on() {
                    world = before;
                }
            }
            held_back += u32::from(!world.is_calm());
            world.run_until(world.now() + 2 * world.patience());
            assert_eq!(world.violations(), [], "seed {seed}");
            assert_eq!(world.left(), None, "seed {seed}");
        }
        assert!(u64::from(held_back) > seeds / 2);
    }
}
