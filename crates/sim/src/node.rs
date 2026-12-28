//! A node: hosts Raft and the engine as `raft/mod.rs` and `engine/mod.rs` ask of a host.
use crate::ctx::{Ctx, Event};
use crate::disk::Disk;
use crate::net::{Addr, Ask, Body, Told};
use crate::op::Micros;
use crate::world::World;
use kintsugi_core::engine::{ClientId, Command, Engine, Envelope, HostClock, Millis, Reply};
#[cfg(feature = "mutants")]
use kintsugi_core::mutants::Mutant;
use kintsugi_core::raft::{Config, Entry, Index, Msg, NodeId, Payload, Raft, Ready, Role, Snapshot, Term, Work};
use kintsugi_core::rng::Rng;
use std::collections::BTreeMap;
use std::sync::Arc;

/// What the clocks show when the universe begins, so that a slow one has room below.
const CLOCK_START: Millis = 1_000_000_000_000;

#[derive(Clone, Debug)]
pub struct Node {
    pub id: NodeId,
    pub disk: Disk,
    /// Everything a power cut takes.
    pub live: Option<Live>,
    starts: u32,
    pub crashes: u32,
    pub down_since: Micros,
    /// Start of the log when it was last seen.
    first_index: Index,
    pub skew_ms: i64,
    /// Set while the disk is slow.
    pub slow_fsync: Option<Micros>,
    /// For fsync times and torn writes.
    rng: Rng,
    seed: u64,
}

#[derive(Clone, Debug)]
pub struct Live {
    pub raft: Raft,
    /// Shared with checkpoints of the universe until the next entry is applied.
    pub engine: Arc<Engine>,
    /// Last index the engine has seen.
    pub applied: Index,
    /// The state's digest at the index it was last taken.
    digest: (Index, u64),
    job: Option<Job>,
    /// Requests by the index of their entry.
    waiting: BTreeMap<Index, (Term, Caller)>,
    reads: BTreeMap<u64, Read>,
    last_read: u64,
    /// The `Tick` proposed last.
    tick: Option<(Term, Index)>,
    clock: HostClock,
}

/// The one thing the disk is busy with.
#[derive(Clone, Debug)]
enum Job {
    Store(Box<Ready>),
    Compact(Box<Snapshot>),
}

#[derive(Clone, Copy, Debug)]
struct Caller {
    addr: Addr,
    client: ClientId,
    seq: u64,
}

#[derive(Clone, Debug)]
struct Read {
    caller: Caller,
    ask: Arc<Ask>,
    /// The newest term with a leader when it arrived.
    newest: Term,
    /// Known once a majority has confirmed the leader.
    index: Option<Index>,
}

impl Live {
    fn new(raft: Raft, engine: Engine, applied: Index) -> Live {
        Live {
            raft,
            engine: Arc::new(engine),
            applied,
            digest: (Index::MAX, 0),
            job: None,
            waiting: BTreeMap::new(),
            reads: BTreeMap::new(),
            last_read: 0,
            tick: None,
            clock: HostClock::default(),
        }
    }

    pub fn is_leader(&self) -> bool {
        self.raft.role() == Role::Leader
    }

    pub fn is_syncing(&self) -> bool {
        self.job.is_some()
    }

    pub fn digest(&self) -> u64 {
        match self.digest {
            (at, digest) if at == self.applied => digest,
            _ => self.engine.digest(),
        }
    }

    /// Engine time for a new entry.
    fn stamp(&mut self, (wall, steady): (Millis, Millis)) -> Millis {
        self.clock.now(wall, steady, self.engine.clock())
    }

    /// The answer to a poll that finds nothing, which is most of them. It changes nothing, so it need not go
    /// through the log. A poll by a worker that still holds a run does change something.
    fn nothing_to_do(&self, cmd: &Command) -> bool {
        let Command::Poll { worker, agents, .. } = cmd else { return false };
        let can_run = |agent: &str| agents.is_empty() || agents.iter().any(|a| a == agent);
        self.engine.leased_by(*worker).is_none() && !self.engine.ready().any(|(agent, _)| can_run(agent))
    }
}

impl Node {
    pub fn new(id: NodeId, rng: &mut Rng) -> Node {
        Node {
            id,
            disk: Disk::default(),
            live: None,
            starts: 0,
            crashes: 0,
            down_since: 0,
            first_index: 1,
            skew_ms: 0,
            slow_fsync: None,
            rng: rng.split(),
            seed: rng.next_u64(),
        }
    }

    pub fn start(&mut self, ctx: &mut Ctx) {
        if self.live.is_some() {
            return;
        }
        self.starts += 1;
        let durable = self.disk.recover();
        // A torn write may have left entries behind that nobody has seen on a disk yet.
        let before = durable.snapshot.as_ref().map_or(0, |s| s.last_term);
        ctx.check.written(ctx.now, self.id, &durable.entries, Some(before));
        let config = Config {
            id: self.id,
            voters: (0..ctx.nodes).collect(),
            election_ticks: ctx.timing.election_ticks,
            heartbeat_ticks: ctx.timing.heartbeat_ticks,
            max_batch: ctx.timing.max_batch,
            seed: self.seed ^ u64::from(self.starts),
            mutants: ctx.mutants,
        };
        let (engine, applied) = match &durable.snapshot {
            Some(snapshot) => (snapshot.engine.clone(), snapshot.last_index),
            None => (Engine::with_mutants(ctx.mutants), 0),
        };
        self.live = Some(Live::new(Raft::new(config, durable), engine, applied));
        let first_tick = self.rng.range(1, ctx.timing.tick);
        ctx.after(first_tick, Event::Tick { node: self.id, start: self.starts });
    }

    /// Returns the engine as it was, for the view.
    pub fn crash(&mut self, now: Micros, torn: bool) -> Option<Live> {
        let live = self.live.take()?;
        self.crashes += 1;
        self.down_since = now;
        self.disk.crash(torn, &mut self.rng);
        Some(live)
    }

    /// The node in this life of its, if it is still that one.
    fn in_life(&mut self, start: u32) -> Option<&mut Live> {
        self.live.as_mut().filter(|_| start == self.starts)
    }

    /// The time of day as this node believes it is, and a clock that nobody sets.
    fn clock(&self, now: Micros) -> (Millis, Millis) {
        ((CLOCK_START + now / 1_000).saturating_add_signed(self.skew_ms), now / 1_000)
    }

    /// Engine time as this node would stamp it now. The engine's own clock stands still between two entries.
    pub fn engine_time(&self, now: Micros) -> Option<Millis> {
        let live = self.live.as_ref()?;
        let ((wall, steady), mut clock) = (self.clock(now), live.clock);
        Some(clock.now(wall, steady, live.engine.clock()))
    }

    /// Starts to write. `World::disk_done` hears when it is on the disk.
    fn write(&mut self, ctx: &mut Ctx, job: Job) {
        let Some(live) = &mut self.live else { return };
        match &job {
            Job::Store(ready) => self.disk.write(ready.writes().expect("only what has to be written is a job")),
            Job::Compact(snapshot) => self.disk.compact(Snapshot::clone(snapshot)),
        }
        live.job = Some(job);
        let took = match self.slow_fsync {
            Some(us) => self.rng.range(us / 2, us.saturating_add(us / 2)),
            None => self.rng.range(ctx.timing.fsync.0, ctx.timing.fsync.1),
        };
        ctx.after(took, Event::DiskDone { node: self.id, start: self.starts });
    }

    fn on_ask(&mut self, ctx: &mut Ctx, caller: Caller, ask: Arc<Ask>) {
        let clock = self.clock(ctx.now);
        let Some(live) = &mut self.live else { return };
        let outcome = match &*ask {
            Ask::Do(cmd) if live.is_leader() && live.nothing_to_do(cmd) => {
                let nothing = Told::Done(Reply::Assigned(None));
                return caller.tell(ctx, self.id, nothing);
            }
            Ask::Do(cmd) => {
                let now = live.stamp(clock);
                let env = Envelope { client: caller.client, seq: caller.seq, now, cmd: cmd.clone() };
                live.raft.propose(env).map(|(term, index)| {
                    live.waiting.insert(index, (term, caller));
                })
            }
            Ask::See(_) => {
                live.last_read += 1;
                live.raft.read_index(live.last_read).map(|()| {
                    let newest = ctx.check.newest_term();
                    live.reads.insert(live.last_read, Read { caller, ask, newest, index: None });
                })
            }
        };
        if let Err(e) = outcome {
            caller.tell(ctx, self.id, Told::NotLeader(e.leader));
        }
    }

    fn on_tick(&mut self, now: Micros) {
        let clock = self.clock(now);
        let Some(live) = &mut self.live else { return };
        live.raft.tick();
        let term = live.raft.term();
        if !live.is_leader() || live.tick.is_some_and(|(t, index)| t == term && index > live.applied) {
            return;
        }
        let now = live.stamp(clock);
        if live.engine.next_deadline().is_some_and(|at| at <= now) {
            let tick = Envelope { client: 0, seq: 0, now, cmd: Command::Tick };
            live.tick = live.raft.propose(tick).ok();
        }
    }

    fn apply(&mut self, ctx: &mut Ctx, entry: &Entry) {
        let clock = self.clock(ctx.now);
        let Some(live) = &mut self.live else { return };
        let first = ctx.check.is_news(entry.index);
        let mut told = None;
        if let Payload::Cmd(env) = &entry.payload {
            let repeated = live.engine.session_reply(env.client, env.seq).is_some();
            let reply = Arc::make_mut(&mut live.engine).apply(env);
            if first {
                ctx.check.applied(ctx.now, env, &reply, &live.engine);
                if !repeated {
                    ctx.story.applied(ctx.now, env, &reply, &live.engine);
                }
            }
            told = Some(reply);
        }
        live.applied = entry.index;
        live.stamp(clock);
        if entry.index.is_multiple_of(ctx.timing.digest_every) {
            self.compare(ctx);
        }
        let Some(live) = &mut self.live else { return };
        if let (Some((term, caller)), Some(reply)) = (live.waiting.remove(&entry.index), told) {
            // Another term's entry took the place of the caller's. It has to ask again.
            if term == entry.term {
                caller.tell(ctx, self.id, Told::Done(reply));
            }
        }
    }

    /// Checks this replica against the others at the same index.
    fn compare(&mut self, ctx: &mut Ctx) {
        let Some(live) = &mut self.live else { return };
        live.digest = (live.applied, live.engine.digest());
        ctx.story.mix(live.digest.1);
        ctx.check.digest(ctx.now, self.id, live.applied, live.digest.1);
    }

    fn answer_reads(&mut self, ctx: &mut Ctx) {
        let Some(live) = &mut self.live else { return };
        let applied = live.applied;
        let due = |read: &Read| read.index.is_some_and(|index| index <= applied);
        let ids: Vec<u64> = live.reads.iter().filter(|(_, r)| due(r)).map(|(id, _)| *id).collect();
        for Read { caller, ask, .. } in ids.iter().filter_map(|id| live.reads.remove(id)) {
            if let Ask::See(query) = &*ask {
                caller.tell(ctx, self.id, Told::Seen(live.engine.query(query)));
            }
        }
    }
}

impl Caller {
    fn tell(self, ctx: &mut Ctx, node: NodeId, told: Told) {
        ctx.send(Addr::Node(node), self.addr, Body::Told { client: self.client, seq: self.seq, told });
    }
}

/// The host loop. It belongs to the world because the checks look at all disks at once.
impl World {
    pub(crate) fn deliver_to_node(&mut self, id: NodeId, from: Addr, body: Body) {
        let node = &mut self.nodes[usize::from(id)];
        let Some(live) = &mut node.live else { return };
        match (from, body) {
            (Addr::Node(peer), Body::Raft(msg)) => live.raft.step(peer, msg),
            (addr, Body::Ask { client, seq, ask }) => {
                node.on_ask(&mut self.ctx, Caller { addr, client, seq }, ask);
            }
            _ => return,
        }
        self.pump(id);
    }

    pub(crate) fn tick_node(&mut self, id: NodeId, start: u32) {
        let node = &mut self.nodes[usize::from(id)];
        if node.in_life(start).is_some() {
            node.on_tick(self.ctx.now);
            self.ctx.after(self.ctx.timing.tick, Event::Tick { node: id, start });
            self.pump(id);
        }
    }

    pub(crate) fn disk_done(&mut self, id: NodeId, start: u32) {
        let node = &mut self.nodes[usize::from(id)];
        let Some(job) = node.in_life(start).and_then(|live| live.job.take()) else { return };
        let old_end = node.disk.durable_index();
        // One job at a time, so all that was written belongs to it.
        node.disk.sync();
        match job {
            Job::Store(ready) => {
                let entries = ready.writes().map_or(&[][..], |writes| &writes.entries);
                if let Some(first) = entries.first().map(|e| e.index) {
                    let before = node.disk.term_at(first - 1);
                    self.ctx.check.written(self.ctx.now, id, entries, before);
                    if first <= old_end {
                        self.check_copies(first);
                    }
                }
                self.finish(id, ready.written());
            }
            Job::Compact(snapshot) => {
                self.ctx.story.compacted(self.ctx.now, id, snapshot.last_index);
                if let Some(live) = &mut node.live {
                    live.raft.compact(*snapshot);
                    node.first_index = live.raft.first_index();
                }
                let oldest = self.nodes.iter().map(|n| n.first_index).min().unwrap_or(0);
                self.ctx.check.forget(oldest);
            }
        }
        self.pump(id);
    }

    /// Does what Raft asks for until it has nothing more to say or the disk is busy.
    fn pump(&mut self, id: NodeId) {
        loop {
            let node = &mut self.nodes[usize::from(id)];
            let Some(live) = node.live.as_mut().filter(|live| live.job.is_none()) else { break };
            if !live.raft.has_ready() {
                let Some(snapshot) = snapshot_due(live, self.ctx.timing.compact_after) else { break };
                node.write(&mut self.ctx, Job::Compact(Box::new(snapshot)));
                break;
            }
            let ready = live.raft.ready();
            #[cfg(feature = "mutants")]
            let ready = self.ack_before_fsync(id, ready);
            if ready.writes().is_some() {
                self.nodes[usize::from(id)].write(&mut self.ctx, Job::Store(Box::new(ready)));
                break;
            }
            self.finish(id, ready.written());
        }
        self.watch_leader(id);
    }

    #[cfg(feature = "mutants")]
    fn ack_before_fsync(&mut self, id: NodeId, mut ready: Ready) -> Ready {
        if self.ctx.mutants.has(Mutant::AckBeforeFsync) && ready.writes().is_some() {
            self.send_all(id, ready.messages_before_the_fsync());
        }
        ready
    }

    fn send_all(&mut self, id: NodeId, messages: Vec<(NodeId, Msg)>) {
        for (to, msg) in messages {
            self.ctx.send(Addr::Node(id), Addr::Node(to), Body::Raft(msg));
        }
    }

    /// Everything that had to wait for the disk.
    fn finish(&mut self, id: NodeId, work: Work) {
        self.send_all(id, work.messages);
        let term = self.nodes[usize::from(id)].live.as_ref().map_or(0, |live| live.raft.term());
        for entry in &work.committed {
            if self.ctx.check.decided(self.ctx.now, id, term, entry) {
                self.check_copies(entry.index);
            }
        }
        let (node, ctx) = (&mut self.nodes[usize::from(id)], &mut self.ctx);
        if let (Some(snapshot), Some(live)) = (work.snapshot, &mut node.live) {
            live.engine = Arc::new(snapshot.engine);
            live.applied = snapshot.last_index;
            live.waiting = live.waiting.split_off(&(live.applied + 1));
            ctx.story.restored(ctx.now, id, live.applied);
            if live.applied.is_multiple_of(ctx.timing.digest_every) {
                node.compare(ctx);
            }
        }
        for entry in &work.committed {
            node.apply(ctx, entry);
        }
        let Some(live) = &mut node.live else { return };
        for (read, index) in work.reads {
            if let Some(read) = live.reads.get_mut(&read) {
                read.index = Some(index);
                ctx.check.confirmed(ctx.now, id, live.raft.term(), read.newest);
            }
        }
        for read in work.dropped_reads {
            if let Some(read) = live.reads.remove(&read) {
                read.caller.tell(ctx, id, Told::NotLeader(live.raft.leader()));
            }
        }
        live.raft.advance();
        node.answer_reads(ctx);
    }

    /// Every decided entry from `first` on has to be on a majority of disks, powered or not.
    pub(crate) fn check_copies(&mut self, first: Index) {
        let World { nodes, ctx, .. } = self;
        ctx.check.copies(ctx.now, first, |index, term| nodes.iter().filter(|n| n.disk.holds(index, term)).count());
    }

    fn watch_leader(&mut self, id: NodeId) {
        let World { nodes, ctx, .. } = self;
        let Some(live) = nodes[usize::from(id)].live.as_ref().filter(|live| live.is_leader()) else { return };
        if ctx.check.leads(ctx.now, id, &live.raft) {
            ctx.story.elected(ctx.now, id, live.raft.term());
        }
    }
}

fn snapshot_due(live: &Live, every: Index) -> Option<Snapshot> {
    if live.applied + 1 < live.raft.first_index() + every {
        return None;
    }
    let last_term = live.raft.term_at(live.applied)?;
    Some(Snapshot { last_index: live.applied, last_term, engine: live.engine.for_snapshot() })
}
