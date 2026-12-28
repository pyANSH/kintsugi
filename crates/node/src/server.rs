//! One node of the cluster.
//!
//! A single task owns Raft, the engine and the disk, and nothing else touches them: everybody else sends it an
//! `Input` and waits for the answer. Whatever piles up while it writes shares the next fsync.
//!
//! | route | does |
//! |---|---|
//! | `POST /v1/call` | a [`Call`]: puts a command in the log and answers with the engine's `Reply` |
//! | `POST /v1/query` | a `Query`, linearizable, answered with a `QueryReply`. A long list of runs ends early: ask for the rest with `before` |
//! | `GET /v1/status` | this node's own [`Status`], whether or not it leads. With `?digest=true` also a digest of its state, which takes time |
//! | `GET /v1/live` | the whole cluster as a stream of `View`s |
//! | `POST /v1/refuse` | a list of nodes: this one throws away all frames from and to them, until the next list |
//!
//! All of them want a proof that the caller knows the token of the cluster, see [`crate::proof`]. They also take the
//! token itself, `authorization: Bearer <token>`, for people with `curl`. That shows it to whoever listens there, so
//! use it only while the node lives.
//!
//! The first two answer 307 to the leader if that is another node, and 503 if there is none or its answer is unknown.
//! Sending the same `client` and `seq` again is always safe.
use crate::cluster::Cluster;
use crate::http::{error, members_only, serve};
use crate::local::random;
use crate::peer::{self, Peers, Refused};
use crate::proof;
use crate::storage::{self, Folded, Storage};
use crate::wire::Me;
use crate::{live, Result};
use axum::extract::{Query as Params, State};
use axum::http::header::{CONTENT_TYPE, LOCATION, RETRY_AFTER};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::FutureExt;
use kintsugi_core::engine::{
    ClientId, Command, Engine, Envelope, Found, HostClock, Millis, Query, Reply, Stats, WorkerId,
};
use kintsugi_core::mutants::Mutants;
use kintsugi_core::raft::{Config, Durable, Entry, Index, Msg, NodeId, NotLeader, Payload, Raft, Role, Snapshot, Term};
use kintsugi_sim::view::NodeView;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot, Semaphore};
use tokio::task::{block_in_place, spawn_blocking, JoinHandle};
use tokio::time::{interval, timeout, MissedTickBehavior};

const TICK: Duration = Duration::from_millis(50);
/// 0.5 to 1 s without a leader before somebody campaigns.
const ELECTION_TICKS: u32 = 10;
const HEARTBEAT_TICKS: u32 = 2;
/// Entries per append, and inputs per fsync.
const BATCH: usize = 256;
/// Requests that wait for the core. More than that and callers wait in line.
const INPUTS: usize = 1024;
/// How long a caller waits for a decision before it hears that nobody knows.
const PATIENCE: Duration = Duration::from_secs(10);
const MAX_WAIT: Duration = Duration::from_secs(30);
/// Bytes that the log may grow by between two snapshots, whatever number of entries that is: all of them are in memory
/// as well. If the state is more than twice this large, the log may have half its size, or a node would do little else than
/// write its state.
const LOG_BYTES: u64 = 64 << 20;
const FORGET_WORKER: Duration = Duration::from_secs(600);
/// A list of runs ends with the one that makes it this long. A single run is always sent whole.
const PAGE_BYTES: usize = 8 << 20;
/// And it never has more runs than this.
const PAGE_RUNS: u32 = 1000;
/// Answers to queries that are turned into JSON at the same time. More than one, so that a small one need not wait for
/// a large one, and no more, so that they leave some of the machine to Raft.
const ANSWERS: usize = 2;

pub struct Options {
    pub cluster: Cluster,
    pub id: NodeId,
    pub dir: PathBuf,
    pub token: String,
    /// See [`storage::Options::init`].
    pub init: bool,
    /// Without it the node only takes a peer address that no other machine can reach.
    pub trusted_network: bool,
    /// Entries applied between two snapshots, unless they are so large that there is one earlier.
    pub snapshot_every: u64,
}

/// Body of `POST /v1/call`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Call {
    /// Any number but 0, the same for as long as the client lives.
    pub client: ClientId,
    /// See [`Envelope::seq`].
    pub seq: u64,
    pub cmd: Command,
    /// For `Poll`: how long to wait for work if there is none.
    #[serde(default)]
    pub wait_ms: Millis,
}

/// Answer to `GET /v1/status`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Status {
    /// Its `digest` is empty unless it was asked for.
    pub node: NodeView,
    pub leader: Option<NodeId>,
    pub stats: Stats,
    /// What this node would write into the log as the time now. Leases and deadlines go by that of the leader, which
    /// may be ahead of the clock on the wall. If a node of an earlier version does not tell it, the wall counts.
    #[serde(default = "wall")]
    pub clock: Millis,
    /// Leader only: workers that asked for work, and how many milliseconds ago they last did. 0: waits for some.
    pub workers: Vec<(WorkerId, Millis)>,
    /// Tokens of journalled steps in runs that were taken over from a lost worker, since this node started.
    pub tokens_saved: u64,
    /// Nodes whose frames this one throws away, see `POST /v1/refuse`.
    #[serde(default)]
    pub refuses: Vec<NodeId>,
}

type Answer<T> = Result<T, NotLeader>;

enum Input {
    Call(Call, oneshot::Sender<Answer<Reply>>),
    /// The answer shares its runs with the engine. To copy them or to print them would take too long here.
    Query(Query, oneshot::Sender<Answer<Found>>),
    Status(oneshot::Sender<Status>),
    /// With a copy of the state, for the caller to make a digest of. Here everybody else would have to wait for that.
    Fingerprint(oneshot::Sender<(Status, Engine)>),
}

impl Input {
    /// Whoever asked has left, so it was not told anything, and asks again if it still wants to know.
    fn is_abandoned(&self) -> bool {
        match self {
            Input::Call(_, reply) => reply.is_closed(),
            Input::Query(_, reply) => reply.is_closed(),
            Input::Status(reply) => reply.is_closed(),
            Input::Fingerprint(reply) => reply.is_closed(),
        }
    }
}

/// A proposal in the log whose fate is open.
struct Pending {
    term: Term,
    /// What a `Poll` asks for.
    agents: Option<Vec<String>>,
    reply: oneshot::Sender<Answer<Reply>>,
}

/// A worker that waits until there is something to do.
struct Idle {
    call: Call,
    until: Instant,
    reply: oneshot::Sender<Answer<Reply>>,
}

struct Core {
    id: NodeId,
    raft: Raft,
    engine: Engine,
    clock: HostClock,
    started: Instant,
    storage: Storage,
    peers: Peers,
    snapshot_every: u64,
    /// A snapshot on its way to the disk, and how many entries may stay behind it. Writing a large one takes longer than
    /// an election, so the others must not have to wait for it.
    folding: Option<JoinHandle<storage::Result<(Folded, Snapshot, u64)>>>,
    /// Everything up to here is fsynced.
    durable: Index,
    pending: BTreeMap<Index, Pending>,
    idle: Vec<Idle>,
    /// Reads by the number under which Raft knows them.
    reads: HashMap<u64, (Query, oneshot::Sender<Answer<Found>>)>,
    last_read: u64,
    /// Confirmed reads that wait for the engine to get to this index.
    confirmed: Vec<(u64, Index)>,
    /// Our own `Tick` in the log. One at a time is enough.
    tick: Option<Index>,
    workers: BTreeMap<WorkerId, Instant>,
    takeovers: u64,
    tokens_saved: u64,
    crashes: u32,
}

impl Core {
    fn new(config: Config, disk: (Storage, Durable), peers: Peers, snapshot_every: u64, crashes: u32) -> Core {
        let (storage, durable) = disk;
        let engine = durable.snapshot.as_ref().map(|s| s.engine.clone()).unwrap_or_default();
        let id = config.id;
        let raft = Raft::new(config, durable);
        Core {
            id,
            durable: raft.last_index(),
            raft,
            storage,
            peers,
            snapshot_every: snapshot_every.max(1),
            folding: None,
            pending: BTreeMap::new(),
            idle: Vec::new(),
            reads: HashMap::new(),
            last_read: 0,
            confirmed: Vec::new(),
            tick: None,
            workers: BTreeMap::new(),
            takeovers: stats(&engine).takeovers,
            engine,
            clock: HostClock::default(),
            started: Instant::now(),
            tokens_saved: 0,
            crashes,
        }
    }

    /// Until the disk fails, or `stop` resolves. Then it returns the storage, which keeps the folder locked.
    async fn run(
        mut self,
        mut mail: mpsc::Receiver<(NodeId, Msg)>,
        mut inputs: mpsc::Receiver<Input>,
        stop: impl Future<Output = ()>,
    ) -> Result<Storage> {
        let mut stop = pin!(stop);
        let mut clock = interval(TICK);
        // After a pause we want one tick, not all that were missed: that would only start an election.
        clock.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                biased;
                () = &mut stop => return Ok(self.storage),
                _ = clock.tick() => {
                    self.raft.tick();
                    self.fire_timers();
                }
                Some((from, msg)) = mail.recv() => self.raft.step(from, msg),
                Some(input) = inputs.recv() => self.accept(input),
            }
            for _ in 0..BATCH {
                let Ok((from, msg)) = mail.try_recv() else { break };
                self.raft.step(from, msg);
            }
            for _ in 0..BATCH {
                let Ok(input) = inputs.try_recv() else { break };
                self.accept(input);
            }
            self.settle()?;
        }
    }

    fn accept(&mut self, input: Input) {
        if input.is_abandoned() {
            return;
        }
        match input {
            Input::Call(call, reply) => {
                if let Command::Poll { worker, .. } = call.cmd {
                    // One that has a lease restarted and forgot its run. Its poll goes into the log at once, to
                    // free the run.
                    self.workers.retain(|_, polled| polled.elapsed() < FORGET_WORKER);
                    self.workers.insert(worker, Instant::now());
                    if self.raft.role() == Role::Leader && self.engine.leased_by(worker).is_none() {
                        let until = Instant::now() + Duration::from_millis(call.wait_ms).min(MAX_WAIT);
                        self.idle.push(Idle { call, until, reply });
                        return;
                    }
                }
                self.propose(call, reply);
            }
            Input::Query(query, reply) => {
                self.last_read += 1;
                match self.raft.read_index(self.last_read) {
                    Ok(()) => drop(self.reads.insert(self.last_read, (query, reply))),
                    Err(e) => drop(reply.send(Err(e))),
                }
            }
            Input::Status(reply) => drop(reply.send(self.status())),
            Input::Fingerprint(reply) => drop(reply.send((self.status(), self.engine.clone()))),
        }
    }

    fn propose(&mut self, call: Call, reply: oneshot::Sender<Answer<Reply>>) {
        let agents = wanted(&call.cmd).map(<[String]>::to_vec);
        let env = Envelope { client: call.client, seq: call.seq, now: self.now(), cmd: call.cmd };
        match self.raft.propose(env) {
            Ok((term, index)) => drop(self.pending.insert(index, Pending { term, agents, reply })),
            Err(e) => drop(reply.send(Err(e))),
        }
    }

    fn now(&mut self) -> Millis {
        self.clock.now(wall(), self.started.elapsed().as_millis() as Millis, self.engine.clock())
    }

    /// Leases and sleeps end in the log like everything else, so the leader has to say what time it is.
    fn fire_timers(&mut self) {
        let now = self.now();
        let due = self.engine.next_deadline().is_some_and(|at| at <= now);
        if due && self.tick.is_none() {
            let tick = Envelope { client: 0, seq: 0, now, cmd: Command::Tick };
            self.tick = self.raft.propose(tick).ok().map(|(_, index)| index);
        }
    }

    /// Does all that Raft wants done, in the order it wants it, and then answers whoever can be answered.
    fn settle(&mut self) -> Result<()> {
        loop {
            while self.raft.has_ready() {
                let ready = self.raft.ready();
                if let Some(writes) = ready.writes() {
                    block_in_place(|| self.storage.save(writes))?;
                    let snapshot_end = writes.snapshot.as_ref().map(|s| s.last_index);
                    self.durable = writes.entries.last().map(|e| e.index).or(snapshot_end).unwrap_or(self.durable);
                }
                let work = ready.written();
                for (to, msg) in work.messages {
                    self.peers.send(to, msg);
                }
                if let Some(snapshot) = work.snapshot {
                    self.engine = snapshot.engine;
                    self.takeovers = stats(&self.engine).takeovers;
                }
                for entry in &work.committed {
                    self.apply(entry);
                }
                self.now();
                self.confirmed.extend(work.reads);
                for ctx in work.dropped_reads {
                    if let Some((_, reply)) = self.reads.remove(&ctx) {
                        let _ = reply.send(Err(NotLeader { leader: self.raft.leader() }));
                    }
                }
                self.raft.advance();
            }
            self.answer_reads();
            self.compact()?;
            if self.raft.role() != Role::Leader {
                self.disown();
            }
            // May put new commands in the log.
            self.hand_out_work();
            if !self.raft.has_ready() {
                return Ok(());
            }
        }
    }

    fn apply(&mut self, entry: &Entry) {
        self.tick = self.tick.filter(|index| *index > entry.index);
        let pending = self.pending.remove(&entry.index);
        let Payload::Cmd(env) = &entry.payload else { return };
        let reply = self.engine.apply(env);
        if let Reply::Assigned(Some(run)) = &reply {
            let takeovers = stats(&self.engine).takeovers;
            if takeovers > self.takeovers {
                self.takeovers = takeovers;
                self.tokens_saved += run.journal.iter().map(|step| step.tokens).sum::<u64>();
            }
        }
        if let Some(Pending { term, reply: caller, .. }) = pending {
            // Same index, other term: another leader's entry took the place of ours, which never happened.
            let ours = term == entry.term;
            let _ = caller.send(if ours { Ok(reply) } else { Err(NotLeader { leader: self.raft.leader() }) });
        }
    }

    fn answer_reads(&mut self) {
        let applied = self.raft.applied();
        for (ctx, _) in self.confirmed.extract_if(.., |(_, index)| *index <= applied) {
            if let Some((query, reply)) = self.reads.remove(&ctx) {
                let _ = reply.send(Ok(self.engine.look_up(&query)));
            }
        }
    }

    /// We do not lead any more, so what we proposed may or may not be decided one day. The callers ask the new
    /// leader, and the session table tells the two cases apart.
    fn disown(&mut self) {
        let elsewhere = NotLeader { leader: self.raft.leader() };
        let pending = std::mem::take(&mut self.pending).into_values().map(|p| p.reply);
        for reply in pending.chain(self.idle.drain(..).map(|i| i.reply)) {
            let _ = reply.send(Err(elsewhere));
        }
        self.tick = None;
        self.workers.clear();
    }

    /// Gives waiting workers a turn, one for each run that is ready and that they can run. The rest keep waiting,
    /// and cost no log entries while they do.
    fn hand_out_work(&mut self) {
        self.idle.retain(|i| !i.reply.is_closed());
        if self.idle.is_empty() {
            return;
        }
        let mut ready: BTreeMap<&str, usize> = self.engine.ready().collect();
        let mut take = |agents: &[String]| {
            let can_run = |agent: &str| agents.is_empty() || agents.iter().any(|a| a == agent);
            ready.iter_mut().find(|(agent, left)| **left > 0 && can_run(agent)).map(|(_, left)| *left -= 1).is_some()
        };
        // The polls in the log come first.
        for agents in self.pending.values().filter_map(|p| p.agents.as_ref()) {
            take(agents);
        }
        let turns = self.idle.extract_if(.., |i| {
            // Another copy of the same request was quicker, perhaps under another leader. It has an answer.
            let decided = self.engine.session_reply(i.call.client, i.call.seq).is_some();
            decided || wanted(&i.call.cmd).is_some_and(&mut take)
        });
        for Idle { call, reply, .. } in turns.collect::<Vec<_>>() {
            self.propose(call, reply);
        }
        let now = Instant::now();
        for i in self.idle.extract_if(.., |i| i.until <= now) {
            let _ = i.reply.send(Ok(Reply::Assigned(None)));
        }
    }

    fn compact(&mut self) -> Result<()> {
        if let Some(folding) = &mut self.folding {
            let Some(done) = folding.now_or_never() else { return Ok(()) };
            self.folding = None;
            let (folded, snapshot, tail) = done??;
            block_in_place(|| self.storage.fold(folded))?;
            self.raft.compact_within(snapshot, tail);
        }
        let last_index = self.raft.applied();
        let entries = (last_index + 1).saturating_sub(self.raft.first_index());
        let (bytes, room) = (self.storage.log_bytes(), (self.storage.snapshot_bytes() / 2).max(LOG_BYTES));
        if entries == 0 || (entries < self.snapshot_every && bytes < room) {
            return Ok(());
        }
        let Some(last_term) = self.raft.term_at(last_index) else { return Ok(()) };
        let snapshot = Snapshot { last_index, last_term, engine: self.engine.for_snapshot() };
        // What stays in memory for slow followers has to fit into the same room.
        let tail = entries.saturating_mul(room) / bytes.max(1);
        let folder = self.storage.folder();
        self.folding = Some(spawn_blocking(move || Ok((folder.write(&snapshot)?, snapshot, tail))));
        Ok(())
    }

    fn status(&mut self) -> Status {
        let clock = self.now();
        let raft = &self.raft;
        let role = match raft.role() {
            Role::Follower => "follower",
            Role::PreCandidate => "pre_candidate",
            Role::Candidate => "candidate",
            Role::Leader => "leader",
        };
        let node = NodeView {
            id: self.id,
            up: true,
            role: role.into(),
            term: raft.term(),
            voted_for: raft.hard_state().voted_for,
            first_index: raft.first_index(),
            last_index: raft.last_index(),
            durable_index: self.durable,
            commit: raft.commit(),
            applied: raft.applied(),
            tail_terms: raft.entries().iter().rev().take(24).rev().map(|e| e.term).collect(),
            crashes: self.crashes,
            // Between two inputs nothing is being written, and nobody knows how wrong our clock is.
            fsyncing: false,
            clock_skew_ms: 0,
            digest: String::new(),
        };
        let waits = |id| self.idle.iter().any(|i| matches!(i.call.cmd, Command::Poll { worker, .. } if worker == id));
        let silent = |id, polled: &Instant| if waits(id) { 0 } else { polled.elapsed().as_millis() as Millis };
        let workers = self.workers.iter().map(|(id, polled)| (*id, silent(*id, polled))).collect();
        Status {
            node,
            leader: raft.leader(),
            stats: stats(&self.engine),
            clock,
            workers,
            tokens_saved: self.tokens_saved,
            refuses: self.peers.refused(),
        }
    }
}

/// The agents a `Poll` asks for.
fn wanted(cmd: &Command) -> Option<&[String]> {
    match cmd {
        Command::Poll { agents, .. } => Some(agents),
        _ => None,
    }
}

fn stats(engine: &Engine) -> Stats {
    match engine.look_up(&Query::Stats) {
        Found::Stats(stats) => stats,
        _ => unreachable!("asked for stats"),
    }
}

fn wall() -> Millis {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as Millis)
}

/// Counts how often this node went down without saying goodbye.
struct Vitals {
    path: PathBuf,
    crashes: u32,
}

impl Vitals {
    fn start(dir: &Path) -> Result<Vitals> {
        let path = dir.join("VITALS");
        let (crashes, alive) = vitals(dir).unwrap_or_default();
        let vitals = Vitals { path, crashes: crashes + u32::from(alive) };
        vitals.write(true)?;
        Ok(vitals)
    }

    /// Only a statistic, so no fsync. But never half of it: somebody may read it, or kill us, at any moment.
    fn write(&self, alive: bool) -> Result<()> {
        let draft = self.path.with_extension("tmp");
        fs::write(&draft, serde_json::to_vec(&(self.crashes, alive))?)?;
        Ok(fs::rename(draft, &self.path)?)
    }
}

/// How often the node with this folder crashed before its last start, and whether it has run since then without
/// saying goodbye. `None`: it never ran.
pub fn vitals(dir: &Path) -> Option<(u32, bool)> {
    serde_json::from_slice(&fs::read(dir.join("VITALS")).ok()?).ok()
}

/// Runs until the disk fails or the process is asked to stop.
pub async fn main(opts: Options) -> Result<()> {
    let Options { cluster, id, dir, token, init, trusted_network, snapshot_every } = opts;
    let member = cluster.member(id)?.clone();
    let (storage, durable) = Storage::open(&dir, storage::Options { init, ..storage::Options::new(cluster.id, id) })?;
    let http = TcpListener::bind(&member.http).await.map_err(|e| format!("{}: {e}", member.http))?;
    let peers = TcpListener::bind(&member.peer).await.map_err(|e| format!("{}: {e}", member.peer))?;
    if !trusted_network && !peers.local_addr()?.ip().is_loopback() {
        return Err(format!(
            "other machines can reach {}, and what nodes tell each other is not encrypted. If nobody else is on that \
             network, say so with --trusted-network",
            member.peer
        )
        .into());
    }
    let vitals = Vitals::start(&dir)?;

    let config = Config {
        id,
        voters: cluster.nodes.iter().map(|m| m.id).collect(),
        election_ticks: ELECTION_TICKS,
        heartbeat_ticks: HEARTBEAT_TICKS,
        max_batch: BATCH,
        seed: random()?,
        mutants: Mutants::NONE,
    };
    let refused = Refused::default();
    let me = Me { cluster: cluster.id, token: token.clone(), id };
    let others = Peers::connect(&cluster, &me, refused.clone());
    let core = Core::new(config, (storage, durable), others, snapshot_every, vitals.crashes);
    println!(
        "node {id}: log {}..={}, {} torn bytes cut, http {}, peers {}",
        core.raft.first_index(),
        core.raft.last_index(),
        core.storage.torn_bytes(),
        member.http,
        member.peer
    );
    let (mail, mailbox) = mpsc::channel(INPUTS);
    let (inputs, requests) = mpsc::channel(INPUTS);
    tokio::spawn(peer::listen(peers, me, mail, refused.clone()));
    let router = router(cluster, id, token, inputs, refused);

    let _storage = tokio::select! {
        ended = tokio::spawn(core.run(mailbox, requests, asked_to_stop())) => ended??,
        never = serve(http, router) => match never {},
    };
    // While the folder is still ours.
    vitals.write(false)
}

/// Resolves on SIGTERM and on Ctrl-C.
pub async fn asked_to_stop() {
    use tokio::signal::unix::{signal, SignalKind};
    let mut term = signal(SignalKind::terminate()).expect("signals can be handled");
    let mut int = signal(SignalKind::interrupt()).expect("signals can be handled");
    tokio::select! {
        _ = term.recv() => {}
        _ = int.recv() => {}
    }
}

struct Front {
    cluster: Cluster,
    id: NodeId,
    core: mpsc::Sender<Input>,
    refused: Refused,
    /// One digest at a time: each needs a copy of the state and a processor.
    digests: Arc<Semaphore>,
    /// See [`ANSWERS`].
    answers: Arc<Semaphore>,
}

type Shared = State<Arc<Front>>;

fn router(cluster: Cluster, id: NodeId, token: String, core: mpsc::Sender<Input>, refused: Refused) -> Router {
    let live = live::router(&cluster, &token, None, Arc::default());
    let (digests, answers) = (Arc::new(Semaphore::new(1)), Arc::new(Semaphore::new(ANSWERS)));
    let front = Arc::new(Front { cluster, id, core, refused, digests, answers });
    let router = Router::new()
        .route("/v1/call", post(call))
        .route("/v1/query", post(query))
        .route("/v1/status", get(status))
        .route("/v1/refuse", post(refuse))
        .with_state(front)
        .merge(live);
    members_only(router, &token, &proof::node(id))
}

async fn call(State(front): Shared, Json(call): Json<Call>) -> Response {
    if call.client == 0 || call.seq == 0 {
        return error(StatusCode::UNPROCESSABLE_ENTITY, "client and seq start at 1");
    }
    let wait = Duration::from_millis(call.wait_ms).min(MAX_WAIT);
    match front.ask("/v1/call", wait + PATIENCE, |reply| Input::Call(call, reply)).await {
        // With the whole journal of the run.
        Ok(reply @ Reply::Assigned(Some(_))) => block_in_place(|| Json(reply).into_response()),
        Ok(reply) => Json(reply).into_response(),
        Err(refusal) => refusal,
    }
}

async fn query(State(front): Shared, Json(mut query): Json<Query>) -> Response {
    if let Query::Runs { limit, .. } = &mut query {
        *limit = (*limit).min(PAGE_RUNS);
    }
    match front.ask("/v1/query", PATIENCE, |reply| Input::Query(query, reply)).await {
        Ok(found) => front.print(found).await,
        Err(refusal) => refusal,
    }
}

/// The JSON of a `QueryReply`. A list of runs ends when it is long enough.
fn print(found: &Found) -> serde_json::Result<Vec<u8>> {
    let Found::Runs(runs) = found else { return serde_json::to_vec(found) };
    let mut json = br#"{"Runs":["#.to_vec();
    for (n, run) in runs.iter().enumerate() {
        if json.len() >= PAGE_BYTES {
            break;
        }
        if n > 0 {
            json.push(b',');
        }
        serde_json::to_writer(&mut json, run)?;
    }
    json.extend(b"]}");
    Ok(json)
}

#[derive(Deserialize)]
struct Wish {
    #[serde(default)]
    digest: bool,
}

async fn status(State(front): Shared, Params(Wish { digest }): Params<Wish>) -> Response {
    let answer = async {
        if digest {
            return front.fingerprint().await;
        }
        let (tx, rx) = oneshot::channel();
        front.core.send(Input::Status(tx)).await.ok()?;
        rx.await.ok()
    };
    match timeout(PATIENCE, answer).await {
        Ok(Some(status)) => Json(status).into_response(),
        _ => error(StatusCode::SERVICE_UNAVAILABLE, "the node is stuck"),
    }
}

async fn refuse(State(front): Shared, Json(nodes): Json<Vec<NodeId>>) -> Response {
    if nodes.iter().any(|id| *id == front.id || front.cluster.member(*id).is_err()) {
        return error(StatusCode::UNPROCESSABLE_ENTITY, "only other nodes of this cluster can be refused");
    }
    front.refused.set(nodes);
    Json(front.refused.list()).into_response()
}

impl Front {
    async fn fingerprint(&self) -> Option<Status> {
        let turn = self.digests.clone().acquire_owned().await.ok()?;
        let (tx, rx) = oneshot::channel();
        self.core.send(Input::Fingerprint(tx)).await.ok()?;
        let (mut status, engine) = rx.await.ok()?;
        let hashed = spawn_blocking(move || {
            let _turn = turn; // also if the caller leaves meanwhile
            status.node.digest = format!("{:016x}", engine.digest());
            status
        });
        hashed.await.ok()
    }

    /// On another thread, since there may be much to print.
    async fn print(&self, found: Found) -> Response {
        let turn = timeout(PATIENCE, self.answers.clone().acquire_owned()).await;
        let Ok(Ok(turn)) = turn else { return later("too many ask at once; ask again") };
        let printed = spawn_blocking(move || {
            let _turn = turn; // also if the caller leaves meanwhile
            print(&found)
        });
        match printed.await {
            Ok(Ok(json)) => ([(CONTENT_TYPE, "application/json")], json).into_response(),
            _ => error(StatusCode::INTERNAL_SERVER_ERROR, "the answer cannot be written as JSON"),
        }
    }

    /// What the core answers, or what to tell the caller if it does not.
    async fn ask<T>(
        &self,
        path: &str,
        patience: Duration,
        input: impl FnOnce(oneshot::Sender<Answer<T>>) -> Input,
    ) -> Result<T, Response> {
        let (tx, rx) = oneshot::channel();
        let answer = timeout(patience, async { self.core.send(input(tx)).await.ok().and(rx.await.ok()) }).await;
        let leader = match answer {
            Ok(Some(Ok(value))) => return Ok(value),
            Ok(Some(Err(NotLeader { leader }))) => leader.filter(|l| *l != self.id),
            _ => None,
        };
        Err(match leader.and_then(|id| self.cluster.member(id).ok()) {
            Some(m) => {
                let mut to = error(StatusCode::TEMPORARY_REDIRECT, "another node leads");
                if let Ok(url) = format!("http://{}{path}", m.http).parse() {
                    to.headers_mut().insert(LOCATION, url);
                }
                to
            }
            None => later("no leader, or no answer in time; ask again"),
        })
    }
}

fn later(why: &str) -> Response {
    let mut later = error(StatusCode::SERVICE_UNAVAILABLE, why);
    later.headers_mut().insert(RETRY_AFTER, 1.into());
    later
}

#[cfg(test)]
mod tests {
    use super::*;
    use kintsugi_core::engine::{QueryReply, Run};
    use kintsugi_core::raft::Writes;
    use std::thread;

    /// Node 1 of so many. Nobody listens to what it says, and what the others say comes from the test.
    fn node(name: &str, voters: NodeId, log: Vec<Entry>) -> (Core, PathBuf) {
        let dir = std::env::temp_dir().join(format!("kin-core-{name}-{:016x}", random().unwrap()));
        // So that every write opens a segment.
        let options = storage::Options { init: true, segment_bytes: 1, ..storage::Options::new(7, 1) };
        Storage::open(&dir, options.clone()).unwrap().0.save(&Writes { entries: log, ..Writes::default() }).unwrap();
        let config = Config {
            id: 1,
            voters: (1..=voters).collect(),
            election_ticks: ELECTION_TICKS,
            heartbeat_ticks: HEARTBEAT_TICKS,
            max_batch: BATCH,
            seed: 1,
            mutants: Mutants::NONE,
        };
        let nobody = Cluster { id: 7, nodes: vec![], ledger: String::new() };
        let me = Me { cluster: 7, token: String::new(), id: 1 };
        let peers = Peers::connect(&nobody, &me, Refused::default());
        (Core::new(config, Storage::open(&dir, options).unwrap(), peers, 1000, 0), dir)
    }

    impl Core {
        /// Node 2 votes for this one.
        fn lead(&mut self) {
            while self.raft.role() != Role::Leader {
                let term = self.raft.term();
                match self.raft.role() {
                    Role::PreCandidate => self.raft.step(2, Msg::PreVoteResp { term: term + 1, granted: true }),
                    Role::Candidate => self.raft.step(2, Msg::VoteResp { term, granted: true }),
                    _ => self.raft.tick(),
                }
            }
        }

        fn ask(&mut self, key: &str) -> oneshot::Receiver<Answer<Reply>> {
            let (tx, rx) = oneshot::channel();
            self.accept(Input::Call(Call { client: 9, seq: 1, cmd: submit(key), wait_ms: 0 }, tx));
            rx
        }

        fn count(&mut self) -> oneshot::Receiver<Answer<Found>> {
            let (tx, rx) = oneshot::channel();
            self.accept(Input::Query(Query::Stats, tx));
            rx
        }
    }

    fn submit(key: &str) -> Command {
        Command::Submit { key: key.into(), agent: "a".into(), input: String::new(), token_budget: 1 }
    }

    fn log(term: Term, keys: std::ops::RangeInclusive<Index>) -> Vec<Entry> {
        let envelope = |n: Index| Envelope { client: 0, seq: 0, now: 1, cmd: submit(&format!("{term}/{n}")) };
        keys.map(|index| Entry { term, index, payload: Payload::Cmd(envelope(index)) }).collect()
    }

    /// A new leader puts its own entries where those of our callers were, all in one message. Whoever waits hears that
    /// another node leads. Above all nobody gets the answer to somebody else's request.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_leader_that_was_replaced_answers_nobody_with_what_the_new_one_decided() {
        let (mut core, dir) = node("replaced", 3, vec![]);
        core.lead();
        let calls = ["a", "b", "c"].map(|key| core.ask(key));
        let mut read = core.count();
        let (tx, mut poll) = oneshot::channel();
        let cmd = Command::Poll { worker: 5, agents: vec![], lease_ms: 9 };
        core.accept(Input::Call(Call { client: 8, seq: 1, cmd, wait_ms: 60_000 }, tx));
        core.settle().unwrap();
        core.tick = Some(4);

        // The entries at 2 and 3 are decided, and nothing is known about the one at 4.
        let entries = log(2, 1..=3);
        core.raft.step(2, Msg::Append { term: 2, prev_index: 0, prev_term: 0, entries, commit: 3, round: 1 });
        core.settle().unwrap();
        let elsewhere = NotLeader { leader: Some(2) };
        for mut call in calls {
            assert_eq!(call.try_recv(), Ok(Err(elsewhere)));
        }
        assert_eq!(poll.try_recv(), Ok(Err(elsewhere)));
        assert!(matches!(read.try_recv(), Ok(Err(e)) if e == elsewhere));
        assert_eq!((core.raft.applied(), core.engine.runs().count()), (3, 3));
        assert_eq!((core.tick, core.workers.len()), (None, 0), "it would wait for its own tick when it leads again");
        fs::remove_dir_all(dir).unwrap();
    }

    /// It asks while the log of the last life is not applied yet.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_read_waits_for_what_was_decided_before_it() {
        let (mut core, dir) = node("read", 1, log(1, 1..=5));
        core.lead();
        let mut read = core.count();
        assert_eq!(core.engine.runs().count(), 0);
        core.settle().unwrap();
        let Ok(Ok(Found::Stats(stats))) = read.try_recv() else { panic!("no answer") };
        assert_eq!(stats.ready, 5);
        fs::remove_dir_all(dir).unwrap();
    }

    /// The state comes from the snapshot, also if this node was writing an older one of its own at that moment.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_snapshot_from_the_leader_replaces_the_state() {
        let (mut core, dir) = node("install", 3, vec![]);
        core.snapshot_every = 3;
        let append = |entries: Vec<Entry>, commit| {
            let prev = entries[0].index - 1;
            Msg::Append { term: 1, prev_index: prev, prev_term: prev.min(1), entries, commit, round: 1 }
        };
        core.raft.step(2, append(log(1, 1..=4), 4));
        core.settle().unwrap();
        assert!(core.folding.is_some());

        let mut engine = Engine::default();
        for entry in log(1, 1..=9) {
            let Payload::Cmd(envelope) = &entry.payload else { unreachable!() };
            engine.apply(envelope);
        }
        let snapshot = Snapshot { last_index: 9, last_term: 1, engine: engine.for_snapshot() };
        core.raft.step(2, Msg::InstallSnapshot { term: 1, snapshot: Box::new(snapshot), round: 2 });
        core.raft.step(2, append(log(1, 10..=11), 11));
        core.settle().unwrap();
        while core.folding.is_some() {
            core.compact().unwrap();
            tokio::task::yield_now().await;
        }
        assert_eq!((core.raft.first_index(), core.raft.applied(), core.durable), (10, 11, 11));
        assert_eq!(core.engine.runs().count(), 11);
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_node_whose_disk_fails_ends_without_an_answer() {
        let (mut core, dir) = node("full", 1, vec![]);
        core.lead();
        core.settle().unwrap();
        let mut call = core.ask("a");
        fs::remove_dir_all(dir).unwrap();
        assert!(core.settle().is_err());
        assert!(call.try_recv().is_err());
    }

    /// The page counts deadlines by this clock. By one that stands at 0 they would be more than fifty years away.
    #[test]
    fn a_node_that_does_not_tell_its_time_goes_by_the_wall() {
        let mut old = serde_json::to_value(Status { clock: 5, ..Status::default() }).unwrap();
        assert_eq!(serde_json::from_value::<Status>(old.clone()).unwrap().clock, 5);
        old.as_object_mut().unwrap().remove("clock");
        assert!(serde_json::from_value::<Status>(old).unwrap().clock >= wall() - 60_000);
    }

    /// What a node prints is what its clients read, and long lists come in parts of which none is empty.
    #[test]
    fn a_long_list_ends_early_and_goes_on_where_it_ended() {
        let mut engine = Engine::default();
        let submit = |n: usize, size| {
            let input = "x".repeat(size);
            Command::Submit { key: n.to_string(), agent: "a".into(), input, token_budget: 1 }
        };
        // The newest is longer than a part by itself, and the last two fit into one.
        for (n, size) in [100, PAGE_BYTES / 2, PAGE_BYTES / 2, PAGE_BYTES / 2, PAGE_BYTES * 2].into_iter().enumerate() {
            engine.apply(&Envelope { client: 0, seq: 0, now: 1, cmd: submit(n, size) });
        }
        let read = |query: &Query| serde_json::from_slice(&print(&engine.look_up(query)).unwrap()).unwrap();
        let (mut parts, mut before) = (Vec::new(), None);
        loop {
            let QueryReply::Runs(runs) = read(&Query::Runs { limit: 9, before }) else { panic!("not a list") };
            let Some(last) = runs.last() else { break };
            before = Some(last.id);
            parts.push(runs);
        }
        assert_eq!(parts.iter().map(Vec::len).collect::<Vec<_>>(), [1, 2, 2]);
        assert!(parts.iter().flatten().eq(engine.runs().collect::<Vec<&Run>>().into_iter().rev()));
        for query in [Query::Run(1), Query::Run(9), Query::RunByKey("0".into()), Query::Stats] {
            assert_eq!(read(&query), engine.query(&query));
        }
    }

    /// Whoever is killed while it writes this, or reads it meanwhile, must not lose the count.
    #[test]
    fn vitals_are_never_half_written() {
        let dir = std::env::temp_dir().join(format!("kin-vitals-{:016x}", random().unwrap()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("VITALS"), "[6,true]").unwrap();
        let node = Vitals::start(&dir).unwrap();
        thread::scope(|s| {
            let writer = s.spawn(|| (0..5_000).try_for_each(|n| node.write(n % 2 == 0)));
            while !writer.is_finished() {
                assert_eq!(vitals(&dir).map(|(crashes, _)| crashes), Some(7));
            }
            writer.join().unwrap().unwrap();
        });
        fs::remove_dir_all(dir).unwrap();
    }
}
