//! The running cluster as a stream of `View`s, the same type the simulator draws.
//!
//! A watcher asks every node for its status and the leader for the runs, a few times a second and only while
//! somebody looks. It sees states, not what happens between them: events are the differences between two looks,
//! and single messages are not visible at all, so `messages` stays empty. `tokens_respent` stays 0 as well: an
//! answer that was lost before it was journalled took its price with it.
//!
//! Silence can mean anything. Next to the folder of `kin up` the watcher looks at the processes too, and can tell
//! a node that crashed from one that was stopped or is stuck, and a frozen worker from a busy one.
//!
//! Node 1 of the cluster is bowl 1 on the page, which counts from 0: in a `View` its id is 0.
use crate::client::Client;
use crate::cluster::{vitality, Cluster, Home};
use crate::ledger::{Audit, Event};
use crate::proof::{Caller, LEDGER};
use crate::server::{vitals, Status};
use axum::extract::State;
use axum::http::Method;
use axum::response::sse::{self, KeepAlive, Sse};
use axum::routing::get;
use axum::Router;
use futures_util::future::join_all;
use futures_util::stream::{self, Stream, StreamExt};
use kintsugi_core::engine::{Millis, Run, RunId, Stats, WorkerId};
use kintsugi_core::raft::{Index, NodeId};
use kintsugi_sim::view::{
    EventView, Headline, NodeView, RunView, ServiceView, Totals, View, ViolationView, WorkerView,
};
use kintsugi_sim::{bowls, capital, waits_for};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::convert::Infallible;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{watch, Notify};
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};

const EVERY: Duration = Duration::from_millis(250);
/// The ledger sends everything it knows, so ask less often.
const AUDIT_EVERY: Duration = Duration::from_secs(2);
/// A node reads its whole state for a digest, so ask for the next ones only when all have answered, and not at once.
const DIGESTS_EVERY: Duration = Duration::from_secs(2);
const DIGEST_TIMEOUT: Duration = Duration::from_secs(10);
/// A node that does not answer within this counts as down.
const TIMEOUT: Duration = Duration::from_millis(500);
/// A worker without a run is on the line, except for a moment between two requests.
const WORKER_SILENT_MS: u64 = 3_000;
const RUNS: u32 = 40;
const EVENTS: usize = 200;
const VIOLATIONS: usize = 50;
/// Microseconds for which a takeover is the news of the day.
const NEWS: u64 = 6_000_000;
/// Digests to compare, and terms, are kept for this many log positions.
const DIGESTS: usize = 1000;
/// Entries of the record that a bowl shows.
const TAIL: usize = 24;

type Views = watch::Sender<Arc<View>>;

/// `GET /v1/live`. Access control is up to the caller. `home`: where `kin up` keeps this cluster, if that is on
/// this machine. `poke` makes the watcher look at once. `name`: of this server, told first in an event `lab`, so that a
/// watcher that comes back knows whether it is still the same.
pub fn router(cluster: &Cluster, token: &str, home: Option<Home>, poke: Arc<Notify>, name: Option<String>) -> Router {
    let views = Arc::new(watch::channel(Arc::new(View::default())).0);
    let watcher = Watcher::new(cluster, token, home);
    tokio::spawn(watcher.run(views.clone(), poke));
    Router::new().route("/v1/live", get(live)).with_state((views, name))
}

async fn live(
    State((views, name)): State<(Arc<Views>, Option<String>)>,
) -> Sse<impl Stream<Item = Result<sse::Event, Infallible>>> {
    let mut views = views.subscribe();
    // An old view is only worth sending if there is one.
    if views.borrow().nodes.is_empty() {
        views.mark_unchanged();
    } else {
        views.mark_changed();
    }
    let events = stream::unfold(views, |mut views| async {
        views.changed().await.ok()?;
        let view = views.borrow_and_update().clone();
        let event = sse::Event::default().json_data(&*view).expect("a view is plain data");
        Some((Ok(event), views))
    });
    let hello = stream::iter(name.map(|name| Ok(sse::Event::default().event("lab").data(name))));
    Sse::new(hello.chain(events)).keep_alive(KeepAlive::default())
}

struct Watcher {
    client: Client,
    /// Asks single nodes, while `client` is busy.
    nodes_only: Arc<Client>,
    /// For the ledger.
    caller: Caller,
    ledger: String,
    nodes: Vec<NodeId>,
    home: Option<Home>,
    born: Instant,
    seen: Seen,
}

/// What came of one look around.
struct Look {
    now: u64,
    /// The wall clock, which the deadlines in the journals are set by.
    clock: Millis,
    /// `None`: no answer.
    nodes: Vec<(NodeId, Option<Status>, Life)>,
    /// Those that `kin up` started here.
    workers: BTreeMap<WorkerId, Life>,
    /// `None`: nobody leads, or nobody could say.
    runs: Option<Vec<Run>>,
    /// `None`: not asked this time. `Some(None)`: no answer.
    audit: Option<Option<Audit>>,
    /// Those that came in since the last look: entries applied, and what the state was then.
    digests: Vec<(Index, String)>,
}

/// What the system knows of a process, besides what it says itself.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Life {
    /// Nothing: it was not started here.
    Unknown,
    Runs {
        frozen: bool,
    },
    /// How often it has crashed by now, and whether that is how it ended.
    Over {
        crashes: u32,
        crashed: bool,
    },
}

impl Watcher {
    fn new(cluster: &Cluster, token: &str, home: Option<Home>) -> Watcher {
        let http = reqwest::Client::builder().no_proxy().build().expect("no files involved");
        Watcher {
            client: Client::new(cluster, token).patience(TIMEOUT),
            nodes_only: Arc::new(Client::new(cluster, token)),
            caller: Caller::new(http, token),
            ledger: cluster.ledger.clone(),
            nodes: cluster.nodes.iter().map(|m| m.id).collect(),
            home,
            born: Instant::now(),
            seen: Seen::default(),
        }
    }

    async fn run(mut self, views: Arc<Views>, poke: Arc<Notify>) {
        let mut audited: Option<Instant> = None;
        let mut asked = tokio::spawn(async { Vec::new() });
        loop {
            let _ = timeout(EVERY, poke.notified()).await;
            if views.receiver_count() == 0 {
                continue;
            }
            let statuses = join_all(self.nodes.iter().map(|id| self.client.status(*id, TIMEOUT))).await;
            // After the statuses: a process that is gone now may still have answered, never the other way round.
            let (lives, workers) = self.processes();
            let nodes = self.nodes.iter().zip(statuses).zip(lives).map(|((id, s), life)| (*id, s.ok(), life)).collect();
            let runs = self.client.runs(RUNS).await.ok();
            let audit = if audited.is_none_or(|at| at.elapsed() > AUDIT_EVERY) {
                audited = Some(Instant::now());
                Some(self.audit().await)
            } else {
                None
            };
            let digests = if asked.is_finished() {
                std::mem::replace(&mut asked, self.ask_for_digests()).await.unwrap_or_default()
            } else {
                Vec::new()
            };
            let now = self.born.elapsed().as_micros() as u64;
            let clock = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as Millis;
            views.send_replace(Arc::new(self.seen.add(Look { now, clock, nodes, workers, runs, audit, digests })));
        }
    }

    fn ask_for_digests(&self) -> JoinHandle<Vec<(Index, String)>> {
        let (client, nodes) = (self.nodes_only.clone(), self.nodes.clone());
        tokio::spawn(async move {
            sleep(DIGESTS_EVERY).await;
            let answers = join_all(nodes.iter().map(|id| client.fingerprint(*id, DIGEST_TIMEOUT))).await;
            answers.into_iter().flatten().map(|s| (s.node.applied, s.node.digest)).collect()
        })
    }

    /// The life of every node, and of the workers that have a pid file.
    fn processes(&self) -> (Vec<Life>, BTreeMap<WorkerId, Life>) {
        let unknown = (vec![Life::Unknown; self.nodes.len()], BTreeMap::new());
        let Some(home) = &self.home else { return unknown };
        let Ok(found) = home.processes() else { return unknown }; // in another container
        let found: BTreeMap<_, _> = found.into_iter().collect();
        // A pid is only told while its process lives.
        let alive = |pid: Option<u32>| Some(Life::Runs { frozen: vitality(pid?).is_some_and(|v| v.frozen) });
        let node = |id: &NodeId| {
            alive(found.get(&format!("node{id}")).copied().flatten()).unwrap_or_else(|| {
                vitals(&home.node(*id)).map_or(Life::Unknown, |(crashes, crashed)| Life::Over {
                    crashes: crashes + u32::from(crashed),
                    crashed,
                })
            })
        };
        let worker = |(name, pid): (&String, &Option<u32>)| {
            let over = Life::Over { crashes: 0, crashed: true };
            Some((name.strip_prefix("worker")?.parse().ok()?, alive(*pid).unwrap_or(over)))
        };
        (self.nodes.iter().map(node).collect(), found.iter().filter_map(worker).collect())
    }

    async fn audit(&self) -> Option<Audit> {
        let said = self.caller.ask(LEDGER, &self.ledger, (Method::GET, "/audit"), Vec::new(), TIMEOUT).await.ok()?;
        serde_json::from_slice(&said.body).ok()
    }
}

/// Everything seen so far, and the rules that can be checked from outside.
#[derive(Default)]
struct Seen {
    view: View,
    stats: Stats,
    workers: BTreeSet<WorkerId>,
    /// Workers that had a pid file here once.
    ours: BTreeSet<WorkerId>,
    /// What is worth saying about a run that was taken over, and since when, until the run is over.
    notes: BTreeMap<RunId, (u64, String)>,
    /// Runs whose worker went silent and that nobody has taken over yet.
    left: BTreeMap<RunId, WorkerId>,
    leaders: BTreeMap<u64, u8>,
    /// The highest commit index that any node ever told.
    committed: u64,
    digests: BTreeMap<u64, String>,
    /// Of settled entries: they never change, and a node that folds its journal forgets them.
    terms: BTreeMap<u64, u64>,
    last_event: u64,
}

impl Seen {
    fn add(&mut self, look: Look) -> View {
        let first = self.view.nodes.is_empty();
        let old = std::mem::take(&mut self.view);
        let mut view =
            View { now: look.now, events: old.events.clone(), violations: old.violations.clone(), ..old.clone() };

        view.nodes = look.nodes.iter().map(|(id, status, life)| node(*id, status.as_ref(), *life, &old)).collect();
        self.fill(&mut view.nodes);
        view.cuts = cuts(&look.nodes, &view.nodes, &old);
        if let Some(runs) = &look.runs {
            let shown = |r: &Run| RunView { note: waits_for(r, look.clock), ..RunView::from(r) };
            view.runs = runs.iter().map(shown).collect();
        }
        // The node that is furthest ahead knows the newest totals.
        let statuses = || look.nodes.iter().filter_map(|(_, s, _)| s.as_ref());
        let newest = statuses().max_by_key(|s| s.node.applied);
        if let Some(status) = newest {
            view.totals = totals(status, &view, &old.totals);
        }
        let leading = statuses().filter(|s| s.node.role == "leader").max_by_key(|s| s.node.term);
        view.workers = self.workers(leading, &look.workers, &view.runs);
        if let Some(audit) = look.audit {
            view.services = services(audit, &view.services);
        }

        let mut news = Vec::new();
        if first {
            news.push(("info", format!("Watching {} real nodes.", view.nodes.len()), Vec::new()));
        } else {
            self.compare(&old, &view, &mut news);
            if let Some(status) = newest {
                let refused = status.stats.fenced.saturating_sub(self.stats.fenced);
                if refused > 0 {
                    let s = if refused == 1 { "" } else { "s" };
                    let text = format!("Turned away {refused} request{s} that came too late.");
                    news.push(("fenced", text, Vec::new()));
                }
            }
        }
        if let Some(status) = newest {
            self.stats = status.stats.clone();
        }
        for (rule, text) in self.check(&mut view, look.digests) {
            if view.violations.iter().all(|v| v.text != text) && view.violations.len() < VIOLATIONS {
                news.push(("violation", format!("{rule}: {text}."), Vec::new()));
                view.violations.push(ViolationView { at: look.now, rule: rule.into(), text });
            }
        }
        for (kind, text, about) in news {
            self.last_event += 1;
            view.events.push(EventView { id: self.last_event, at: look.now, kind: kind.into(), text, about });
        }
        view.events.drain(..view.events.len().saturating_sub(EVENTS));
        for run in &mut view.runs {
            if run.note.is_none() {
                run.note = self.notes.get(&run.id).map(|(_, note)| note.clone());
            }
        }
        let news = self.notes.iter().max_by_key(|(_, (at, _))| *at).filter(|(_, (at, _))| look.now < at + NEWS);
        view.headline = headline(&view, news.map(|(id, (_, note))| (*id, note.as_str())));
        self.view = view.clone();
        view
    }

    /// Adds what a node has folded into its snapshot to the terms that it tells, as far as anybody told us. It is
    /// still in the record.
    fn fill(&mut self, nodes: &mut [NodeView]) {
        for n in nodes.iter().filter(|n| answers(n)) {
            let told = (1..=n.last_index).rev().zip(n.tail_terms.iter().rev());
            self.terms.extend(told.filter(|(index, _)| *index <= n.commit).map(|(index, term)| (index, *term)));
        }
        while self.terms.len() > DIGESTS {
            self.terms.pop_first();
        }
        for n in nodes.iter_mut().filter(|n| answers(n)) {
            let mut terms: VecDeque<u64> = std::mem::take(&mut n.tail_terms).into();
            for index in (1..=n.last_index).rev().skip(terms.len()).take(TAIL.saturating_sub(terms.len())) {
                // Terms never fall along a log, so what lies between two entries of one term is of that term too.
                let Some((known, term)) = self.terms.range(..=index).next_back() else { break };
                if *known != index && terms.front() != Some(term) {
                    break;
                }
                terms.push_front(*term);
            }
            n.tail_terms = terms.into();
        }
    }

    fn workers(
        &mut self,
        leading: Option<&Status>,
        lives: &BTreeMap<WorkerId, Life>,
        runs: &[RunView],
    ) -> Vec<WorkerView> {
        let polled: BTreeMap<_, _> = leading.map(|s| s.workers.iter().copied().collect()).unwrap_or_default();
        self.ours.extend(lives.keys());
        self.workers.extend(polled.keys().chain(&self.ours));
        self.workers.extend(runs.iter().filter_map(|r| r.worker));
        self.workers
            .iter()
            .map(|&id| {
                let life = lives.get(&id).copied();
                // `kin down` takes the pid file away.
                let gone = matches!(life, Some(Life::Over { .. })) || (life.is_none() && self.ours.contains(&id));
                let frozen = life == Some(Life::Runs { frozen: true });
                if gone {
                    return WorkerView { id, state: "down".into(), ..WorkerView::default() };
                }
                if let Some(run) = runs.iter().find(|r| r.worker == Some(id)) {
                    let doing = run.steps.last().filter(|s| s.state == "started").map_or("thinking", |s| &s.name);
                    return WorkerView {
                        id,
                        state: if frozen { "paused" } else { "busy" }.into(),
                        run: Some(run.id),
                        epoch: run.epoch,
                        doing: doing.into(),
                    };
                }
                let silent = polled.get(&id).is_none_or(|&ago| ago > WORKER_SILENT_MS);
                let state = match life {
                    _ if frozen => "paused",
                    // A new leader has not heard from anybody yet.
                    None if leading.is_some() && silent => "down",
                    _ => "idle",
                };
                WorkerView { id, state: state.into(), ..WorkerView::default() }
            })
            .collect()
    }

    fn check(&mut self, view: &mut View, digests: Vec<(Index, String)>) -> Vec<(&'static str, String)> {
        let mut broken = Vec::new();
        let settled = self.committed;
        for n in view.nodes.iter().filter(|n| answers(n)) {
            self.committed = self.committed.max(n.commit);
            if n.role == "leader" {
                let first = *self.leaders.entry(n.term).or_insert(n.id);
                if first != n.id {
                    broken.push((
                        "election_safety",
                        format!("bowls {} and {} both led term {}", first + 1, n.id + 1, n.term),
                    ));
                }
                // One that was deposed and does not know it yet may be behind.
                let newest = self.leaders.keys().next_back() == Some(&n.term);
                if newest && n.last_index < settled {
                    let text = format!("bowl {} leads, but lacks entries up to {settled} that were settled", n.id + 1);
                    broken.push(("leader_completeness", text));
                }
            }
            view.totals.checks += 2;
        }
        for (applied, digest) in digests {
            if *self.digests.entry(applied).or_insert_with(|| digest.clone()) != digest {
                broken.push(("state_machine_safety", format!("nodes disagree on the state at {applied}")));
            }
            view.totals.checks += 1;
        }
        while self.digests.len() > DIGESTS {
            self.digests.pop_first();
        }
        for s in &view.services {
            if s.duplicates > 0 {
                broken.push(("effect_once", format!("{}: {} effects happened twice", s.id, s.duplicates)));
            }
            view.totals.checks += 1;
        }
        broken
    }
}

fn on_page(id: NodeId) -> u8 {
    id.saturating_sub(1)
}

fn answers(node: &NodeView) -> bool {
    node.up && node.role != "silent"
}

fn node(id: NodeId, status: Option<&Status>, life: Life, old: &View) -> NodeView {
    let id = on_page(id);
    if let Some(Status { node, .. }) = status {
        return NodeView { id, voted_for: node.voted_for.map(on_page), ..node.clone() };
    }
    let last = old.nodes.iter().find(|n| n.id == id).cloned();
    let mending = last.as_ref().is_some_and(|n| !n.up);
    let last = last.unwrap_or(NodeView { id, role: "silent".into(), ..NodeView::default() });
    let (up, role, crashes) = match life {
        // It reads its journal first, and answers then.
        Life::Runs { .. } if mending => (false, last.role.as_str(), 0),
        Life::Runs { .. } => (true, "silent", 0),
        Life::Over { crashes, crashed } => (false, if crashed { "follower" } else { "stopped" }, crashes),
        Life::Unknown => (false, "silent", 0),
    };
    NodeView { up, role: role.into(), crashes: crashes.max(last.crashes), ..last }
}

/// Pairs that refuse each other, both ways: it takes only one of the two.
fn cuts(nodes: &[(NodeId, Option<Status>, Life)], shown: &[NodeView], old: &View) -> Vec<(u8, u8)> {
    let mut cuts = BTreeSet::new();
    for (id, status, _) in nodes {
        for other in status.iter().flat_map(|s| &s.refuses) {
            cuts.extend([(on_page(*id), on_page(*other)), (on_page(*other), on_page(*id))]);
        }
    }
    // One that is stuck has not changed its mind.
    if shown.iter().any(|n| n.up && !answers(n)) {
        cuts.extend(&old.cuts);
    }
    cuts.into_iter().collect()
}

fn totals(status: &Status, view: &View, old: &Totals) -> Totals {
    let Stats { ready, leased, waiting, paused, done, tokens_used, takeovers, fenced, .. } = status.stats;
    let term = view.nodes.iter().map(|n| n.term).max().unwrap_or(0);
    Totals {
        runs_done: done,
        runs_open: ready + leased + waiting + paused,
        crashes: view.nodes.iter().map(|n| u64::from(n.crashes)).sum(),
        elections: term.max(old.elections),
        takeovers,
        fenced,
        tokens: tokens_used,
        tokens_saved: status.tokens_saved.max(old.tokens_saved),
        ..old.clone()
    }
}

/// The model keeps no books, so only the bank and the mail office can be shown.
fn services(audit: Option<Audit>, old: &[ServiceView]) -> Vec<ServiceView> {
    let Some(audit) = audit else {
        return old.iter().map(|s| ServiceView { up: false, ..s.clone() }).collect();
    };
    let mut keys = BTreeSet::new();
    let service = |id: &str| ServiceView { id: id.into(), up: true, ..ServiceView::default() };
    let (mut bank, mut mail) = (service("bank"), service("mail"));
    for line in &audit.lines {
        let (service, key, happened) = match &line.event {
            Event::Transfer { order, result } => (&mut bank, &order.key, result.is_ok()),
            Event::Mailed(m) => (&mut mail, &m.key, true),
            Event::Fenced(f) => (&mut mail, &f.key, false),
            Event::Opened(_) => continue,
        };
        service.calls += 1;
        if happened {
            service.effects += 1;
            service.duplicates += u64::from(!keys.insert(key));
        }
    }
    mail.absorbed = audit.absorbed_mail;
    bank.absorbed = audit.absorbed.saturating_sub(audit.absorbed_mail);
    vec![bank, mail]
}

type News = Vec<(&'static str, String, Vec<String>)>;

impl Seen {
    fn compare(&mut self, old: &View, new: &View, news: &mut News) {
        for (a, b) in old.nodes.iter().zip(&new.nodes) {
            let mut say = |kind, text: &str| {
                news.push((kind, format!("Bowl {} {text}.", b.id + 1), vec![format!("n{}", b.id)]));
            };
            let crashed = b.crashes > a.crashes;
            if crashed {
                say("crash", "broke");
            } else if b.role != a.role && matches!(b.role.as_str(), "stopped" | "silent") {
                say("info", if b.role == "stopped" { "was stopped" } else { "does not answer" });
            }
            if answers(b) && (crashed || !answers(a)) {
                if crashed || !matches!(a.role.as_str(), "stopped" | "silent") {
                    say("restart", "is mended and has read its journal");
                } else {
                    say("info", "answers again");
                }
            }
            if answers(b) && b.role == "leader" && (a.role != "leader" || a.term != b.term) {
                say("leader", &format!("leads now, in term {}", b.term));
            }
            if b.up && b.first_index > a.first_index {
                say("snapshot", &format!("folded its journal up to entry {} into a snapshot", b.first_index - 1));
            }
        }
        match (old.cuts.is_empty(), new.cuts.is_empty()) {
            (true, false) => news.push(("partition", "The network is cut.".into(), Vec::new())),
            (false, true) => news.push(("heal", "The network is whole again.".into(), Vec::new())),
            _ => {}
        }
        for b in new.workers.iter().filter(|w| self.ours.contains(&w.id)) {
            let Some(a) = old.workers.iter().find(|w| w.id == b.id) else { continue };
            let (kind, text) = match (a.state.as_str(), b.state.as_str()) {
                (was, now) if was == now => continue,
                (_, "down") => ("crash", "is gone"),
                (_, "paused") => ("info", "is frozen"),
                ("down", _) => ("restart", "is back and remembers nothing"),
                ("paused", _) => ("info", "wakes up and believes nothing has changed"),
                _ => continue,
            };
            news.push((kind, format!("Worker {} {text}.", b.id), vec![format!("w{}", b.id)]));
        }
        let taken_over = new.totals.takeovers > old.totals.takeovers;
        for b in new.runs.iter().rev() {
            let id = b.id;
            let mut say = |kind, text: String| news.push((kind, text, vec![format!("r{id}")]));
            let Some(a) = old.runs.iter().find(|r| r.id == id) else {
                // Without this, runs that slid back into the newest 40 would look new.
                if old.runs.iter().all(|r| r.id < id) {
                    say("submit", format!("Run {id} is accepted: {}.", b.title));
                }
                continue;
            };
            // A run that waited, or whose step failed, comes back with a new epoch too. Then its journal says so, or
            // at least the step was tried once more, and only the count of the cluster can tell.
            let parked = b.steps.iter().skip(a.steps.len()).any(|s| s.kind == "wait")
                || b.steps.last().is_some_and(|s| s.state == "backoff");
            let again = a.steps.iter().zip(&b.steps).any(|(a, b)| b.attempts > a.attempts);
            if b.epoch == a.epoch {
                if let ("ready", Some(before), false) = (b.status.as_str(), a.worker, parked) {
                    self.left.insert(id, before);
                }
            } else if let Some(before) =
                self.left.remove(&id).or(a.worker.filter(|_| !parked && (!again || taken_over)))
            {
                let step = a.steps.iter().filter(|s| matches!(s.state.as_str(), "done" | "failed")).count() + 1;
                let note = match b.worker {
                    Some(now) if now == before => format!("Worker {now} came back and went on at step {step}."),
                    Some(now) => format!("Worker {before} went silent. Worker {now} went on at step {step}."),
                    None => format!("Worker {before} went silent. Another one went on at step {step}."),
                };
                say("takeover", format!("Run {id}: {note}"));
                self.notes.insert(id, (new.now, note));
            }
            if b.needs_approval && !a.needs_approval {
                say("approval", format!("Run {id} needs a person to say yes."));
            }
            for (i, step) in b.steps.iter().enumerate() {
                let (name, before) = (&step.name, a.steps.get(i).map_or("", |s| &s.state));
                match step.state.as_str() {
                    "in_doubt" if before != "in_doubt" => say("in_doubt", format!("Run {id}: did {name} happen?")),
                    "done" if before == "in_doubt" => say("resolved", format!("Run {id}: {name} had happened.")),
                    "done" if before != "done" && matches!(step.kind.as_str(), "keyed" | "at_most_once") => {
                        say("effect", format!("Run {id}: {name} is done."));
                    }
                    _ => {}
                }
            }
            if a.status != b.status && matches!(b.status.as_str(), "done" | "failed" | "cancelled") {
                self.notes.remove(&id);
                let (kind, how) = if b.status == "done" { ("done", "is done") } else { ("failed", "gave up") };
                say(kind, format!("Run {id} {how}: {}", b.result.as_deref().unwrap_or_default()));
            }
        }
        self.notes.retain(|id, _| new.runs.iter().any(|r| r.id == *id));
        self.left.retain(|id, _| new.runs.iter().any(|r| r.id == *id && r.status == "ready"));
    }
}

/// The most urgent thing first, in the words the simulator uses. `news`: a run that was taken over just now.
fn headline(view: &View, news: Option<(RunId, &str)>) -> Headline {
    let say = |title: String, detail: String| Headline { title, detail };
    if let Some(v) = view.violations.last() {
        return say("A promise is broken.".into(), format!("{}.", capital(&v.text)));
    }
    let up: Vec<&NodeView> = view.nodes.iter().filter(|n| answers(n)).collect();
    let (all, majority) = (view.nodes.len(), view.nodes.len() / 2 + 1);
    if up.is_empty() {
        return say("No bowl answers.".into(), "What was written down is still on disk.".into());
    }
    if up.len() < majority {
        let missing = majority - up.len();
        let detail = format!("Nothing is lost, but nothing moves until {missing} more can vote.");
        return say(format!("Only {} of {all} bowls answer. That is too few.", up.len()), detail);
    }
    let reached =
        |id: u8| up.iter().map(|n| n.id).filter(|other| !view.cuts.contains(&(id, *other))).collect::<Vec<_>>();
    let leader = up.iter().filter(|n| n.role == "leader").max_by_key(|n| n.term);
    let ruled = leader.is_some_and(|n| reached(n.id).len() >= majority);
    if !view.cuts.is_empty() {
        let detail = match leader {
            Some(n) if ruled => {
                let with = reached(n.id);
                let rest: Vec<u8> = up.iter().map(|n| n.id).filter(|id| !with.contains(id)).collect();
                let name = capital(&bowls(&[n.id]));
                match rest.as_slice() {
                    [] => format!("{name} still reaches everybody who is up, so work goes on."),
                    rest => format!(
                        "{name} leads the bigger side and work goes on. {} cannot follow until the cut heals.",
                        capital(&bowls(rest))
                    ),
                }
            }
            _ if up.iter().any(|n| reached(n.id).len() >= majority) => "The bigger side is choosing a leader.".into(),
            _ => "No side has more than half of the bowls, so nothing new can be agreed on.".into(),
        };
        return say("The network is cut.".into(), detail);
    }
    if !ruled {
        return say("The bowls have no leader.".into(), "They are choosing one.".into());
    }
    let open = || view.runs.iter().filter(|r| r.result.is_none());
    if let Some(run) = open().find(|r| r.steps.last().is_some_and(|s| s.state == "in_doubt")) {
        let detail = format!("Run {} lost its worker while sending. The next one asks before it acts.", run.id);
        return say("Did the mail go out?".into(), detail);
    }
    if let Some((id, note)) = news {
        return say(format!("Run {id} goes on."), note.into());
    }
    let state = |wanted: &str| view.workers.iter().find(|w| w.state == wanted);
    if let Some(w) = state("down").or(state("paused")) {
        let title = if w.state == "down" { "is gone" } else { "is frozen" };
        let detail = if view.workers.iter().all(|w| matches!(w.state.as_str(), "down" | "paused")) {
            "Nobody is left to work. The runs wait, and nothing is forgotten."
        } else if w.run.is_some() {
            "As soon as its lease runs out, another worker takes over."
        } else {
            "The others do the work."
        };
        return say(format!("Worker {} {title}.", w.id), detail.into());
    }
    let missing: Vec<&NodeView> = view.nodes.iter().filter(|n| !answers(n)).collect();
    if let Some(first) = missing.first() {
        let ids: Vec<u8> = missing.iter().map(|n| n.id).collect();
        let (names, are) = (bowls(&ids), if ids.len() == 1 { "is" } else { "are" });
        let title = match first.role.as_str() {
            _ if missing.iter().any(|n| n.role != first.role) => format!("No answer from {names}."),
            "silent" => format!("No answer from {names}."),
            "stopped" => format!("{} {are} stopped.", capital(&names)),
            _ => format!("{} {are} in pieces.", capital(&names)),
        };
        let detail = format!("The other {} hold the same journal, so work goes on.", up.len());
        return say(title, detail);
    }
    if let Some(run) = open().find(|r| r.needs_approval) {
        let detail =
            format!("Run {} waits for a person. It keeps no worker busy, but it does not wait for ever.", run.id);
        return say("Somebody has to say yes.".into(), detail);
    }
    match view.totals.runs_open {
        0 if all == 1 => say("All is calm.".into(), "One bowl holds the journal, all by itself.".into()),
        0 => say("All is calm.".into(), format!("All {all} bowls hold the same journal.")),
        1 => say("One run is under way.".into(), "Every step is written down before it is taken.".into()),
        n => say(format!("{n} runs are under way."), "Every step is written down before it is taken.".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kintsugi_core::engine::{RunStatus, StepKind, StepRecord, StepState};

    /// A node: id, role, term, entries applied, digest.
    type Told<'a> = (u8, &'a str, u64, u64, &'a str);

    fn look(now: u64, nodes: &[Told]) -> Look {
        let status = |&(id, role, term, applied, _): &Told| {
            let node =
                NodeView { id, up: true, role: role.into(), term, applied, last_index: applied, ..NodeView::default() };
            (id, (term > 0).then(|| Status { node, ..Status::default() }), Life::Unknown)
        };
        let digests = nodes.iter().filter(|n| n.2 > 0).map(|n| (n.3, n.4.to_owned())).collect();
        let nodes = nodes.iter().map(status).collect();
        Look { now, clock: 0, nodes, workers: BTreeMap::new(), runs: Some(Vec::new()), audit: None, digests }
    }

    /// Nodes 1 to 3, the first of them leading, and one of them as the system sees it while it does not answer.
    fn without(now: u64, id: u8, life: Life) -> Look {
        let role = |n| if n == 1 { "leader" } else { "follower" };
        let mut look = look(now, &[1, 2, 3].map(|n| (n, role(n), if n == id { 0 } else { 4 }, 9, "aa")));
        look.nodes.iter_mut().filter(|n| n.0 == id).for_each(|n| n.2 = life);
        look
    }

    fn told(view: &View) -> Vec<(&str, &str)> {
        view.events.iter().skip(1).map(|e| (e.kind.as_str(), e.text.as_str())).collect()
    }

    #[test]
    fn events_are_differences_and_number_on() {
        let mut seen = Seen::default();
        seen.add(look(1, &[(1, "leader", 4, 9, "aa"), (2, "follower", 4, 9, "aa")]));
        seen.add(look(2, &[(1, "", 0, 0, ""), (2, "candidate", 5, 9, "aa")]));
        seen.add(look(3, &[(1, "", 0, 0, ""), (2, "leader", 5, 10, "bb")]));
        let view = seen.add(look(4, &[(1, "follower", 5, 10, "bb"), (2, "leader", 5, 10, "bb")]));
        let expected = [
            ("info", "Bowl 1 does not answer."),
            ("leader", "Bowl 2 leads now, in term 5."),
            ("info", "Bowl 1 answers again."),
        ];
        assert_eq!(told(&view), expected);
        assert_eq!(view.events.iter().map(|e| e.id).collect::<Vec<_>>(), [1, 2, 3, 4]);
        assert!(view.violations.is_empty());
        assert_eq!((view.nodes[1].id, view.headline.title.as_str()), (1, "All is calm."));
    }

    #[test]
    fn silence_is_a_crash_only_if_the_system_says_so() {
        let mut seen = Seen::default();
        seen.add(without(1, 0, Life::Unknown));
        let stuck = seen.add(without(2, 3, Life::Runs { frozen: false }));
        assert_eq!((stuck.nodes[2].up, stuck.nodes[2].role.as_str()), (true, "silent"));
        assert_eq!(stuck.headline.title, "No answer from bowl 3.");

        let broken = seen.add(without(3, 3, Life::Over { crashes: 1, crashed: true }));
        assert_eq!((broken.nodes[2].up, broken.nodes[2].crashes), (false, 1));
        assert_eq!(broken.headline.title, "Bowl 3 is in pieces.");
        let reading = seen.add(without(4, 3, Life::Runs { frozen: false }));
        assert_eq!((reading.nodes[2].up, reading.nodes[2].crashes), (false, 1), "it has not read its journal yet");
        let mut whole = without(5, 0, Life::Unknown);
        whole.nodes[2].1.as_mut().unwrap().node.crashes = 1;
        seen.add(whole);

        let mut stopped = without(6, 3, Life::Over { crashes: 1, crashed: false });
        stopped.workers.insert(1, Life::Runs { frozen: true });
        let view = seen.add(stopped);
        assert_eq!((view.nodes[2].role.as_str(), view.workers[0].state.as_str()), ("stopped", "paused"));
        let expected = [
            ("info", "Bowl 3 does not answer."),
            ("crash", "Bowl 3 broke."),
            ("restart", "Bowl 3 is mended and has read its journal."),
            ("info", "Bowl 3 was stopped."),
        ];
        assert_eq!(told(&view), expected);
    }

    #[test]
    fn a_cut_shows_from_either_side_and_says_who_goes_on() {
        let mut seen = Seen::default();
        seen.add(without(1, 0, Life::Unknown));
        let mut cut = without(2, 0, Life::Unknown);
        for id in [1, 2] {
            cut.nodes[id - 1].1.as_mut().unwrap().refuses = vec![3];
        }
        let view = seen.add(cut);
        assert_eq!(view.cuts, [(0, 2), (1, 2), (2, 0), (2, 1)]);
        let detail = "Bowl 1 leads the bigger side and work goes on. Bowl 3 cannot follow until the cut heals.";
        assert_eq!((view.headline.title.as_str(), view.headline.detail.as_str()), ("The network is cut.", detail));
        let view = seen.add(without(3, 0, Life::Unknown));
        assert_eq!(told(&view), [("partition", "The network is cut."), ("heal", "The network is whole again.")]);
    }

    /// Whoever folds its journal forgets the entries, but they are still in the record.
    #[test]
    fn a_folded_entry_keeps_its_term() {
        let with = |now, last: u64, tail: &[u64]| {
            let mut look = without(now, 0, Life::Unknown);
            for status in look.nodes.iter_mut().filter_map(|n| n.1.as_mut()) {
                (status.node.last_index, status.node.commit) = (last, last - 1);
                status.node.tail_terms = tail.to_vec();
            }
            look
        };
        let mut seen = Seen::default();
        assert_eq!(seen.add(with(1, 40, &[2, 2, 3])).nodes[0].tail_terms, [2, 2, 3], "nobody knows more");
        assert_eq!(seen.add(with(2, 42, &[4, 4])).nodes[0].tail_terms, [4, 4], "nobody saw what 40 became");
        let long: Vec<u64> = (0..24).map(|i| 4 + i / 12).collect();
        seen.add(with(3, 66, &long));
        let view = seen.add(with(4, 68, &[5]));
        assert_eq!(view.nodes[2].tail_terms, [&long[2..], &[5, 5]].concat(), "67 lies between two entries of term 5");
        assert_eq!(seen.add(with(5, 70, &[6])).nodes[2].tail_terms, [6], "69 can be of term 5 or 6");
    }

    #[test]
    fn a_repeat_is_shown_where_it_was_refused() {
        let audit = Audit { lines: Vec::new(), balances: BTreeMap::new(), absorbed: 3, absorbed_mail: 1 };
        let shown: Vec<_> = services(Some(audit), &[]).into_iter().map(|s| (s.id, s.absorbed)).collect();
        assert_eq!(shown, [("bank".to_owned(), 2), ("mail".to_owned(), 1)]);
    }

    #[test]
    fn two_leaders_or_two_states_are_reported_once() {
        let mut seen = Seen::default();
        for now in 1..4 {
            seen.add(look(now, &[(1, "leader", 4, 9, "aa"), (2, "leader", 4, 9, "ab")]));
        }
        let rules: Vec<_> = seen.view.violations.iter().map(|v| v.rule.as_str()).collect();
        assert_eq!(rules, ["election_safety", "state_machine_safety"]);
        assert_eq!(seen.view.headline.title, "A promise is broken.");
    }

    #[test]
    fn a_leader_must_hold_all_that_was_settled() {
        let settled = |commit, mut look: Look| {
            look.nodes.iter_mut().filter_map(|n| n.1.as_mut()).for_each(|s| s.node.commit = commit);
            look
        };
        let mut seen = Seen::default();
        seen.add(settled(9, look(1, &[(1, "leader", 4, 9, "aa"), (2, "follower", 4, 9, "aa")])));
        // Woke up from a long pause and does not know that somebody else was chosen.
        seen.leaders.insert(5, 1);
        let view = seen.add(settled(7, look(2, &[(1, "leader", 4, 7, "bb"), (2, "", 0, 0, "")])));
        assert!(view.violations.is_empty());
        let view = seen.add(settled(7, look(3, &[(1, "leader", 6, 7, "bb"), (2, "", 0, 0, "")])));
        assert_eq!(view.violations[0].rule, "leader_completeness");
    }

    #[test]
    fn a_takeover_is_told_even_if_the_run_is_over_by_then() {
        let run = |epoch, status| {
            // The wait is over and has nothing to do with it.
            let step = |name: &str, kind, state| StepRecord {
                seq: 0,
                name: name.into(),
                kind,
                input: String::new(),
                attempts: 1,
                tokens: 0,
                started_at: 0,
                ended_at: None,
                state,
            };
            Run {
                id: 5,
                key: "k".into(),
                agent: "trip".into(),
                input: "{}".into(),
                parent: None,
                status,
                epoch,
                token_budget: 9,
                tokens_used: 0,
                journal: vec![
                    step("a", Some(StepKind::Keyed), StepState::Done(Ok("1".into()))),
                    step("b", None, StepState::Done(Ok(String::new()))),
                ],
                mailbox: BTreeMap::new(),
                created_at: 0,
                ended_at: None,
            }
        };
        let at = |now, takeovers, run| {
            let mut look = without(now, 0, Life::Unknown);
            look.nodes.iter_mut().filter_map(|n| n.1.as_mut()).for_each(|s| s.stats.takeovers = takeovers);
            Look { runs: Some(vec![run]), ..look }
        };
        let mut seen = Seen::default();
        seen.add(at(1, 0, run(1, RunStatus::Leased { worker: 1, until: 0 })));
        let view = seen.add(at(2, 1, run(2, RunStatus::Done(Ok("fine".into())))));
        let text = "Run 5: Worker 1 went silent. Another one went on at step 3.";
        assert_eq!(told(&view), [("takeover", text), ("done", "Run 5 is done: fine")]);

        // What a person has to decide has a deadline, by the clock on the wall.
        let mut asks = run(3, RunStatus::Waiting);
        let approve = StepState::AwaitingSignal { name: "approve".into(), until: Some(150_500) };
        asks.journal.push(StepRecord { name: "signal:approve".into(), state: approve, ..asks.journal[1].clone() });
        let view = Seen::default().add(Look { clock: 30_000, ..at(1, 0, asks) });
        assert_eq!((view.runs[0].needs_approval, view.runs[0].note.as_deref()), (true, Some("Decide within 121 s.")));

        // The others were busy at first, and the count of takeovers was read a moment too early.
        let mut seen = Seen::default();
        seen.add(at(1, 0, run(1, RunStatus::Leased { worker: 1, until: 0 })));
        seen.add(at(2, 0, run(1, RunStatus::Ready)));
        seen.add(at(3, 0, run(1, RunStatus::Ready)));
        let view = seen.add(at(4, 0, run(2, RunStatus::Leased { worker: 2, until: 0 })));
        assert_eq!(told(&view), [("takeover", "Run 5: Worker 1 went silent. Worker 2 went on at step 3.")]);
    }
}
