//! Raft consensus, sans IO.
//!
//! A `Raft` is fed ticks, messages, proposals and reads, and says through [`Ready`] what the host has to do.
//! Nothing here blocks, waits or fails; the same inputs always give the same outputs.
//!
//! The one invariant everything else leans on: **messages leave only in a `Ready` that also carries every
//! write they promise**, and the host gets them only for its word that this was written. Inputs keep arriving
//! while the host is busy with a `Ready`; what they cause is held back for the next one. So a node may at any
//! moment be ahead of its disk, but nobody else can ever know.
//!
//! `election` decides who leads, `replication` moves the log, `log` stores it.
mod election;
mod log;
mod replication;
mod types;

pub use types::*;

use crate::engine::Envelope;
use crate::mutants::Mutant;
use crate::rng::Rng;
use log::Log;
use replication::{Peer, Read, MAX_TAIL};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, VecDeque};

/// No real cluster counts this far. Refusing larger numbers at the door keeps all later arithmetic, on
/// whatever a peer sends, free of overflow.
const LIMIT: u64 = 1 << 62;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Raft {
    cfg: Config,
    rng: Rng,

    role: Role,
    term: Term,
    voted_for: Option<NodeId>,
    leader: Option<NodeId>,
    /// Who granted the running (pre-)election, this node included.
    votes: BTreeSet<NodeId>,
    /// Ticks since this node heard a leader, granted a vote or campaigned.
    elapsed: u32,
    timeout: u32,

    log: Log,
    commit: Index,
    applied: Index,
    /// Entries up to here are on this node's disk.
    stable: Index,
    /// The log was replaced by its snapshot and the host does not know yet.
    install: bool,
    /// The hard state as last given to the host.
    saved: HardState,
    in_flight: Option<InFlight>,

    /// Leader only; the other voters.
    peers: Vec<Peer>,
    /// Leader only: index of the no-op that opened this term.
    term_start: Index,
    since_heartbeat: u32,
    /// Leader only: number of the last append or snapshot sent. No two messages of a term share one, and
    /// none has number 0.
    round: u64,
    /// Leader only: reads that wait for a majority to confirm this leader, oldest first.
    reads: VecDeque<Read>,

    messages: Vec<(NodeId, Msg)>,
    confirmed_reads: Vec<(u64, Index)>,
    dropped_reads: Vec<u64>,
}

/// What becomes true once the host is done with the outstanding `Ready`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct InFlight {
    stable: Index,
    applied: Index,
}

impl Raft {
    pub fn new(mut cfg: Config, durable: Durable) -> Raft {
        cfg.voters.sort_unstable();
        cfg.voters.dedup();
        // A leader that hears no majority for `election_ticks` steps down, so within that time at least two
        // heartbeats must fall due, or a healthy cluster would elect forever.
        cfg.election_ticks = cfg.election_ticks.max(2);
        cfg.heartbeat_ticks = cfg.heartbeat_ticks.clamp(1, cfg.election_ticks / 2);
        cfg.max_batch = cfg.max_batch.clamp(1, 1 << 20);

        let log = Log::new(durable.snapshot, durable.entries);
        let saved = durable.hard_state;
        // A write torn by a crash may have kept entries and lost the hard state that came with them.
        let (term, voted_for) = match log.last_term() {
            newer if newer > saved.term => (newer, None),
            _ => (saved.term, saved.voted_for),
        };
        let mut raft = Raft {
            // Nodes given the same seed must not time out in lockstep.
            rng: Rng::new(cfg.seed ^ (u64::from(cfg.id) + 1).wrapping_mul(0xD6E8_FEB8_6659_FD93)),
            role: Role::Follower,
            term,
            voted_for,
            leader: None,
            votes: BTreeSet::new(),
            elapsed: 0,
            timeout: 0,
            commit: log.base(),
            applied: log.base(),
            stable: log.last_index(),
            log,
            install: false,
            saved,
            in_flight: None,
            peers: Vec::new(),
            term_start: 0,
            since_heartbeat: 0,
            round: 0,
            reads: VecDeque::new(),
            messages: Vec::new(),
            confirmed_reads: Vec::new(),
            dropped_reads: Vec::new(),
            cfg,
        };
        raft.reset_timer();
        raft
    }

    pub fn tick(&mut self) {
        if self.role == Role::Leader {
            self.tick_leader();
        } else {
            self.elapsed += 1;
            if self.elapsed >= self.timeout {
                self.campaign();
            }
        }
    }

    /// Takes any message from anyone, in any order, any number of times.
    pub fn step(&mut self, from: NodeId, msg: Msg) {
        if from == self.cfg.id || !self.cfg.voters.contains(&from) || !plausible(&msg) {
            return;
        }
        match msg {
            Msg::PreVote { term, last_index, last_term } => self.on_pre_vote(from, term, last_index, last_term),
            Msg::PreVoteResp { term, granted } => self.on_pre_vote_resp(from, term, granted),
            Msg::Vote { term, last_index, last_term } => self.on_vote(from, term, last_index, last_term),
            Msg::VoteResp { term, granted } => self.on_vote_resp(from, term, granted),
            Msg::Append { term, prev_index, prev_term, entries, commit, round } => {
                let round = self.echo(term, round);
                let resp = self.on_append(from, term, (prev_index, prev_term), entries, commit);
                let (ok, match_index, hint) = match resp {
                    Ok(match_index) => (true, match_index, match_index + 1),
                    Err(hint) => (false, 0, hint),
                };
                self.send(from, Msg::AppendResp { term: self.term, ok, match_index, hint, round });
            }
            Msg::AppendResp { term, ok: true, match_index, round, .. }
            | Msg::SnapshotResp { term, match_index, round } => self.on_match(from, term, match_index, round),
            Msg::AppendResp { term, ok: false, hint, round, .. } => self.on_mismatch(from, term, hint, round),
            Msg::InstallSnapshot { term, snapshot, round } => {
                let round = self.echo(term, round);
                let match_index = self.on_snapshot(from, term, *snapshot);
                self.send(from, Msg::SnapshotResp { term: self.term, match_index, round });
            }
        }
    }

    /// Appends to the leader's log. The entry is decided once it comes back in [`Work::committed`] with the
    /// same term and index.
    pub fn propose(&mut self, env: Envelope) -> Result<(Term, Index), NotLeader> {
        self.check_leader()?;
        Ok((self.term, self.append(Payload::Cmd(env))))
    }

    /// Asks for a linearizable read. `ctx` comes back in [`Work::reads`] or [`Work::dropped_reads`].
    pub fn read_index(&mut self, ctx: u64) -> Result<(), NotLeader> {
        self.check_leader()?;
        self.enqueue_read(ctx);
        Ok(())
    }

    /// Whether [`Raft::ready`] has something to hand out. False while a `Ready` is outstanding.
    pub fn has_ready(&self) -> bool {
        self.in_flight.is_none()
            && (self.install
                || self.stable < self.log.last_index()
                || self.saved != self.persistent_state()
                || !self.messages.is_empty()
                || self.peers.iter().any(|p| self.has_mail_for(p))
                || !self.log.slice(self.applied + 1, self.commit).is_empty()
                || !self.confirmed_reads.is_empty()
                || !self.dropped_reads.is_empty())
    }

    /// Everything the host has to do now. Empty until the previous one was acknowledged by
    /// [`Raft::advance`].
    pub fn ready(&mut self) -> Ready {
        if self.in_flight.is_some() {
            return Ready::default();
        }
        // Appends and heartbeats are only made here, so proposals and reads that arrive while the host is
        // busy share one message, and a leader that lost its term cannot leave stale ones in the queue.
        self.replicate();

        let snapshot = if std::mem::take(&mut self.install) { self.log.snapshot().cloned() } else { None };
        // Nothing is outstanding, so entries up to `stable` are on disk and the rest is in this very Ready:
        // whatever is committed is safe to apply after the fsync.
        let applied = self.applied.max(self.log.base());
        let hard_state = self.persistent_state();
        let writes = Writes {
            snapshot,
            entries: self.log.slice(self.stable + 1, self.log.last_index()).to_vec(),
            hard_state: (hard_state != self.saved).then_some(hard_state),
        };
        let work = Work {
            messages: std::mem::take(&mut self.messages),
            snapshot: None, // `Ready::written` moves it here
            committed: self.log.slice(applied + 1, self.commit).to_vec(),
            reads: std::mem::take(&mut self.confirmed_reads),
            dropped_reads: std::mem::take(&mut self.dropped_reads),
        };
        let ready = Ready { writes, work };
        if !ready.is_empty() {
            self.saved = hard_state;
            self.in_flight = Some(InFlight {
                stable: self.log.last_index(),
                applied: ready.work.committed.last().map_or(applied, |e| e.index),
            });
        }
        ready
    }

    /// The host is done with the last `Ready`: it is durable, sent and applied.
    pub fn advance(&mut self) {
        let Some(done) = self.in_flight.take() else { return };
        self.stable = self.stable.max(done.stable);
        self.applied = self.applied.max(done.applied);
        // The leader's own copy counts towards a majority only from here on.
        self.advance_commit();
    }

    /// The host has `snap` on disk; the log up to `snap.last_index` is no longer needed. Snapshots of what is
    /// not applied yet, or older than the current one, are ignored.
    pub fn compact(&mut self, snap: Snapshot) {
        self.compact_within(snap, MAX_TAIL);
    }

    /// The same for a host that has no memory for more than `tail` of the entries that followers still lack.
    pub fn compact_within(&mut self, snap: Snapshot, tail: u64) {
        let applied = self.applied.max(self.in_flight.map_or(0, |f| f.applied));
        let index = snap.last_index;
        if index > self.log.base() && index <= applied && self.log.term_at(index) == Some(snap.last_term) {
            self.log.compact(snap, self.oldest_needed(index, tail.min(MAX_TAIL)));
            self.applied = self.applied.max(index);
            self.stable = self.stable.max(index);
        }
    }

    pub fn role(&self) -> Role {
        self.role
    }
    pub fn term(&self) -> Term {
        self.term
    }
    pub fn leader(&self) -> Option<NodeId> {
        self.leader
    }
    pub fn commit(&self) -> Index {
        self.commit
    }
    pub fn applied(&self) -> Index {
        self.applied
    }
    pub fn first_index(&self) -> Index {
        self.log.base() + 1
    }
    pub fn last_index(&self) -> Index {
        self.log.last_index()
    }
    /// `None` for what is not there yet or no longer. A leader forgets compacted entries with some delay.
    pub fn term_at(&self, index: Index) -> Option<Term> {
        self.log.term_at(index)
    }
    pub fn entries(&self) -> &[Entry] {
        self.log.entries()
    }
    pub fn hard_state(&self) -> HardState {
        HardState { term: self.term, voted_for: self.voted_for }
    }
    /// How much of the leader's log each voter is known to have on disk. Empty on other nodes.
    pub fn progress(&self) -> Vec<(NodeId, Index)> {
        if self.role != Role::Leader {
            return Vec::new();
        }
        let of = |id: &NodeId| self.peers.iter().find(|p| p.id == *id).map_or(self.stable, |p| p.match_index);
        self.cfg.voters.iter().map(|id| (*id, of(id))).collect()
    }

    fn check_leader(&self) -> Result<(), NotLeader> {
        match self.role {
            Role::Leader => Ok(()),
            _ => Err(NotLeader { leader: self.leader }),
        }
    }

    fn persistent_state(&self) -> HardState {
        let mut state = self.hard_state();
        if self.cfg.mutants.has(Mutant::ForgetVote) {
            state.voted_for = None;
        }
        state
    }

    fn quorum(&self) -> usize {
        self.cfg.voters.len() / 2 + 1
    }

    /// The round to put into the answer to a leader of `term`. Answers carry our own term, and rounds start
    /// over with each term: next to a newer term an old round would vouch for a message not even sent yet.
    fn echo(&self, term: Term, round: u64) -> u64 {
        if term < self.term {
            0
        } else {
            round
        }
    }

    fn send(&mut self, to: NodeId, msg: Msg) {
        self.messages.push((to, msg));
    }

    fn send_to_all(&mut self, msg: Msg) {
        let others = self.cfg.voters.iter().filter(|v| **v != self.cfg.id);
        self.messages.extend(others.map(|v| (*v, msg.clone())));
    }

    /// Drops the log after `last`, also from what the outstanding `Ready` will turn out to have saved.
    fn truncate(&mut self, last: Index) {
        self.log.truncate(last);
        self.stable = self.stable.min(last);
        if let Some(f) = &mut self.in_flight {
            f.stable = f.stable.min(last);
        }
    }
}

fn plausible(msg: &Msg) -> bool {
    match msg {
        Msg::PreVote { term, last_index, last_term } | Msg::Vote { term, last_index, last_term } => {
            *term < LIMIT && *last_index < LIMIT && *last_term < LIMIT
        }
        Msg::PreVoteResp { term, .. } | Msg::VoteResp { term, .. } => *term < LIMIT,
        Msg::Append { term, prev_index, entries, .. } => {
            *term < LIMIT
                && *prev_index < LIMIT
                && entries.iter().zip(prev_index + 1..).all(|(e, i)| e.index == i && e.term <= *term)
        }
        Msg::AppendResp { term, match_index, hint, .. } => {
            *term < LIMIT && *match_index < LIMIT && *hint < LIMIT
        }
        Msg::InstallSnapshot { term, snapshot, .. } => {
            *term < LIMIT && snapshot.last_index < LIMIT && snapshot.last_term <= *term
        }
        Msg::SnapshotResp { term, match_index, .. } => *term < LIMIT && *match_index < LIMIT,
    }
}
