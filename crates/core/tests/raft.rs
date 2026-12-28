//! Raft under test: a small cluster whose every step is checked against the rules of the paper, first in
//! hand-written situations, then in thousands of random ones.
//!
//! `cargo test -p kintsugi-core --features mutants` also proves that the rules can be broken: each known-bad
//! variant must be caught by the same scenario and the same checks that the correct build passes.
use kintsugi_core::engine::{Command, Engine, Envelope};
use kintsugi_core::mutants::Mutants;
use kintsugi_core::raft::*;
use kintsugi_core::rng::Rng;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, VecDeque};
use std::rc::Rc;

const ELECTION: u32 = 10;

fn config(id: NodeId, nodes: usize) -> Config {
    Config {
        id,
        voters: (0..nodes as NodeId).collect(),
        election_ticks: ELECTION,
        heartbeat_ticks: 2,
        max_batch: 64,
        seed: 7,
        mutants: Mutants::NONE,
    }
}

fn command(n: u64) -> Envelope {
    Envelope { client: 0, seq: n, now: n, cmd: Command::Tick }
}

fn entry(term: Term, index: Index) -> Entry {
    Entry { term, index, payload: Payload::Cmd(command(index)) }
}

fn append(term: Term, prev: (Index, Term), entries: Vec<Entry>, commit: Index) -> Msg {
    Msg::Append { term, prev_index: prev.0, prev_term: prev.1, entries, commit, round: 1 }
}

// ---------------------------------------------------------------- the checks

/// What the whole cluster has decided so far, and the first rule somebody broke.
#[derive(Default)]
struct Oracle {
    leaders: BTreeMap<Term, NodeId>,
    /// What the newest leader knew of its followers' disks. As long as disks keep their word it only grows.
    progress: (Term, Vec<(NodeId, Index)>),
    /// Every entry that ever was on a disk: what it holds, and the term of the entry before it.
    logged: BTreeMap<(Index, Term), (Payload, Option<Term>)>,
    decided: Vec<Entry>,
    /// Engine digest after each decided entry.
    digests: Vec<u64>,
    /// Open reads: who was asked, and what was decided before that.
    reads: BTreeMap<u64, (usize, Index)>,
    answered: u64,
    snapshots: u64,
    violation: Option<String>,
}

impl Oracle {
    fn require(&mut self, holds: bool, rule: &str, detail: impl Fn() -> String) {
        if !holds && self.violation.is_none() {
            self.violation = Some(format!("{rule}: {}", detail()));
        }
    }
}

// ---------------------------------------------------------------- the cluster

struct Node {
    raft: Option<Raft>,
    disk: Durable,
    engine: Engine,
    applied: Index,
    /// What it knew to be decided when it was last looked at.
    commit: Index,
    /// Taken from Raft, not on disk yet.
    busy: Option<(Writes, Work)>,
}

type Filter = Box<dyn Fn(NodeId, NodeId, &Msg) -> bool>;

struct Cluster {
    configs: Vec<Config>,
    nodes: Vec<Node>,
    wire: Vec<(NodeId, NodeId, Msg)>,
    /// Messages for which this holds are lost.
    lose: Filter,
    ops: u64,
    oracle: Oracle,
}

impl Cluster {
    fn new(nodes: usize) -> Cluster {
        Cluster::with(nodes, |_| {})
    }

    fn with(nodes: usize, tune: impl Fn(&mut Config)) -> Cluster {
        let configs: Vec<Config> = (0..nodes)
            .map(|id| {
                let mut cfg = config(id as NodeId, nodes);
                tune(&mut cfg);
                cfg
            })
            .collect();
        let start = |cfg: &Config| Node {
            raft: Some(Raft::new(cfg.clone(), Durable::default())),
            disk: Durable::default(),
            engine: Engine::default(),
            applied: 0,
            commit: 0,
            busy: None,
        };
        let nodes = configs.iter().map(start).collect();
        Cluster {
            configs,
            nodes,
            wire: vec![],
            lose: Box::new(|_, _, _| false),
            ops: 0,
            oracle: Oracle::default(),
        }
    }

    fn raft(&self, n: usize) -> &Raft {
        self.nodes[n].raft.as_ref().expect("node is down")
    }
    fn raft_mut(&mut self, n: usize) -> &mut Raft {
        self.nodes[n].raft.as_mut().expect("node is down")
    }
    fn up(&self, n: usize) -> bool {
        self.nodes[n].raft.is_some()
    }
    fn is_leader(&self, n: usize) -> bool {
        self.nodes[n].raft.as_ref().is_some_and(|r| r.role() == Role::Leader)
    }
    /// The leader of the newest term; a deposed one may not know yet.
    fn leader(&self) -> Option<usize> {
        (0..self.nodes.len()).filter(|n| self.is_leader(*n)).max_by_key(|n| self.raft(*n).term())
    }
    fn on_disk(&self, n: usize, e: &Entry) -> bool {
        let disk = &self.nodes[n].disk;
        disk.snapshot.as_ref().is_some_and(|s| s.last_index >= e.index)
            || term_on_disk(disk, e.index) == Some(e.term)
    }

    // Inputs.

    fn tick(&mut self, n: usize) {
        self.raft_mut(n).tick();
        self.watch(n);
    }
    fn propose(&mut self, n: usize) -> Option<(Term, Index)> {
        let op = command(self.ops + 1);
        let placed = self.raft_mut(n).propose(op).ok()?;
        self.ops += 1;
        Some(placed)
    }
    fn read(&mut self, n: usize) -> Option<u64> {
        let ctx = self.ops + 1;
        self.raft_mut(n).read_index(ctx).ok()?;
        self.ops += 1;
        self.oracle.reads.insert(ctx, (n, self.oracle.decided.len() as Index));
        Some(ctx)
    }
    fn deliver(&mut self, k: usize) {
        let (from, to, msg) = self.wire.remove(k);
        if !(self.lose)(from, to, &msg) && self.up(to as usize) {
            self.raft_mut(to as usize).step(from, msg);
            self.watch(to as usize);
        }
    }

    // The host.

    /// Takes a `Ready`, if there is one, and starts writing.
    fn begin(&mut self, n: usize) -> bool {
        let Some(raft) = self.nodes[n].raft.as_mut().filter(|r| r.has_ready()) else { return false };
        let ready = raft.ready();
        self.oracle.require(!ready.is_empty(), "has_ready", || format!("node {n} had nothing after all"));
        self.nodes[n].busy = Some(halves(ready));
        true
    }

    /// The write is durable: sends, applies, answers and acknowledges.
    fn finish(&mut self, n: usize) {
        let Some((writes, work)) = self.nodes[n].busy.take() else { return };
        let node = &mut self.nodes[n];
        write(&mut node.disk, &writes, usize::MAX);
        let mut before = writes.entries.first().and_then(|e| term_on_disk(&node.disk, e.index - 1));
        for e in &writes.entries {
            let this = (e.payload.clone(), before);
            let same = *self.oracle.logged.entry((e.index, e.term)).or_insert(this.clone()) == this;
            self.oracle.require(same, "log matching", || format!("node {n} wrote another {e:?}"));
            before = Some(e.term);
        }
        self.wire.extend(work.messages.into_iter().map(|(to, msg)| (n as NodeId, to, msg)));
        if let Some(s) = work.snapshot {
            let known = self.oracle.digests.get(s.last_index as usize - 1) == Some(&s.engine.digest());
            self.oracle.require(known, "snapshot", || format!("node {n} got a wrong one at {}", s.last_index));
            self.oracle.snapshots += 1;
            node.applied = s.last_index;
            node.engine = s.engine;
        }
        for e in work.committed {
            self.apply(n, e);
        }
        for (ctx, index) in work.reads {
            let floor = self.oracle.reads.remove(&ctx).map(|(_, floor)| floor);
            let fresh = floor.is_some_and(|floor| index >= floor) && index <= self.nodes[n].applied;
            self.oracle.require(fresh, "read", || format!("node {n} read at {index}, decided was {floor:?}"));
            self.oracle.answered += 1;
        }
        for ctx in work.dropped_reads {
            let open = self.oracle.reads.remove(&ctx).is_some();
            self.oracle.require(open, "read", || format!("node {n} dropped {ctx} twice"));
        }
        self.raft_mut(n).advance();
        let applied = (self.raft(n).applied(), self.nodes[n].applied);
        self.oracle.require(applied.0 == applied.1, "applied", || format!("node {n} {applied:?}"));
        self.watch(n);
    }

    fn apply(&mut self, n: usize, e: Entry) {
        let node = &mut self.nodes[n];
        let in_order = e.index == node.applied + 1;
        node.applied = e.index;
        if let Payload::Cmd(env) = &e.payload {
            node.engine.apply(env);
        }
        let digest = node.engine.digest();
        self.oracle.require(in_order, "apply order", || format!("node {n} at {}", e.index));

        let k = e.index as usize - 1;
        if let Some(decided) = self.oracle.decided.get(k) {
            let same = *decided == e && self.oracle.digests[k] == digest;
            self.oracle.require(same, "state machine safety", || format!("node {n} applied another {e:?}"));
            return;
        }
        let copies = (0..self.nodes.len()).filter(|m| self.on_disk(*m, &e)).count();
        let durable = copies > self.nodes.len() / 2;
        self.oracle.require(durable, "durability", || format!("{} decided on {copies} disks", e.index));
        // A leader of an older term may still be around and not know this entry. A newer one must have it.
        let term = self.raft(n).term();
        for m in 0..self.nodes.len() {
            if self.is_leader(m) && self.raft(m).term() >= term {
                self.require_complete(m, std::slice::from_ref(&e));
            }
        }
        self.oracle.decided.push(e);
        self.oracle.digests.push(digest);
    }

    fn require_complete(&mut self, leader: usize, decided: &[Entry]) {
        let raft = self.nodes[leader].raft.as_ref().expect("leaders are up");
        let missing = decided
            .iter()
            .find(|e| e.index >= raft.first_index() && raft.term_at(e.index) != Some(e.term))
            .map(|e| e.index);
        self.oracle
            .require(missing.is_none(), "leader completeness", || format!("leader {leader} lacks {missing:?}"));
    }

    fn watch(&mut self, n: usize) {
        let commit = self.raft(n).commit();
        let before = std::mem::replace(&mut self.nodes[n].commit, commit);
        self.oracle.require(before <= commit, "commit", || format!("node {n} went from {before} to {commit}"));
        if !self.is_leader(n) {
            return;
        }
        let term = self.raft(n).term();
        match self.oracle.leaders.insert(term, n as NodeId) {
            None => {
                let decided = std::mem::take(&mut self.oracle.decided);
                self.require_complete(n, &decided);
                self.oracle.decided = decided;
            }
            Some(other) => self.oracle.require(other as usize == n, "election safety", || {
                format!("{other} and {n} both lead term {term}")
            }),
        }
        if term >= self.oracle.progress.0 {
            let progress = self.raft(n).progress();
            let (seen, before) = std::mem::replace(&mut self.oracle.progress, (term, progress.clone()));
            let kept = seen != term || before.iter().zip(&progress).all(|(old, new)| old <= new);
            self.oracle.require(kept, "progress", || format!("{n} went from {before:?} to {progress:?}"));
        }
    }

    /// Snapshots the engine and drops the log behind it.
    fn compact(&mut self, n: usize) {
        let node = &mut self.nodes[n];
        let raft = node.raft.as_mut().expect("node is down");
        let (last_index, Some(last_term)) = (node.applied, raft.term_at(node.applied)) else { return };
        if last_index < raft.first_index() {
            return;
        }
        let snap = Snapshot { last_index, last_term, engine: node.engine.clone() };
        node.disk.snapshot = Some(snap.clone());
        node.disk.entries.retain(|e| e.index > last_index);
        raft.compact(snap);
        let first = raft.first_index();
        self.oracle.require(first == last_index + 1, "compact", || format!("node {n} starts at {first}"));
    }

    /// Power cut. Of an unfinished write only the first `kept` records reached the disk.
    fn crash(&mut self, n: usize, kept: usize) {
        let node = &mut self.nodes[n];
        node.raft = None;
        if let Some((writes, _)) = node.busy.take() {
            write(&mut node.disk, &writes, kept);
        }
        self.oracle.reads.retain(|_, (at, _)| *at != n);
    }

    fn restart(&mut self, n: usize) {
        let node = &mut self.nodes[n];
        let raft = Raft::new(self.configs[n].clone(), node.disk.clone());
        node.engine = node.disk.snapshot.as_ref().map_or_else(Engine::default, |s| s.engine.clone());
        node.applied = raft.applied();
        node.commit = raft.commit();
        node.raft = Some(raft);
    }

    // Driving it.

    /// Lets disks and network do all their work, in order, without time passing.
    fn settle(&mut self) {
        for _ in 0..100_000 {
            for n in 0..self.nodes.len() {
                self.finish(n);
                while self.begin(n) {
                    self.finish(n);
                }
            }
            if self.wire.is_empty() {
                return;
            }
            self.deliver(0);
        }
        panic!("the cluster never falls silent");
    }

    fn run(&mut self, ticks: u32) {
        for _ in 0..ticks {
            for n in 0..self.nodes.len() {
                if self.up(n) {
                    self.tick(n);
                }
            }
            self.settle();
        }
    }

    /// Makes `n` win an election if the rules allow it: everyone else forgets its leader and keeps quiet.
    fn elect(&mut self, n: usize) -> bool {
        for m in 0..self.nodes.len() {
            for _ in 0..ELECTION {
                if m != n && self.up(m) && !self.is_leader(m) {
                    self.tick(m);
                }
            }
            self.finish(m);
            while m != n && self.begin(m) {
                self.finish(m);
            }
        }
        self.wire.retain(|(_, _, msg)| !matches!(msg, Msg::PreVote { .. }));
        for _ in 0..4 * ELECTION {
            if self.is_leader(n) {
                return true;
            }
            self.tick(n);
            self.settle();
        }
        self.is_leader(n)
    }

    fn lose(&mut self, filter: impl Fn(NodeId, NodeId, &Msg) -> bool + 'static) {
        self.lose = Box::new(filter);
    }
    fn heal(&mut self) {
        self.lose(|_, _, _| false);
    }
    /// Only nodes on the same side hear each other.
    fn split(&mut self, side: &'static [NodeId]) {
        self.lose(move |from, to, _| side.contains(&from) != side.contains(&to));
    }
    fn assert_safe(&self) {
        assert_eq!(self.oracle.violation, None);
    }
}

/// What a host may see only one after the other.
fn halves(ready: Ready) -> (Writes, Work) {
    (ready.writes().cloned().unwrap_or_default(), ready.written())
}

/// Writes the first `records` records. The snapshot is one atomic record.
fn write(disk: &mut Durable, writes: &Writes, records: usize) {
    let mut left = records;
    let mut next = || {
        let go = left > 0;
        left = left.saturating_sub(1);
        go
    };
    if let Some(s) = &writes.snapshot {
        if !next() {
            return;
        }
        disk.snapshot = Some(s.clone());
        disk.entries.clear();
    }
    for e in &writes.entries {
        if !next() {
            return;
        }
        disk.entries.retain(|old| old.index < e.index);
        disk.entries.push(e.clone());
    }
    if let Some(state) = writes.hard_state.filter(|_| next()) {
        disk.hard_state = state;
    }
}

fn term_on_disk(disk: &Durable, index: Index) -> Option<Term> {
    match &disk.snapshot {
        Some(s) if s.last_index == index => Some(s.last_term),
        None if index == 0 => Some(0),
        _ => disk.entries.iter().rev().find(|e| e.index == index).map(|e| e.term),
    }
}

/// Runs the host's part for a lone node that has nobody to talk to.
fn drain(raft: &mut Raft) -> Vec<Work> {
    let mut all = Vec::new();
    while raft.has_ready() {
        all.push(raft.ready().written());
        raft.advance();
    }
    all
}

fn replies(work: &[Work]) -> Vec<Msg> {
    work.iter().flat_map(|w| w.messages.iter().map(|(_, m)| m.clone())).collect()
}

// ---------------------------------------------------------------- the boundary with the host

#[test]
fn elects_a_leader_and_replicates() {
    for nodes in [1, 2, 3, 5, 7] {
        let mut c = Cluster::new(nodes);
        c.run(4 * ELECTION);
        let leader = c.leader().expect("nobody leads");
        for _ in 0..100 {
            c.propose(leader).unwrap();
        }
        c.run(4);
        for n in 0..nodes {
            assert_eq!(c.raft(n).leader(), Some(leader as NodeId));
            assert_eq!((c.raft(n).last_index(), c.raft(n).applied()), (101, 101));
        }
        assert_eq!(c.raft(leader).progress(), (0..nodes as NodeId).map(|n| (n, 101)).collect::<Vec<_>>());
        c.assert_safe();
    }
}

#[test]
fn one_ready_at_a_time_and_inputs_meanwhile_go_into_the_next() {
    let mut raft = Raft::new(config(0, 1), Durable::default());
    while raft.role() != Role::Leader {
        raft.tick();
    }
    drain(&mut raft);
    raft.propose(command(1)).unwrap();
    let (first, _) = halves(raft.ready());
    assert_eq!(first.entries.len(), 1);

    raft.propose(command(2)).unwrap();
    raft.propose(command(3)).unwrap();
    assert!(!raft.has_ready());
    assert!(raft.ready().is_empty());

    raft.advance();
    let (second, work) = halves(raft.ready());
    assert_eq!(second.entries.iter().map(|e| e.index).collect::<Vec<_>>(), [3, 4]);
    assert_eq!(work.committed, first.entries);
    raft.advance();
    raft.advance(); // One too many does nothing.
    assert_eq!(raft.commit(), 4);
}

#[test]
fn a_lone_node_decides_only_what_is_on_its_disk() {
    let mut raft = Raft::new(config(0, 1), Durable::default());
    while raft.role() != Role::Leader {
        raft.tick();
    }
    raft.read_index(1).unwrap();
    let (writes, work) = halves(raft.ready());
    assert_eq!((writes.entries.len(), work.committed.len(), work.reads.len()), (1, 0, 0));
    assert_eq!(writes.hard_state, Some(HardState { term: 1, voted_for: Some(0) }));
    assert_eq!(raft.commit(), 0);
    raft.advance();
    let work = raft.ready().written();
    assert_eq!((work.committed.len(), work.reads), (1, vec![(1, 1)]));
}

#[test]
fn a_leader_counts_its_own_copy_only_once_it_is_durable() {
    let mut c = Cluster::new(3);
    assert!(c.elect(0));
    c.split(&[0, 1]);
    let (_, index) = c.propose(0).unwrap();
    // The messages are out and node 1 has answered, but the host has not acknowledged its own write.
    let work = c.raft_mut(0).ready().written();
    for (to, msg) in work.messages.into_iter().filter(|(to, _)| *to == 1) {
        c.raft_mut(to as usize).step(0, msg);
    }
    for msg in replies(&drain(c.raft_mut(1))) {
        c.raft_mut(0).step(1, msg);
    }
    assert_eq!(c.raft(0).progress()[1], (1, index));
    assert_eq!(c.raft(0).commit(), index - 1);
    c.raft_mut(0).advance();
    assert_eq!(c.raft(0).commit(), index);
}

#[test]
fn a_tail_replaced_during_a_write_is_written_again() {
    let mut raft = Raft::new(config(0, 3), Durable::default());
    raft.step(1, append(1, (0, 0), (1..=5).map(|i| entry(1, i)).collect(), 0));
    let (old, _) = halves(raft.ready());
    assert_eq!(old.entries.len(), 5);
    // While 1..=5 are being written, a newer leader replaces 3..=5 with something that commits.
    raft.step(2, append(2, (2, 1), vec![entry(2, 3), entry(2, 4)], 4));
    raft.advance();
    let (new, work) = halves(raft.ready());
    assert_eq!(new.entries, [entry(2, 3), entry(2, 4)]);
    assert_eq!(work.committed, [entry(1, 1), entry(1, 2), entry(2, 3), entry(2, 4)]);
    assert_eq!(new.hard_state, Some(HardState { term: 2, voted_for: None }));
}

#[test]
fn restarts_from_what_is_on_disk() {
    let mut c = Cluster::new(3);
    assert!(c.elect(0));
    for _ in 0..20 {
        c.propose(0).unwrap();
        c.settle();
    }
    c.run(2);
    c.compact(1);
    c.propose(0).unwrap();
    c.run(2);
    for n in 0..3 {
        let before = (c.raft(n).hard_state(), c.raft(n).entries().to_vec(), c.raft(n).first_index());
        c.crash(n, 0);
        c.restart(n);
        let raft = c.raft(n);
        assert_eq!((raft.hard_state(), raft.entries().to_vec(), raft.first_index()), before);
        assert_eq!((raft.role(), raft.commit()), (Role::Follower, raft.first_index() - 1));
    }
    c.run(4 * ELECTION);
    assert_eq!(c.oracle.decided.len() as Index, c.raft(c.leader().unwrap()).commit());
    c.assert_safe();
}

#[test]
fn a_disk_with_leftovers_and_holes_is_cut_back_to_what_makes_sense() {
    let snapshot = Snapshot { last_index: 3, last_term: 1, engine: Engine::default() };
    let disk = Durable {
        hard_state: HardState { term: 1, voted_for: Some(2) },
        snapshot: Some(snapshot),
        entries: vec![entry(1, 2), entry(1, 3), entry(1, 4), entry(2, 5), entry(2, 7)],
    };
    let raft = Raft::new(config(0, 3), disk);
    assert_eq!((raft.first_index(), raft.last_index(), raft.commit()), (4, 5, 3));
    // Entry 5 made it to disk, the hard state written with it did not.
    assert_eq!(raft.hard_state(), HardState { term: 2, voted_for: None });
}

#[test]
fn state_survives_serialization() {
    let mut c = Cluster::new(3);
    assert!(c.elect(0));
    c.propose(0).unwrap();
    c.settle();
    c.compact(0);
    c.read(0).unwrap();
    c.propose(0).unwrap();
    c.begin(0);
    let bytes = postcard::to_stdvec(c.raft(0)).unwrap();
    assert_eq!(&postcard::from_bytes::<Raft>(&bytes).unwrap(), c.raft(0));
}

// ---------------------------------------------------------------- elections

#[test]
fn no_choice_of_timers_keeps_a_healthy_cluster_electing() {
    for election_ticks in [0, 1, 2, 3, 10] {
        for heartbeat_ticks in [0, 1, 2, 9, 10, 15, u32::MAX] {
            let mut c = Cluster::with(3, |cfg| {
                cfg.election_ticks = election_ticks;
                cfg.heartbeat_ticks = heartbeat_ticks;
            });
            c.run(20 * ELECTION);
            let (leader, term) = (c.leader().expect("nobody leads"), c.oracle.progress.0);
            c.run(100 * ELECTION);
            let after = (c.leader(), c.raft(leader).term(), c.raft(leader).commit());
            assert_eq!(after, (Some(leader), term, c.raft(leader).last_index()));
            assert!(after.2 > 0, "{election_ticks} and {heartbeat_ticks}");
        }
    }
}

#[test]
fn a_node_that_was_cut_off_does_not_disturb() {
    let mut c = Cluster::new(5);
    assert!(c.elect(0));
    let term = c.raft(0).term();
    c.split(&[3, 4]);
    c.run(50 * ELECTION);
    assert_eq!(c.raft(4).term(), term, "pre-vote must not raise the term");
    c.heal();
    c.run(4 * ELECTION);
    assert_eq!((c.leader(), c.raft(0).term()), (Some(0), term));
    assert_eq!(c.raft(4).leader(), Some(0));
    c.assert_safe();
}

#[test]
fn a_leader_that_is_only_heard_or_only_hears_loses_its_office() {
    for deaf in [true, false] {
        let mut c = Cluster::new(3);
        assert!(c.elect(0));
        c.lose(move |from, to, _| if deaf { to == 0 } else { from == 0 });
        c.run(ELECTION + 1);
        assert!(!c.is_leader(0), "deaf: {deaf}");
        c.run(6 * ELECTION);
        assert!(matches!(c.leader(), Some(1 | 2)), "deaf: {deaf}");
        c.assert_safe();
    }
}

#[test]
fn a_follower_that_cannot_hear_the_leader_does_not_unseat_it() {
    let mut c = Cluster::new(3);
    assert!(c.elect(0));
    let term = c.raft(0).term();
    c.lose(|from, to, _| (from, to) == (0, 2));
    c.run(20 * ELECTION);
    assert_eq!((c.leader(), c.raft(0).term()), (Some(0), term));
}

#[test]
fn a_node_with_a_newer_term_is_not_locked_out() {
    let mut c = Cluster::new(3);
    assert!(c.elect(0));
    c.crash(2, 0);
    c.nodes[2].disk.hard_state = HardState { term: 9, voted_for: Some(2) };
    c.restart(2);
    c.run(6 * ELECTION);
    let leader = c.leader().unwrap();
    assert!(c.raft(leader).term() > 9);
    assert!((0..3).all(|n| c.raft(n).leader() == Some(leader as NodeId)));
    c.assert_safe();
}

#[test]
fn votes_need_a_current_log_and_silence_from_the_leader() {
    let mut raft = Raft::new(config(0, 3), Durable::default());
    raft.step(1, append(3, (0, 0), vec![entry(2, 1), entry(3, 2)], 0));
    drain(&mut raft);
    let ask = |raft: &mut Raft, msg| {
        raft.step(2, msg);
        replies(&drain(raft)).pop()
    };
    let current = Msg::PreVote { term: 4, last_index: 2, last_term: 3 };
    let refused = Some(Msg::PreVoteResp { term: 3, granted: false });
    assert_eq!(ask(&mut raft, current.clone()), refused, "the leader was just heard");
    assert_eq!(ask(&mut raft, Msg::Vote { term: 4, last_index: 2, last_term: 3 }), None);
    assert_eq!(raft.term(), 3, "a late candidate must not raise the term of a working group");
    for _ in 0..ELECTION {
        raft.tick();
    }
    drain(&mut raft);
    let behind = Msg::PreVote { term: 4, last_index: 9, last_term: 2 };
    assert_eq!(ask(&mut raft, behind), refused, "a longer log of an older term is not newer");
    assert_eq!(ask(&mut raft, current), Some(Msg::PreVoteResp { term: 4, granted: true }));
    assert_eq!(raft.hard_state().term, 3, "a pre-vote promises nothing");
}

/// Node 0 votes for 1 in term 5, loses power, and is asked by 2 in the same term. Returns its two answers.
fn vote_restart_vote(mutants: Mutants) -> (bool, bool) {
    let cfg = Config { mutants, ..config(0, 3) };
    let mut disk = Durable::default();
    let mut vote = |from| {
        let mut raft = Raft::new(cfg.clone(), disk.clone());
        raft.step(from, Msg::Vote { term: 5, last_index: 0, last_term: 0 });
        let (writes, work) = halves(raft.ready());
        write(&mut disk, &writes, usize::MAX);
        work.messages == [(from, Msg::VoteResp { term: 5, granted: true })]
    };
    (vote(1), vote(2))
}

#[test]
fn a_vote_survives_a_power_cut() {
    assert_eq!(vote_restart_vote(Mutants::NONE), (true, false));
}

/// The pre-vote has looked at the logs already, but not every voter took part in it, and logs grow.
#[test]
fn a_vote_goes_only_to_a_log_that_is_as_new() {
    let disk = Durable {
        hard_state: HardState { term: 2, voted_for: None },
        entries: vec![entry(1, 1), entry(2, 2), entry(2, 3)],
        ..Durable::default()
    };
    let asked = [(2, 3, true), (2, 4, true), (3, 1, true), (2, 2, false), (1, 9, false), (0, 0, false)];
    for (last_term, last_index, granted) in asked {
        let mut raft = Raft::new(config(0, 3), disk.clone());
        raft.step(1, Msg::Vote { term: 3, last_index, last_term });
        let answer = Msg::VoteResp { term: 3, granted };
        assert_eq!(raft.ready().written().messages, [(1, answer)], "{last_index} of term {last_term}");
    }
}

/// Node 1 votes for node 0 in term 1, and its answer is slow. Node 0 stands again in term 2, which node 2 wins with the
/// vote of node 1. Then the old answer arrives.
#[test]
fn a_late_vote_does_not_count_in_a_later_term() {
    let mut c = Cluster::new(3);
    let stand = |c: &mut Cluster, node: usize, term: Term| {
        for _ in 0..4 * ELECTION {
            if c.raft(node).term() == term {
                return;
            }
            c.tick(node);
            c.settle();
        }
        panic!("node {node} never got to term {term}");
    };
    let voted = Rc::new(Cell::new(None));
    let slow = voted.clone();
    c.lose(move |from, to, msg| {
        if (from, to) == (1, 0) && matches!(msg, Msg::VoteResp { .. }) {
            slow.set(Some(msg.clone()));
        }
        matches!(msg, Msg::VoteResp { .. })
    });
    stand(&mut c, 0, 1);
    let late = voted.take().unwrap();
    assert_eq!(late, Msg::VoteResp { term: 1, granted: true });
    // The others still say that node 0 could win, but its next request for votes does not get through.
    c.lose(|from, _, msg| from == 0 && matches!(msg, Msg::Vote { .. }));
    stand(&mut c, 0, 2);
    c.split(&[0]);
    stand(&mut c, 2, 2);
    assert!(c.is_leader(2));

    c.heal();
    c.raft_mut(0).step(1, late);
    c.watch(0);
    assert_eq!((c.raft(0).role(), c.raft(0).term()), (Role::Candidate, 2));
    c.assert_safe();
}

/// Node 0 asks for pre-votes for term 2. What is still on its way are answers to its last campaign, for term 1.
#[test]
fn late_answers_do_not_count_in_the_next_campaign() {
    let mut raft = Raft::new(config(0, 3), Durable::default());
    let campaign = |raft: &mut Raft| {
        for _ in 0..2 * ELECTION {
            raft.tick();
        }
        assert_eq!(raft.role(), Role::PreCandidate);
    };
    campaign(&mut raft);
    raft.step(1, Msg::PreVoteResp { term: 1, granted: true });
    assert_eq!((raft.role(), raft.term()), (Role::Candidate, 1));
    campaign(&mut raft);
    raft.step(2, Msg::PreVoteResp { term: 1, granted: true });
    assert_eq!(raft.role(), Role::PreCandidate, "a pre-vote for the last term");
    raft.step(2, Msg::VoteResp { term: 1, granted: true });
    assert_eq!(raft.role(), Role::PreCandidate, "a vote is no pre-vote");
    raft.step(2, Msg::PreVoteResp { term: 2, granted: true });
    assert_eq!((raft.role(), raft.term()), (Role::Candidate, 2));
    raft.step(2, Msg::VoteResp { term: 2, granted: true });
    raft.step(1, Msg::PreVoteResp { term: 1, granted: false });
    assert_eq!(raft.role(), Role::Leader, "a refusal from before the election");
}

// ---------------------------------------------------------------- replication

#[test]
fn a_batch_holds_at_least_one_entry() {
    let mut c = Cluster::with(3, |cfg| cfg.max_batch = 0);
    assert!(c.elect(0));
    c.propose(0).unwrap();
    c.settle();
    assert_eq!(c.raft(0).commit(), 2);
}

/// Node 1 has decided entry 4. Then an older message arrives that knows of less, and after it a snapshot of less.
#[test]
fn a_late_message_does_not_take_back_what_is_decided() {
    let mut raft = Raft::new(config(1, 3), Durable::default());
    let entries: Vec<Entry> = (1..=5).map(|i| entry(1, i)).collect();
    raft.step(0, append(1, (0, 0), entries.clone(), 4));
    drain(&mut raft);
    raft.compact(Snapshot { last_index: 4, last_term: 1, engine: Engine::default() });
    raft.step(0, append(1, (0, 0), entries[..2].to_vec(), 1));
    assert_eq!(raft.commit(), 4);
    let snapshot = Box::new(Snapshot { last_index: 2, last_term: 1, engine: Engine::default() });
    raft.step(0, Msg::InstallSnapshot { term: 1, snapshot, round: 1 });
    assert_eq!((raft.first_index(), raft.last_index()), (5, 5), "entry 5 is on the disk and confirmed");
}

/// Node 2 confirms an entry that node 1 does not have yet, and then loses its disk.
#[test]
fn a_lost_disk_does_not_take_back_what_is_decided() {
    let mut c = Cluster::new(3);
    assert!(c.elect(0));
    c.lose(|_, to, _| to == 1);
    c.propose(0).unwrap();
    c.settle();
    assert_eq!(c.raft(0).commit(), 2);
    c.crash(2, 0);
    c.nodes[2].disk = Durable::default();
    c.restart(2);
    // The refusal arrives, and then an answer. The entries do not get there any more.
    c.lose(|_, to, msg| to == 1 || matches!(msg, Msg::Append { entries, .. } if !entries.is_empty()));
    c.run(ELECTION / 2);
    assert_eq!(c.raft(0).progress(), [(0, 2), (1, 1), (2, 0)]);
    assert_eq!(c.raft(0).commit(), 2);
}

/// Figure 8 of the Raft paper: an entry of an old term reaches a majority and is overwritten all the same.
fn figure_8(mutants: Mutants) -> Cluster {
    let mut c = Cluster::with(5, |cfg| {
        cfg.max_batch = 1;
        cfg.mutants = mutants;
    });
    // (a) Node 0 leads and gets an entry to node 1 only.
    assert!(c.elect(0));
    c.split(&[0, 1]);
    let (old_term, index) = c.propose(0).unwrap();
    c.settle();
    assert_eq!(c.raft(1).term_at(index), Some(old_term));
    // (b) It crashes. Node 4 wins with 2 and 3, and writes its own entry in the same place.
    c.crash(0, 0);
    c.lose(|from, to, msg| from == 1 || to == 1 || (from == 4 && matches!(msg, Msg::Append { .. })));
    assert!(c.elect(4));
    assert!(c.raft(4).term_at(index) > Some(old_term));
    c.crash(4, 0);
    // (c) Node 0 is back, wins again and spreads the old entry to a majority, but nothing of its new term.
    c.restart(0);
    c.lose(
        |_, _, msg| matches!(msg, Msg::Append { term, entries, .. } if entries.iter().any(|e| e.term == *term)),
    );
    assert!(c.elect(0));
    c.run(4);
    let copies = (0..4).filter(|n| c.raft(*n).term_at(index) == Some(old_term)).count();
    assert!(copies >= 3, "the old entry must be on a majority, is on {copies}");
    // (d) It crashes again. Node 4 has the newer last term and may win; its log becomes everyone's.
    c.crash(0, 0);
    c.restart(4);
    c.heal();
    assert!(c.elect(4));
    c.restart(0);
    c.run(4);
    c
}

#[test]
fn figure_8_old_entries_are_not_committed_by_counting() {
    let mut c = figure_8(Mutants::NONE);
    c.propose(4).unwrap();
    c.run(4);
    c.assert_safe();
    assert!((0..5).all(|n| c.raft(n).entries() == c.raft(4).entries()));
}

/// An append that was overtaken by a longer one arrives late. Returns the last index before and after.
fn late_append(mutants: Mutants) -> (Index, Index) {
    let mut raft = Raft::new(Config { mutants, ..config(0, 3) }, Durable::default());
    raft.step(1, append(1, (0, 0), (1..=4).map(|i| entry(1, i)).collect(), 0));
    drain(&mut raft);
    let before = raft.last_index();
    raft.step(1, append(1, (0, 0), vec![entry(1, 1), entry(1, 2)], 0));
    drain(&mut raft);
    (before, raft.last_index())
}

#[test]
fn a_late_append_does_not_erase_what_was_acknowledged() {
    assert_eq!(late_append(Mutants::NONE), (4, 4));
}

#[test]
fn a_silent_follower_costs_one_window_not_the_whole_log_per_heartbeat() {
    let mut c = Cluster::with(3, |cfg| cfg.max_batch = 4);
    assert!(c.elect(0));
    c.crash(2, 0);
    let mut sent = 0;
    for round in 0..400 {
        if round < 200 {
            c.propose(0).unwrap();
        }
        c.tick(0);
        c.tick(1);
        c.begin(0);
        let busy = c.nodes[0].busy.as_ref();
        for (_, msg) in busy.iter().flat_map(|(_, work)| &work.messages).filter(|(to, _)| *to == 2) {
            if let Msg::Append { entries, .. } = msg {
                assert!(entries.len() <= 4);
                sent += entries.len();
            }
        }
        c.settle();
    }
    assert!(sent <= 32, "{sent} entries sent to a dead node");
    c.restart(2);
    c.run(4);
    assert_eq!(c.raft(2).last_index(), c.raft(0).last_index());
    assert_eq!(c.raft(1).commit(), 201);
    c.assert_safe();
}

/// A disk with this many entries of each term.
fn disk(terms: &[(Term, u64)]) -> Durable {
    let terms = terms.iter().flat_map(|(term, count)| (0..*count).map(|_| *term));
    let entries: Vec<Entry> = terms.zip(1..).map(|(term, index)| entry(term, index)).collect();
    let hard_state = HardState { term: entries.last().unwrap().term, voted_for: None };
    Durable { hard_state, snapshot: None, entries }
}

#[test]
fn a_long_wrong_tail_is_found_in_a_few_round_trips() {
    // Shared: 1..=10. After that the leader and the follower lived through different terms.
    for (leader, follower, trips) in [
        (disk(&[(1, 10), (9, 300)]), disk(&[(1, 10), (2, 100), (3, 100), (5, 100)]), 3),
        (disk(&[(1, 10), (2, 300), (9, 1)]), disk(&[(1, 10), (3, 100), (5, 100), (8, 100)]), 2),
        (disk(&[(1, 10), (9, 300)]), disk(&[(1, 5)]), 2),
        (disk(&[(1, 10), (2, 50), (4, 50), (6, 50), (8, 50)]), disk(&[(1, 300)]), 1),
    ] {
        let mut c = Cluster::new(3);
        for (n, disk) in [(0, &leader), (1, &follower), (2, &leader)] {
            c.nodes[n].disk = disk.clone();
            c.restart(n);
        }
        let refused = Rc::new(Cell::new(0));
        let count = refused.clone();
        c.lose(move |from, _, msg| {
            count.set(count.get() + u32::from(from == 1 && matches!(msg, Msg::AppendResp { ok: false, .. })));
            false
        });
        assert!(c.elect(0));
        c.run(4);
        assert_eq!(c.raft(1).entries(), c.raft(0).entries());
        assert_eq!(refused.get(), trips);
    }
}

#[test]
fn one_surplus_entry_does_not_cost_the_whole_term_before_it() {
    for compacted in [None, Some(900)] {
        let mut c = Cluster::with(3, |cfg| cfg.max_batch = 8);
        // Node 1 led term 1 and wrote one entry more than it could replicate.
        for (n, terms) in [(0, [(1, 1_000), (2, 1)]), (1, [(1, 1_001), (1, 0)]), (2, [(1, 1_000), (2, 1)])] {
            c.nodes[n].disk = disk(&terms);
            c.restart(n);
        }
        c.crash(1, 0);
        assert!(c.elect(0));
        c.run(4);
        if let Some(last_index) = compacted {
            c.raft_mut(0).compact(Snapshot { last_index, last_term: 1, engine: Engine::default() });
            assert_eq!(c.raft(0).first_index(), last_index + 1);
        }
        let sent = Rc::new(Cell::new(0));
        let count = sent.clone();
        c.lose(move |_, to, msg| {
            if let (1, Msg::Append { entries, .. }) = (to, msg) {
                count.set(count.get() + entries.len());
            }
            false
        });
        c.restart(1);
        c.run(4);
        assert_eq!(c.raft(1).last_index(), 1_002);
        assert_eq!(c.oracle.snapshots, 0);
        assert!(sent.get() <= 4, "{} entries sent for the two that were missing", sent.get());
    }
}

#[test]
fn one_lost_append_in_a_stream_is_repaired_once() {
    let mut c = Cluster::with(3, |cfg| cfg.max_batch = 4);
    assert!(c.elect(0));
    for _ in 0..24 {
        c.propose(0).unwrap();
    }
    c.begin(0);
    c.finish(0);
    let to_one = |(_, to, msg): &(NodeId, NodeId, Msg)| *to == 1 && matches!(msg, Msg::Append { .. });
    assert_eq!(c.wire.iter().filter(|m| to_one(m)).count(), 6);
    let first = c.wire.iter().position(to_one).unwrap();
    c.wire.remove(first);
    // The other five are all refused, and every refusal arrives twice. Only the first may cause a resend.
    let resent = Rc::new(Cell::new(0));
    let count = resent.clone();
    c.lose(move |_, to, msg| {
        if let Msg::Append { entries, .. } = msg {
            count.set(count.get() + if to == 1 { entries.len() } else { 0 });
        }
        false
    });
    for _ in 0..5 {
        let k = c.wire.iter().position(to_one).unwrap();
        c.deliver(k);
        c.begin(1);
        c.finish(1);
    }
    let refusals: Vec<_> = c.wire.iter().filter(|(from, ..)| *from == 1).cloned().collect();
    assert_eq!(refusals.len(), 5);
    c.wire.extend(refusals);
    c.settle();
    assert_eq!(c.raft(1).last_index(), 25);
    assert_eq!(resent.get(), 5 * 4 + 24);
    c.assert_safe();
}

#[test]
fn a_repeated_refusal_moves_the_leader_back_once() {
    let mut c = Cluster::new(3);
    c.nodes[0].disk.entries = (1..=10).map(|i| entry(1, i)).collect();
    c.restart(0);
    c.lose(|_, _, msg| matches!(msg, Msg::Append { .. }));
    assert!(c.elect(0));
    let leader = c.raft_mut(0);
    leader.tick();
    leader.tick();
    let round = replies(&drain(leader)).iter().find_map(|m| match m {
        Msg::Append { round, .. } => Some(*round),
        _ => None,
    });
    let term = leader.term();
    let refusal = Msg::AppendResp { term, ok: false, match_index: 0, hint: 5, round: round.unwrap() };
    leader.step(1, refusal.clone());
    let sent = replies(&drain(leader));
    assert!(matches!(&sent[..], [Msg::Append { prev_index: 4, entries, .. }] if entries.len() == 7));
    leader.step(1, refusal);
    assert!(!leader.has_ready());
}

#[test]
fn a_disk_that_lost_what_it_promised_is_filled_again() {
    for (kept, compacted) in [(0, false), (5, false), (0, true)] {
        let mut c = Cluster::new(3);
        assert!(c.elect(0));
        for _ in 0..10 {
            c.propose(0).unwrap();
        }
        c.run(4);
        if compacted {
            c.compact(0);
        }
        c.crash(2, 0);
        c.nodes[2].disk.entries.truncate(kept);
        c.restart(2);
        c.run(4); // Panics if the two of them argue forever.
        assert_eq!((c.leader(), c.raft(0).term()), (Some(0), 1), "no election needed");
        assert_eq!((c.raft(2).last_index(), c.raft(0).progress()[2]), (11, (2, 11)));
        // It is worth a vote again: with the other follower gone, the cluster still decides.
        c.crash(1, 0);
        c.propose(0).unwrap();
        c.run(4);
        assert_eq!((c.raft(0).commit(), c.raft(2).commit()), (12, 12));
    }
}

/// Node 1 has decided other entries than the leader, which only a broken node can. It takes the snapshot and
/// refuses every append after it.
#[test]
fn a_follower_that_contradicts_the_leader_for_good_does_not_cause_a_storm() {
    let mut c = Cluster::new(3);
    assert!(c.elect(0));
    c.compact(0);
    c.propose(0).unwrap();
    let leader = c.raft_mut(0);
    let mut sent = 0;
    for _ in 0..ELECTION / 2 {
        leader.tick();
        while leader.has_ready() {
            for (_, msg) in leader.ready().written().messages.into_iter().filter(|(to, _)| *to == 1) {
                sent += 1;
                assert!(sent < 50, "they argue forever");
                let answer = match msg {
                    Msg::Append { term, prev_index, round, .. } => {
                        Msg::AppendResp { term, ok: false, match_index: 0, hint: prev_index + 1, round }
                    }
                    Msg::InstallSnapshot { term, snapshot, round } => {
                        Msg::SnapshotResp { term, match_index: snapshot.last_index, round }
                    }
                    other => panic!("{other:?}"),
                };
                leader.step(1, answer);
            }
            leader.advance();
        }
    }
}

// ---------------------------------------------------------------- snapshots

/// Node 2 is away for long enough that node 0, the leader, compacts what it lacks.
fn needs_snapshot(c: &mut Cluster) {
    c.crash(2, 0);
    c.propose(0).unwrap();
    c.run(ELECTION);
    c.compact(0);
    c.restart(2);
}

#[test]
fn a_follower_that_is_too_far_behind_gets_one_snapshot() {
    let mut c = Cluster::new(3);
    assert!(c.elect(0));
    c.crash(2, 0);
    for _ in 0..50 {
        c.propose(0).unwrap();
    }
    c.run(ELECTION);
    c.compact(0);
    c.run(20 * ELECTION);
    c.propose(0).unwrap();
    c.restart(2);
    c.run(2 * ELECTION);
    assert_eq!(c.oracle.snapshots, 1);
    assert_eq!((c.raft(2).first_index(), c.raft(2).last_index(), c.nodes[2].applied), (52, 52, 52));
    c.assert_safe();
}

#[test]
fn a_follower_that_is_heard_needs_no_snapshot() {
    for lost in 1..=20 {
        let mut c = Cluster::with(3, |cfg| cfg.max_batch = 1);
        assert!(c.elect(0));
        // Compaction overtakes the repair of a lost append.
        let count = Cell::new(0);
        c.lose(move |_, to, msg| {
            let append = to == 2 && matches!(msg, Msg::Append { entries, .. } if !entries.is_empty());
            count.set(count.get() + u32::from(append));
            append && count.get() == lost
        });
        for _ in 0..20 {
            c.propose(0).unwrap();
            c.settle();
            c.compact(0);
        }
        c.run(4);
        assert_eq!((c.oracle.snapshots, c.raft(2).last_index()), (0, 21));
        c.assert_safe();
    }
}

#[test]
fn a_lost_snapshot_is_sent_again_after_twice_the_wait_each_time() {
    let mut c = Cluster::new(3);
    assert!(c.elect(0));
    needs_snapshot(&mut c);
    let copies = Rc::new(Cell::new(0));
    let count = copies.clone();
    c.lose(move |_, _, msg| {
        let snapshot = matches!(msg, Msg::InstallSnapshot { .. });
        count.set(count.get() + u32::from(snapshot));
        snapshot
    });
    let mut sent_at = Vec::new();
    for tick in 0..20 * ELECTION {
        c.run(1);
        if copies.get() as usize > sent_at.len() {
            sent_at.push(tick);
        }
    }
    let waits: Vec<u32> = sent_at.windows(2).map(|w| w[1] - w[0]).collect();
    let expected = |k: usize| ELECTION << k..=(ELECTION << k) + 2; // A heartbeat brings the refusal.
    assert!(waits.len() == 4 && waits.iter().enumerate().all(|(k, w)| expected(k).contains(w)), "{waits:?}");
    assert_eq!((c.leader(), c.raft(2).leader()), (Some(0), Some(0)), "heartbeats must go on meanwhile");
    c.heal();
    c.run(16 * ELECTION);
    assert_eq!(c.raft(2).commit(), c.raft(0).commit());
    c.assert_safe();
}

type Link = (NodeId, NodeId);

/// A network whose links carry one snapshot at a time and take `transfer` ticks for it. Everything else is
/// quick: it overtakes the snapshot or, with `fifo`, waits behind it as on a single TCP connection.
struct SlowLinks {
    transfer: u32,
    queues: Rc<RefCell<BTreeMap<Link, VecDeque<Msg>>>>,
    progress: BTreeMap<Link, u32>,
}

impl SlowLinks {
    fn new(c: &mut Cluster, transfer: u32, fifo: bool) -> SlowLinks {
        let queues = Rc::new(RefCell::new(BTreeMap::<_, VecDeque<Msg>>::new()));
        let links = queues.clone();
        c.lose(move |from, to, msg| {
            let mut links = links.borrow_mut();
            let queue = links.entry((from, to)).or_default();
            let slow = matches!(msg, Msg::InstallSnapshot { .. }) || (fifo && !queue.is_empty());
            if slow {
                queue.push_back(msg.clone());
            }
            slow
        });
        SlowLinks { transfer, queues, progress: BTreeMap::new() }
    }

    fn snapshots(&self) -> usize {
        let queues = self.queues.borrow();
        queues.values().flatten().filter(|m| matches!(m, Msg::InstallSnapshot { .. })).count()
    }

    /// One tick passes. Returns how many snapshots arrived.
    fn run(&mut self, c: &mut Cluster) -> usize {
        c.run(1);
        let mut landed: Vec<(Link, Vec<Msg>)> = Vec::new();
        for (link, queue) in self.queues.borrow_mut().iter_mut().filter(|(_, queue)| !queue.is_empty()) {
            let progress = self.progress.entry(*link).or_default();
            *progress += 1;
            if *progress == self.transfer {
                *progress = 0;
                let next = queue.iter().skip(1).position(|m| matches!(m, Msg::InstallSnapshot { .. }));
                landed.push((*link, queue.drain(..next.map_or(queue.len(), |k| k + 1)).collect()));
            }
        }
        let arrived = landed.len();
        for ((from, to), messages) in landed {
            if c.up(to as usize) {
                messages.into_iter().for_each(|msg| c.raft_mut(to as usize).step(from, msg));
            }
        }
        c.settle();
        arrived
    }
}

/// Node 2 needs a snapshot that takes `transfer` ticks. The leader works on and compacts every `compaction`
/// ticks. Returns how many copies were sent until node 2 had caught up.
fn slow_snapshot(transfer: u32, compaction: u32, fifo: bool) -> Option<usize> {
    let mut c = Cluster::new(3);
    assert!(c.elect(0));
    needs_snapshot(&mut c);
    let mut links = SlowLinks::new(&mut c, transfer, fifo);
    let mut arrived = 0;
    for tick in 1..100 * transfer {
        c.propose(0).unwrap();
        arrived += links.run(&mut c);
        if tick % compaction == 0 {
            c.compact(0);
        }
        if c.raft(2).last_index() == c.raft(0).last_index() {
            c.assert_safe();
            return Some(arrived + links.snapshots());
        }
    }
    None
}

#[test]
fn one_snapshot_is_enough_however_slow_the_link_and_however_often_the_leader_compacts() {
    for transfer in [1, 5, 10, 15, 40].map(|n| n * ELECTION) {
        // Where heartbeats overtake it, the leader cannot tell it from a lost one and sends further copies:
        // after 1, 3, 7 and 15 election timeouts, and then every 8.
        let copies = match transfer / ELECTION {
            1 => 1..=2,
            5 => 3..=3,
            10 | 15 => 4..=5,
            _ => 8..=8,
        };
        for compaction in [1, 3, transfer / 2, transfer - 1, transfer, transfer + 7, 3 * transfer] {
            let case = format!("{transfer} and {compaction} ticks");
            let sent = slow_snapshot(transfer, compaction, false);
            assert!(sent.is_some_and(|n| copies.contains(&n)), "{case}: {sent:?} copies");
            assert_eq!(slow_snapshot(transfer, compaction, true), Some(1), "{case}, in order");
        }
    }
}

#[test]
fn a_follower_that_never_answers_holds_back_compaction_only_for_so_long() {
    let mut c = Cluster::new(3);
    assert!(c.elect(0));
    needs_snapshot(&mut c);
    c.lose(|_, _, msg| matches!(msg, Msg::InstallSnapshot { .. }));
    c.run(2);
    c.crash(2, 0); // It has refused a heartbeat, so its snapshot is on the way.
    let after_snapshot = c.raft(0).first_index();
    let mut kept = 0;
    for _ in 0..100 {
        for _ in 0..100 {
            c.propose(0).unwrap();
        }
        c.settle();
        c.compact(0);
        assert_eq!(c.raft(0).entries(), []);
        kept += u64::from(c.raft(0).term_at(after_snapshot).is_some());
    }
    assert!((80..90).contains(&kept), "kept for {kept} rounds");
    assert_eq!(c.raft(0).term_at(c.raft(0).commit() - 1), None, "a tail that connects to nobody is of no use");
    c.heal();
    c.restart(2);
    c.run(9 * ELECTION);
    assert_eq!(c.raft(2).commit(), c.raft(0).commit());
    c.assert_safe();
}

/// The leader and node 2 are all that is left, and node 2 refuses everything until it has a snapshot.
/// Returns after how many ticks something is decided.
fn standstill(c: &mut Cluster) -> u32 {
    c.heal();
    c.crash(1, 0);
    let before = c.raft(0).commit();
    c.propose(0).unwrap();
    let ticks = (0..100 * ELECTION).take_while(|_| {
        c.run(1);
        c.raft(0).commit() == before
    });
    let ticks = ticks.count() as u32;
    assert_eq!((c.leader(), c.raft(0).term()), (Some(0), 1));
    c.assert_safe();
    ticks
}

#[test]
fn a_long_pause_does_not_make_the_next_lost_snapshot_expensive() {
    for pause in [0, 100, 1_000] {
        let mut c = Cluster::new(3);
        assert!(c.elect(0));
        needs_snapshot(&mut c);
        // Node 2 freezes with the snapshot in its socket, and takes it when it wakes up.
        let socket = Rc::new(RefCell::new(Vec::new()));
        let queue = socket.clone();
        c.lose(move |_, to, msg| {
            let mut queue = queue.borrow_mut();
            let frozen = to == 2 && (!queue.is_empty() || matches!(msg, Msg::InstallSnapshot { .. }));
            if frozen {
                queue.push((0, 2, msg.clone()));
            }
            frozen
        });
        for _ in 0..4 + pause {
            c.tick(0);
            c.tick(1);
            c.settle();
        }
        c.heal();
        assert!(matches!(socket.borrow()[0], (0, 2, Msg::InstallSnapshot { .. })));
        c.wire.extend(socket.take());
        c.run(2);
        assert_eq!(c.raft(2).commit(), c.raft(0).commit());

        needs_snapshot(&mut c);
        let lost = Rc::new(Cell::new(0));
        let count = lost.clone();
        c.lose(move |_, _, msg| {
            let snapshot = matches!(msg, Msg::InstallSnapshot { .. });
            count.set(count.get() + u32::from(snapshot));
            snapshot
        });
        c.run(4);
        assert_eq!(lost.get(), 1);
        let ticks = standstill(&mut c);
        assert!(ticks <= ELECTION + 2, "paused for {pause}, then nothing decided for {ticks} ticks");
    }
}

#[test]
fn the_wait_after_many_lost_snapshots_is_bounded() {
    for outage in [20, 100, 1_000].map(|n| n * ELECTION) {
        let mut c = Cluster::new(3);
        assert!(c.elect(0));
        needs_snapshot(&mut c);
        c.lose(|_, _, msg| matches!(msg, Msg::InstallSnapshot { .. }));
        c.run(outage);
        let ticks = standstill(&mut c);
        assert!(ticks <= 8 * ELECTION + 2, "nothing decided for {ticks} ticks after {outage} bad ones");
    }
}

/// Nodes 0, 1 and 2 of five are left, and node 2 needs a snapshot. While a leader sends it one, it hears
/// nothing from it, has no majority and resigns; so the snapshot always arrives in a later term.
#[test]
fn a_snapshot_that_outlasts_its_leader_still_counts() {
    for transfer in [2, 3, 10].map(|n| n * ELECTION) {
        for seed in 0..20 {
            let mut c = Cluster::with(5, |cfg| cfg.seed = seed);
            assert!(c.elect(0));
            needs_snapshot(&mut c);
            c.compact(1);
            c.crash(3, 0);
            c.crash(4, 0);
            c.propose(0).unwrap();
            let before = c.oracle.decided.len();
            let mut links = SlowLinks::new(&mut c, transfer, true);
            let ticks = (0..100 * transfer).take_while(|_| {
                links.run(&mut c);
                c.oracle.decided.len() == before
            });
            let ticks = ticks.count() as u32;
            assert!(
                ticks <= 3 * transfer + 6 * ELECTION,
                "seed {seed}: {ticks} ticks, a copy takes {transfer}"
            );
            c.assert_safe();
        }
    }
}

#[test]
fn a_late_snapshot_changes_neither_term_nor_leader() {
    let snapshot = Snapshot { last_index: 9, last_term: 2, engine: Engine::default() };
    let late = Msg::InstallSnapshot { term: 2, snapshot: Box::new(snapshot.clone()), round: 5 };
    let mut raft = Raft::new(config(0, 3), Durable::default());
    raft.step(1, append(3, (0, 0), vec![entry(1, 1)], 0));
    drain(&mut raft);
    raft.step(2, late);
    let work = drain(&mut raft).pop().unwrap();
    assert_eq!((work.snapshot, raft.term(), raft.leader()), (Some(snapshot), 3, Some(1)));
    assert_eq!(work.messages, [(2, Msg::SnapshotResp { term: 3, match_index: 9, round: 0 })]);
}

#[test]
fn a_snapshot_that_races_appends_never_loses_entries() {
    let snapshot = |last_index, last_term| Msg::InstallSnapshot {
        term: 3,
        snapshot: Box::new(Snapshot { last_index, last_term, engine: Engine::default() }),
        round: 1,
    };
    let matched = |raft: &mut Raft| match replies(&drain(raft)).pop() {
        Some(Msg::SnapshotResp { match_index, .. }) => match_index,
        other => panic!("{other:?}"),
    };
    let mut raft = Raft::new(config(0, 3), Durable::default());
    raft.step(1, append(3, (0, 0), (1..=6).map(|i| entry(1, i)).collect(), 2));
    drain(&mut raft);

    raft.step(1, snapshot(4, 1));
    assert_eq!(matched(&mut raft), 4);
    assert_eq!((raft.commit(), raft.first_index(), raft.last_index()), (4, 1, 6), "it had all that already");

    raft.step(1, snapshot(1, 1));
    assert_eq!(matched(&mut raft), 4, "an old snapshot changes nothing");
    assert_eq!((raft.commit(), raft.last_index()), (4, 6));

    // A conflicting one replaces everything, also while a write of the old log is outstanding.
    raft.step(1, append(3, (6, 1), vec![entry(1, 7)], 5));
    let (writes, work) = halves(raft.ready());
    assert_eq!((writes.entries.len(), work.committed.len()), (1, 1));
    raft.step(1, snapshot(7, 2));
    raft.step(1, append(3, (7, 2), vec![entry(3, 8)], 8));
    raft.advance();
    let (writes, work) = halves(raft.ready());
    assert_eq!(work.snapshot.map(|s| s.last_index), Some(7));
    assert_eq!((writes.entries, work.committed), (vec![entry(3, 8)], vec![entry(3, 8)]));
    raft.advance();
    assert_eq!((raft.first_index(), raft.applied()), (8, 8));

    // An append from before the snapshot overlaps it.
    raft.step(1, append(3, (5, 1), vec![entry(1, 6), entry(2, 7), entry(3, 8), entry(3, 9)], 0));
    drain(&mut raft);
    assert_eq!((raft.first_index(), raft.last_index()), (8, 9));
}

#[test]
fn only_applied_state_can_be_compacted() {
    let mut raft = Raft::new(config(0, 3), Durable::default());
    raft.step(1, append(1, (0, 0), (1..=4).map(|i| entry(1, i)).collect(), 2));
    drain(&mut raft);
    let snap = |last_index, last_term| Snapshot { last_index, last_term, engine: Engine::default() };
    raft.compact(snap(3, 1));
    raft.compact(snap(2, 9));
    assert_eq!(raft.first_index(), 1);
    raft.compact(snap(2, 1));
    raft.compact(snap(1, 1));
    assert_eq!((raft.first_index(), raft.last_index()), (3, 4));
    assert_eq!((raft.term_at(1), raft.term_at(2), raft.term_at(5)), (None, Some(1), None));

    // A leader that keeps older entries for a follower still knows what an older snapshot is about.
    let mut c = Cluster::new(3);
    assert!(c.elect(0));
    c.lose(|_, to, msg| to == 2 && matches!(msg, Msg::Append { entries, .. } if !entries.is_empty()));
    for _ in 0..3 {
        c.propose(0).unwrap();
    }
    c.settle();
    c.compact(0);
    assert_eq!((c.raft(0).first_index(), c.raft(0).term_at(2)), (5, Some(1)));
    c.raft_mut(0).compact(snap(2, 1));
    assert_eq!(c.raft(0).first_index(), 5);
}

/// A leader still has the entries behind its snapshot while a follower needs them, so it could take an older one.
#[test]
fn a_leader_does_not_go_back_to_an_older_snapshot() {
    let mut c = Cluster::new(3);
    assert!(c.elect(0));
    c.crash(2, 0);
    for _ in 0..5 {
        c.propose(0).unwrap();
    }
    c.run(2);
    c.compact(0);
    let leader = c.raft_mut(0);
    let first = leader.first_index();
    assert_eq!(leader.term_at(3), Some(1), "kept for the follower that is away");
    leader.compact(Snapshot { last_index: 3, last_term: 1, engine: Engine::default() });
    assert_eq!(leader.first_index(), first);
}

// ---------------------------------------------------------------- reads

/// Node 0 leads, is cut off, and is asked for a read after the others have moved on.
fn read_from_a_deposed_leader(mutants: Mutants) -> Cluster {
    let mut c = Cluster::with(3, |cfg| cfg.mutants = mutants);
    assert!(c.elect(0));
    c.split(&[0]);
    assert!(c.elect(1));
    c.propose(1).unwrap();
    c.settle();
    assert!(c.is_leader(0), "it cannot know yet");
    c.read(0).unwrap();
    c.settle();
    c
}

#[test]
fn a_deposed_leader_does_not_answer_reads() {
    let mut c = read_from_a_deposed_leader(Mutants::NONE);
    assert_eq!((c.oracle.answered, c.oracle.reads.len()), (0, 1));
    c.heal();
    c.run(ELECTION);
    assert_eq!((c.oracle.answered, c.oracle.reads.len()), (0, 0), "the read is dropped, not forgotten");
    assert_eq!(c.raft_mut(0).read_index(1), Err(NotLeader { leader: Some(1) }));
    c.assert_safe();
}

#[test]
fn a_read_needs_answers_that_were_asked_for_after_it() {
    let mut c = Cluster::new(3);
    assert!(c.elect(0));
    c.run(1);
    c.tick(0);
    c.tick(0);
    c.begin(0);
    c.finish(0);
    while let Some(k) = c.wire.iter().position(|(_, to, _)| *to != 0) {
        c.deliver(k);
    }
    for n in 1..3 {
        c.begin(n);
        c.finish(n);
    }
    // Two answers are on their way when the read arrives. They say nothing about now.
    assert_eq!(c.wire.len(), 2);
    c.read(0).unwrap();
    c.deliver(0);
    c.deliver(0);
    c.lose(|_, _, _| true);
    c.settle();
    assert_eq!(c.oracle.answered, 0);
    c.heal();
    c.run(2);
    assert_eq!(c.oracle.answered, 1);
    c.assert_safe();
}

/// A follower refuses a message from node 0's first term when node 0 leads again in a later one. Rounds have
/// started over, so the number in it belongs to a message that node 0 has yet to send.
#[test]
fn a_refusal_of_an_old_term_does_not_confirm_a_read_of_the_new_one() {
    let snapshot = Snapshot { last_index: 1, last_term: 1, engine: Engine::default() };
    for late in [
        Msg::Append { term: 1, prev_index: 1, prev_term: 1, entries: vec![], commit: 1, round: 1_000 },
        Msg::InstallSnapshot { term: 1, snapshot: Box::new(snapshot), round: 1_000 },
    ] {
        let mut c = Cluster::new(3);
        assert!(c.elect(0));
        c.lose(|_, _, _| true);
        c.run(ELECTION);
        assert!(!c.is_leader(0));
        c.heal();
        assert!(c.elect(0));
        assert!(c.raft(0).term() > 1);
        c.settle();

        // Node 2 refuses the late message, and its answer is slow as well.
        c.raft_mut(2).step(0, late);
        assert!(c.begin(2));
        c.finish(2);
        let answer = c.wire.pop().unwrap();
        // Heartbeats go on until the messages for the next read are due to have the numbers 999 and 1_000.
        let mut round = 0;
        while round < 998 {
            c.tick(0);
            c.begin(0);
            for (_, msg) in c.nodes[0].busy.iter().flat_map(|(_, work)| &work.messages) {
                if let Msg::Append { round: sent, .. } = msg {
                    round = *sent;
                }
            }
            c.settle();
        }
        c.split(&[0]);
        assert!(c.elect(1));
        c.propose(1).unwrap();
        c.settle();
        c.read(0).unwrap();
        c.settle();
        c.heal();
        c.wire.push(answer);
        c.deliver(0);
        c.begin(0);
        c.finish(0);
        assert_eq!(c.oracle.answered, 0);
        c.assert_safe();
    }
}

/// Node 0 leads in term 1 and again later. What the others answered in its first term, they may have replaced since.
#[test]
fn an_answer_to_an_old_term_does_not_count() {
    let mut c = Cluster::new(3);
    assert!(c.elect(0));
    c.lose(|_, _, _| true);
    c.run(ELECTION);
    assert!(!c.is_leader(0));
    c.heal();
    assert!(c.elect(0));
    assert!(c.raft(0).term() > 1);
    c.lose(|_, _, _| true);
    let (_, index) = c.propose(0).unwrap();
    c.read(0).unwrap();
    c.settle();
    // Whatever the number of the message was.
    for round in 1..100 {
        for from in 1..3 {
            let late = Msg::AppendResp { term: 1, ok: true, match_index: index, hint: index + 1, round };
            c.raft_mut(0).step(from, late);
        }
    }
    c.settle();
    assert_eq!((c.raft(0).commit(), c.oracle.answered), (index - 1, 0));
    c.assert_safe();
}

#[test]
fn a_new_leader_reads_only_after_its_first_commit() {
    let mut c = Cluster::new(3);
    assert!(c.elect(0));
    // Decided under node 0, but node 1 has not been told so.
    c.lose(|_, to, msg| to == 1 && matches!(msg, Msg::Append { entries, .. } if entries.is_empty()));
    c.propose(0).unwrap();
    c.settle();
    let decided = c.oracle.decided.len() as Index;
    c.crash(0, 0);
    c.lose(|_, _, msg| matches!(msg, Msg::AppendResp { ok: true, match_index: 3.., .. }));
    assert!(c.elect(1));
    assert!(c.raft(1).commit() < decided);
    c.read(1).unwrap();
    c.run(4);
    assert_eq!(c.oracle.answered, 0);
    c.heal();
    c.run(2);
    assert_eq!(c.oracle.answered, 1);
    c.assert_safe();
}

#[test]
fn reads_and_proposals_share_messages() {
    let mut c = Cluster::new(3);
    assert!(c.elect(0));
    for _ in 0..50 {
        c.read(0).unwrap();
        c.propose(0).unwrap();
    }
    c.begin(0);
    assert_eq!(c.nodes[0].busy.as_ref().unwrap().1.messages.len(), 2);
    c.settle();
    assert_eq!(c.oracle.answered, 50);
    c.assert_safe();
}

// ---------------------------------------------------------------- messages nobody should send

#[test]
fn strangers_are_ignored() {
    let mut c = Cluster::new(3);
    assert!(c.elect(0));
    let before = c.raft(0).clone();
    for from in [0, 3, 255] {
        c.raft_mut(0).step(from, Msg::Vote { term: 99, last_index: 99, last_term: 99 });
        c.raft_mut(0).step(from, append(99, (0, 0), vec![], 0));
    }
    assert_eq!(c.raft(0), &before);
}

/// No correct node sends any of these, and no history in the simulator has one.
#[test]
fn what_cannot_be_true_changes_nothing() {
    let mut follower = Raft::new(config(0, 3), Durable::default());
    follower.step(1, append(1, (0, 0), vec![entry(1, 1)], 1));
    drain(&mut follower);
    follower.step(1, append(1, (1, 1), vec![entry(1, 2), entry(1, 4)], 1));
    assert_eq!(follower.last_index(), 1, "a message with a hole");
    follower.step(2, append(2, (0, 0), vec![entry(2, 1)], 1));
    assert_eq!(follower.term_at(1), Some(1), "another entry in the place of a decided one");

    let mut c = Cluster::new(3);
    assert!(c.elect(0));
    let (term, progress) = (c.raft(0).term(), c.raft(0).progress());
    c.raft_mut(0).step(1, Msg::AppendResp { term, ok: true, match_index: 99, hint: 100, round: 1 });
    assert_eq!(c.raft(0).progress(), progress, "a follower has more than was sent");
    c.raft_mut(0).step(1, Msg::AppendResp { term, ok: false, match_index: 0, hint: 1, round: 99 });
    c.lose(|_, _, _| true);
    c.read(0).unwrap();
    c.settle();
    assert_eq!(c.oracle.answered, 0, "an answer to what was never sent");
    c.raft_mut(0).step(1, append(term, (0, 0), vec![], 0));
    assert!(c.is_leader(0), "somebody else leads in the same term");
}

#[test]
fn no_message_makes_a_node_panic() {
    fn number(rng: &mut Rng) -> u64 {
        match rng.range(0, 12) {
            0 => u64::MAX - rng.range(0, 2),
            1 => (1 << 62) - rng.range(0, 3),
            2 => (1 << 32) + rng.range(0, 3),
            _ => rng.range(0, 9),
        }
    }
    fn message(rng: &mut Rng) -> Msg {
        let (term, index, other, round) = (number(rng), number(rng), number(rng), number(rng));
        let granted = rng.chance(500_000);
        match rng.range(0, 8) {
            0 => Msg::PreVote { term, last_index: index, last_term: other },
            1 => Msg::PreVoteResp { term, granted },
            2 => Msg::Vote { term, last_index: index, last_term: other },
            3 => Msg::VoteResp { term, granted },
            4 => {
                let jump = u64::from(rng.chance(100_000));
                let entries = (0..rng.range(0, 4))
                    .map(|k| entry(number(rng).min(term), index.wrapping_add(1 + k + jump)))
                    .collect();
                Msg::Append { term, prev_index: index, prev_term: other, entries, commit: number(rng), round }
            }
            5 => Msg::AppendResp { term, ok: granted, match_index: index, hint: other, round },
            6 => {
                let snapshot =
                    Box::new(Snapshot { last_index: index, last_term: other, engine: Engine::default() });
                Msg::InstallSnapshot { term, snapshot, round }
            }
            _ => Msg::SnapshotResp { term, match_index: index, round },
        }
    }
    for seed in 0..2_000 {
        let mut rng = Rng::new(seed);
        let mut raft = Raft::new(Config { seed, max_batch: 2, ..config(0, 3) }, Durable::default());
        for _ in 0..200 {
            match rng.range(0, 10) {
                0..=4 => raft.step(rng.range(0, 4) as NodeId, message(&mut rng)),
                5 => (0..rng.range(0, 25)).for_each(|_| raft.tick()),
                6 => drop(raft.propose(command(1)).is_ok() && raft.read_index(1).is_ok()),
                7 => raft.advance(),
                8 => {
                    let (last_index, last_term) = (number(&mut rng), number(&mut rng));
                    raft.compact(Snapshot { last_index, last_term, engine: Engine::default() });
                }
                _ => {
                    let promised = raft.has_ready();
                    assert_eq!(promised, !raft.ready().is_empty());
                }
            }
        }
    }
}

// ---------------------------------------------------------------- everything at once

/// How many random universes the correct build has to survive.
const SEEDS: u64 = 4_000;

/// What happened in a run, to know that the test tested something.
#[derive(Default)]
struct Coverage {
    decided: u64,
    leaders: u64,
    reads: u64,
    snapshots: u64,
}

/// One universe: random interleaving of time, disks and network, with crashes, torn writes and partitions;
/// then everything is repaired and has to make progress.
fn universe(seed: u64, mutants: Mutants) -> Result<Coverage, String> {
    let mut rng = Rng::new(seed);
    let nodes = [1, 3, 3, 3, 5, 5][rng.range(0, 6) as usize];
    let max_batch = [1, 2, 64][rng.range(0, 3) as usize];
    let mut c = Cluster::with(nodes, |cfg| {
        cfg.seed = seed;
        cfg.max_batch = max_batch;
        cfg.mutants = mutants;
    });
    // Each universe has its own temper, from calm to barely alive, and its own speed of time.
    let mishaps = [2, 8, 30, 60][rng.range(0, 4) as usize];
    let ticks = [60, 200, 400][rng.range(0, 3) as usize];

    for _ in 0..6_000 {
        let n = rng.range(0, nodes as u64) as usize;
        let k = rng.range(0, c.wire.len() as u64) as usize;
        if rng.range(0, 1_000) < mishaps {
            // Leaders get more than their share of it, or there would be few elections to look at.
            let n = c.leader().filter(|_| rng.chance(500_000)).unwrap_or(n);
            match rng.range(0, 8) {
                blip @ 0..=3 if c.up(n) => {
                    c.crash(n, rng.range(0, 6) as usize);
                    if blip > 0 {
                        c.restart(n);
                    }
                }
                0..=3 => c.restart(n),
                4 => {
                    let side = rng.next_u64();
                    c.lose(move |from, to, _| (side >> from) & 1 != (side >> to) & 1);
                }
                5 => {
                    let (a, one_way) = (n as NodeId, rng.chance(500_000));
                    c.lose(move |from, to, _| from == a || (to == a && !one_way));
                }
                _ => c.heal(),
            }
        }
        if rng.range(0, 1_000) < ticks && c.up(n) {
            c.tick(n);
        }
        match rng.range(0, 1_000) {
            r if r < 80 => {
                if let Some(leader) = (0..nodes).map(|m| (n + m) % nodes).find(|m| c.is_leader(*m)) {
                    match r % 5 {
                        0 | 1 => drop(c.read(leader)),
                        _ => drop(c.propose(leader)),
                    }
                }
            }
            r if r < 90 && c.up(n) => c.compact(n),
            r if r < 110 && !c.up(n) => c.restart(n),
            r if r < 130 && !c.wire.is_empty() => drop(c.wire.swap_remove(k)),
            r if r < 150 && !c.wire.is_empty() => c.wire.push(c.wire[k].clone()),
            r if r < 600 && !c.wire.is_empty() => c.deliver(k),
            _ if c.nodes[n].busy.is_some() => c.finish(n),
            _ => drop(c.begin(n)),
        }
        if let Some(v) = c.oracle.violation.take() {
            return Err(v);
        }
    }

    c.heal();
    for n in (0..nodes).filter(|n| !c.up(*n)).collect::<Vec<_>>() {
        c.restart(n);
    }
    c.settle();
    c.run(8 * ELECTION);
    let proposed = c.leader().and_then(|leader| c.propose(leader));
    c.run(4);
    let last = proposed.map_or(0, |(_, index)| index);
    let agreed = last > 0 && (0..nodes).all(|n| c.nodes[n].applied == last && c.raft(n).last_index() == last);
    c.oracle.require(agreed, "progress", || format!("{proposed:?} did not reach everybody"));
    let open = c.oracle.reads.len();
    c.oracle.require(open == 0, "progress", || format!("{open} reads without an answer"));
    match c.oracle.violation {
        Some(v) => Err(v),
        None => Ok(Coverage {
            decided: c.oracle.decided.len() as u64,
            leaders: c.oracle.leaders.len() as u64,
            reads: c.oracle.answered,
            snapshots: c.oracle.snapshots,
        }),
    }
}

/// Runs `job` on every seed below `seeds`, on all cores.
fn on_all_seeds<T: Send>(seeds: u64, job: impl Fn(u64) -> T + Sync) -> Vec<T> {
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get() as u64);
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads)
            .map(|t| {
                let job = &job;
                scope.spawn(move || (t..seeds).step_by(threads as usize).map(job).collect::<Vec<T>>())
            })
            .collect();
        workers.into_iter().flat_map(|w| w.join().expect("a universe panicked")).collect()
    })
}

#[test]
fn survives_thousands_of_random_universes() {
    let mut total = Coverage::default();
    for result in on_all_seeds(SEEDS, |seed| universe(seed, Mutants::NONE).map_err(|v| (seed, v))) {
        let one = result.unwrap_or_else(|(seed, violation)| panic!("seed {seed}: {violation}"));
        total.decided += one.decided;
        total.leaders += one.leaders;
        total.reads += one.reads;
        total.snapshots += one.snapshots;
    }
    let Coverage { decided, leaders, reads, snapshots } = total;
    println!("{decided} decided, {leaders} elections, {reads} reads, {snapshots} snapshots installed");
    assert!(decided > 20 * SEEDS && leaders > 2 * SEEDS && reads > 5 * SEEDS && snapshots > SEEDS / 4);
}

// ---------------------------------------------------------------- the checks can fail

#[cfg(feature = "mutants")]
mod mutants {
    use super::*;
    use kintsugi_core::mutants::Mutant;

    fn only(m: Mutant) -> Mutants {
        Mutants::NONE.with(m)
    }

    /// Asserts that random universes expose `mutant` as a violation of one of `rules`.
    fn hunted(mutant: Mutant, rules: &[&str]) {
        let found = on_all_seeds(SEEDS, |seed| universe(seed, only(mutant)).err().map(|v| (seed, v)));
        let found: Vec<_> = found.into_iter().flatten().collect();
        let hit = found.iter().find(|(_, v)| rules.iter().any(|rule| v.starts_with(rule)));
        let (seed, violation) = hit.unwrap_or_else(|| panic!("{mutant:?} survived: {found:?}"));
        println!("{mutant:?}: {} of {SEEDS} seeds, for one {seed}: {violation}", found.len());
    }

    #[test]
    fn commit_old_term() {
        let violation = figure_8(only(Mutant::CommitOldTerm)).oracle.violation;
        assert!(violation.is_some_and(|v| v.starts_with("leader completeness")));
        hunted(Mutant::CommitOldTerm, &["leader completeness", "state machine safety"]);
    }

    #[test]
    fn forget_vote() {
        assert_eq!(vote_restart_vote(only(Mutant::ForgetVote)), (true, true));
        hunted(Mutant::ForgetVote, &["election safety"]);
    }

    #[test]
    fn truncate_always() {
        assert_eq!(late_append(only(Mutant::TruncateAlways)), (4, 2));
        hunted(Mutant::TruncateAlways, &["durability", "leader completeness", "state machine safety"]);
    }

    #[test]
    fn stale_reads() {
        let violation = read_from_a_deposed_leader(only(Mutant::StaleReads)).oracle.violation;
        assert!(violation.is_some_and(|v| v.starts_with("read")));
        hunted(Mutant::StaleReads, &["read"]);
    }
}
