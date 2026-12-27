//! A universe: its parts, the loop that moves it, and the hands that disturb it.
use crate::agents::{self, sample, sample_input};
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
use kintsugi_core::engine::{Engine, Run, RunId, RunStatus, StepState};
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
        // The watch reports a cluster that is stuck, and every unfinished run is a bounded number of steps
        // away from its end, so this loop ends.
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
            && self.ctx.jobs.len() as u64 == self.submitted
            && !first.engine.runs().any(|run| is_open(run) && !self.is_excused(run))
            && self
                .nodes
                .iter()
                .all(|n| n.live.as_ref().is_some_and(|l| l.applied == first.applied && l.digest() == first.digest()))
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
        let live = self.nodes.iter().filter_map(|n| n.live.as_ref()).max_by_key(|l| l.applied);
        match live {
            Some(live) if live.applied >= self.remembered.0 => &live.engine,
            _ => &self.remembered.1,
        }
    }

    /// Nobody is down and nothing is cut, slow or lossy.
    fn is_calm(&self) -> bool {
        let net = &self.ctx.net;
        net.cuts.is_empty()
            && net.faults == Faults::default()
            && self.nodes.iter().all(|n| n.live.is_some() && n.slow_fsync.is_none())
            && self.workers.iter().all(|w| w.mind.is_some() && w.paused_until.is_none())
            && ![Service::Model, Service::Bank, Service::Mail]
                .into_iter()
                .any(|s| self.services.is_down(s, self.ctx.now))
    }

    /// Some runs wait for a person who may never come, or have nobody to work on them.
    fn is_excused(&self, run: &Run) -> bool {
        let last = run.journal.last().map(|s| &s.state);
        self.workers.is_empty()
            || run.status == RunStatus::Paused
            || !self.scenario.auto_approve && matches!(last, Some(StepState::AwaitingSignal { .. }))
    }

    fn watch(&mut self) {
        self.ctx.after(WATCH_EVERY, Event::Watch);
        if !self.is_calm() {
            return self.ctx.check.disturbed(self.ctx.now);
        }
        for (id, live) in self.nodes.iter().filter_map(|n| n.live.as_ref().map(|live| (n.id, live))) {
            self.ctx.check.digest(self.ctx.now, id, live.applied, live.digest());
        }
        let stuck: Option<RunId> =
            self.latest_engine().runs().find(|run| is_open(run) && !self.is_excused(run)).map(|run| run.id);
        let applied: Vec<_> =
            self.nodes.iter().filter_map(|n| n.live.as_ref().map(|live| (n.id, live.applied))).collect();
        self.ctx.check.calm(self.ctx.now, self.ctx.timing.patience, &applied, stuck);
        let engine = self.latest_engine().clone();
        self.ctx.check.kept(self.ctx.now, &engine);
    }
}

fn find(workers: &mut [Worker], id: u64) -> Option<&mut Worker> {
    workers.iter_mut().find(|w| w.id == id)
}
