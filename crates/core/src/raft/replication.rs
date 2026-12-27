//! Moving the log: the leader's view of each follower, the follower's side, commit and linearizable reads.
use super::*;

/// Full batches a follower may be behind on acknowledgements before the leader stops sending more.
const WINDOW_BATCHES: u64 = 8;

/// The wait before another copy of a snapshot stops growing here, counted in election timeouts. It is also
/// how long a cluster may stand still that needs this follower and had bad luck with snapshots before.
const MAX_PATIENCE: u32 = 8;

/// Compacted entries a leader keeps for a follower that lacks them. One that falls back further, dead or too
/// slow, is not waited for.
pub(super) const MAX_TAIL: u64 = 8_192;

/// A follower as its leader sees it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Peer {
    pub id: NodeId,
    /// On the follower's disk up to here.
    pub match_index: Index,
    /// The next entry to send. Always above `match_index`.
    next: Index,
    flow: Flow,
    /// Send something even without news: a heartbeat, or a round that a read waits for.
    due: bool,
    /// Highest round the follower answered.
    acked_round: u64,
    /// Refusals up to this round are about a `next` that was already corrected.
    settled_round: u64,
    /// The last round sent before `match_index` was known. Whatever left later found those entries in place.
    matched_round: u64,
    /// Ticks since the last answer.
    silent: u32,
}

/// An `Append` always claims `next - 1`, so a lost message shows up as a refusal of the next one, at the
/// latest of the next heartbeat. Nothing is resent before that.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum Flow {
    /// `next` is a guess. One append, then wait for the answer.
    Probe { sent: bool },
    /// `next` is right. Send ahead of the answers, up to the window.
    Stream,
    /// The entries it needs are compacted away, so it gets a snapshot, and after `patience` ticks another.
    /// `next` follows the oldest copy that may still arrive: the log is kept from there on, so whichever
    /// copy lands first, the entries after it are at hand.
    Snapshot { sent: bool, waited: u32, patience: u32 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Read {
    pub ctx: u64,
    /// An answer to this round or a later one was sent after the read arrived.
    round: u64,
    index: Index,
}

impl Peer {
    /// The follower refused the message of `round`, the newest being `newest`.
    fn refused(&mut self, log: &Log, hint: Index, round: u64, newest: u64, election_ticks: u32) {
        if round <= self.settled_round {
            return;
        }
        if let Flow::Snapshot { waited, patience, .. } = self.flow {
            // Refusals are expected until it lands. A slow link and a lost snapshot look the same from here,
            // and further copies make a slow link slower, so each one has to wait twice as long.
            if waited < patience {
                return;
            }
            let patience = patience.saturating_mul(2).min(election_ticks.saturating_mul(MAX_PATIENCE));
            self.flow = Flow::Snapshot { sent: false, waited: 0, patience };
        } else if let Some(next) = self.step_back(log, hint, round) {
            self.next = next;
            self.flow = Flow::Probe { sent: false };
        } else {
            return;
        }
        self.settled_round = newest;
    }

    /// Where to go on after a refused append; `None` if it is not time to move.
    fn step_back(&mut self, log: &Log, hint: Index, round: u64) -> Option<Index> {
        let refused = self.next - 1;
        if hint.max(1) > refused {
            return None; // It has all that and still objects: the logs contradict each other for good.
        }
        if refused <= self.match_index {
            if round <= self.matched_round {
                return None; // Overtaken by the entries it relied on.
            }
            // The follower no longer has what it confirmed: its disk lost data. It counts for nothing now.
            self.match_index = 0;
        }
        let hint = hint.max(self.match_index + 1);
        if self.flow == Flow::Stream {
            return Some(hint); // An append got lost.
        }
        // From `hint` to `refused` the follower has a single term, or nothing we have. If any of that is ours
        // too, it is of the term we have at `hint`, so the last entry of that term is worth one try. Going
        // straight to `hint` could resend a whole term for the sake of one surplus entry.
        match (log.term_at(hint.max(log.start())), log.term_at(refused)) {
            (Some(shared), Some(tried)) if shared != tried => Some(log.last_index_up_to(shared) + 1),
            _ => Some(hint),
        }
    }
}

// Leader.
impl Raft {
    pub(super) fn become_leader(&mut self) {
        self.role = Role::Leader;
        self.leader = Some(self.cfg.id);
        self.since_heartbeat = 0;
        self.round = 0;
        let next = self.log.last_index() + 1;
        let others = self.cfg.voters.iter().filter(|v| **v != self.cfg.id);
        self.peers = others
            .map(|&id| Peer {
                id,
                match_index: 0,
                next,
                flow: Flow::Probe { sent: false },
                due: false,
                acked_round: 0,
                settled_round: 0,
                matched_round: 0,
                silent: 0,
            })
            .collect();
        self.term_start = self.append(Payload::Noop);
    }

    pub(super) fn append(&mut self, payload: Payload) -> Index {
        let index = self.log.last_index() + 1;
        self.log.push(Entry { term: self.term, index, payload });
        index
    }

    pub(super) fn tick_leader(&mut self) {
        self.since_heartbeat += 1;
        let heartbeat = self.since_heartbeat >= self.cfg.heartbeat_ticks;
        if heartbeat {
            self.since_heartbeat = 0;
        }
        for p in &mut self.peers {
            p.due |= heartbeat;
            p.silent = p.silent.saturating_add(1);
            if let Flow::Snapshot { waited, .. } = &mut p.flow {
                *waited = waited.saturating_add(1);
            }
        }
        let heard = self.peers.iter().filter(|p| p.silent < self.cfg.election_ticks).count();
        if heard + 1 < self.quorum() {
            self.become_follower(self.term, None);
        }
    }

    fn window(&self) -> u64 {
        WINDOW_BATCHES * self.cfg.max_batch as u64
    }

    /// When a snapshot covers the log up to `base`, the entries after the returned index stay all the same.
    /// Without them, one lost append, or one snapshot that takes longer than the next compaction, would
    /// cost a follower that works another snapshot. A silent one keeps only what follows its snapshot.
    pub(super) fn oldest_needed(&self, base: Index, tail: u64) -> Index {
        let needed = self.peers.iter().map(|p| match p.flow {
            Flow::Probe { .. } | Flow::Stream if p.silent < self.cfg.election_ticks => p.match_index,
            _ => p.next - 1,
        });
        needed.filter(|i| i + tail >= base).min().unwrap_or(base)
    }

    /// Entries that may go out to `p` in one message now.
    fn sendable(&self, p: &Peer) -> &[Entry] {
        let room = match p.flow {
            Flow::Probe { sent: false } => u64::MAX,
            Flow::Stream => (p.match_index + self.window()).saturating_sub(p.next - 1),
            Flow::Probe { sent: true } | Flow::Snapshot { .. } => 0,
        };
        self.log.slice(p.next, p.next - 1 + room.min(self.cfg.max_batch as u64))
    }

    pub(super) fn has_mail_for(&self, p: &Peer) -> bool {
        let begins = matches!(p.flow, Flow::Probe { sent: false } | Flow::Snapshot { sent: false, .. });
        p.due || begins || !self.sendable(p).is_empty()
    }

    /// Writes all messages the followers should get now. Does nothing on other nodes: they have no peers.
    pub(super) fn replicate(&mut self) {
        for k in 0..self.peers.len() {
            while self.has_mail_for(&self.peers[k]) {
                let (peer, msg) = self.next_message(self.peers[k].clone());
                self.round += 1;
                self.send(peer.id, msg);
                self.peers[k] = peer;
            }
        }
    }

    fn next_message(&self, mut p: Peer) -> (Peer, Msg) {
        let (term, round) = (self.term, self.round + 1);
        p.due = false;
        let connects = self.log.term_at(p.next - 1).is_some();
        let (wanted, patience) = match p.flow {
            Flow::Snapshot { sent, patience, .. } => (!sent, patience),
            _ => (!connects, self.cfg.election_ticks),
        };
        if let Some(snapshot) = self.log.snapshot().filter(|_| wanted) {
            if !connects {
                p.next = snapshot.last_index + 1;
            }
            p.flow = Flow::Snapshot { sent: true, waited: 0, patience };
            p.settled_round = round;
            return (p, Msg::InstallSnapshot { term, snapshot: Box::new(snapshot.clone()), round });
        }
        // While a snapshot travels, heartbeats claim its end: refused until it arrives, then accepted.
        let prev_index = (p.next - 1).max(self.log.start());
        let prev_term = self.log.term_at(prev_index).unwrap_or(0);
        let entries = self.sendable(&p).to_vec();
        match &mut p.flow {
            Flow::Probe { sent } => *sent = true,
            Flow::Stream => p.next += entries.len() as u64,
            Flow::Snapshot { .. } => {}
        }
        (p, Msg::Append { term, prev_index, prev_term, entries, commit: self.commit, round })
    }

    /// Which peer gave this answer, if it is for this leader in this term. Any such answer proves that at
    /// `round` the peer followed nobody newer.
    fn answered(&mut self, from: NodeId, term: Term, round: u64) -> Option<usize> {
        if term > self.term {
            self.become_follower(term, None);
        }
        if term != self.term || round > self.round {
            return None;
        }
        let k = self.peers.iter().position(|p| p.id == from)?;
        let peer = &mut self.peers[k];
        peer.silent = 0;
        peer.acked_round = peer.acked_round.max(round);
        Some(k)
    }

    pub(super) fn on_match(&mut self, from: NodeId, term: Term, match_index: Index, round: u64) {
        let Some(k) = self.answered(from, term, round) else { return };
        let peer = &mut self.peers[k];
        if match_index <= self.log.last_index() {
            if match_index > peer.match_index {
                peer.match_index = match_index;
                peer.matched_round = self.round;
            }
            // Also ends a probe or a snapshot, but not when an older answer confirms less than was asked.
            if peer.next <= peer.match_index + 1 {
                if matches!(peer.flow, Flow::Snapshot { .. }) {
                    peer.settled_round = self.round; // Heartbeats that overtook it were refused.
                }
                peer.next = peer.match_index + 1;
                peer.flow = Flow::Stream;
            }
        }
        self.advance_commit();
        self.confirm_reads();
    }

    pub(super) fn on_mismatch(&mut self, from: NodeId, term: Term, hint: Index, round: u64) {
        let Some(k) = self.answered(from, term, round) else { return };
        self.peers[k].refused(&self.log, hint, round, self.round, self.cfg.election_ticks);
        self.confirm_reads();
    }

    /// The highest value that a majority has reached, given this node's own.
    fn majority(&self, own: u64, of: impl Fn(&Peer) -> u64) -> u64 {
        let mut values: Vec<u64> = self.peers.iter().map(of).chain([own]).collect();
        values.sort_unstable_by(|a, b| b.cmp(a));
        values[self.quorum() - 1]
    }

    pub(super) fn advance_commit(&mut self) {
        if self.role != Role::Leader {
            return;
        }
        let index = self.majority(self.stable, |p| p.match_index);
        // Being on a majority of disks does not decide an entry of an older term: a node with a newer last
        // term can still win and overwrite it. An entry of this term on top of it rules that out.
        let decided = self.log.term_at(index) == Some(self.term) || self.cfg.mutants.has(Mutant::CommitOldTerm);
        if index > self.commit && decided {
            self.commit = index;
            self.confirm_reads();
        }
    }

    pub(super) fn enqueue_read(&mut self, ctx: u64) {
        if self.cfg.mutants.has(Mutant::StaleReads) {
            self.confirmed_reads.push((ctx, self.commit));
            return;
        }
        // `commit` may lag behind what earlier leaders decided, but nothing they decided is past our no-op.
        let index = self.commit.max(self.term_start);
        self.reads.push_back(Read { ctx, round: self.round + 1, index });
        for p in &mut self.peers {
            p.due = true;
        }
        self.confirm_reads();
    }

    fn confirm_reads(&mut self) {
        if self.reads.is_empty() {
            return;
        }
        let round = self.majority(u64::MAX, |p| p.acked_round);
        while let Some(read) = self.reads.front().filter(|r| r.round <= round && r.index <= self.commit) {
            self.confirmed_reads.push((read.ctx, read.index));
            self.reads.pop_front();
        }
    }
}

// Follower.
impl Raft {
    /// False when `term` is over. A second leader in our own term cannot exist, so a leader refuses it too.
    fn follow(&mut self, from: NodeId, term: Term) -> bool {
        if term < self.term || (term == self.term && self.role == Role::Leader) {
            return false;
        }
        self.become_follower(term, Some(from));
        self.reset_timer();
        true
    }

    /// `Ok`: our log equals the leader's up to this index. `Err`: where the leader should try next.
    pub(super) fn on_append(
        &mut self,
        from: NodeId,
        term: Term,
        (prev_index, prev_term): (Index, Term),
        entries: Vec<Entry>,
        commit: Index,
    ) -> Result<Index, Index> {
        if !self.follow(from, term) {
            return Err(self.log.last_index() + 1);
        }
        let base = self.log.base();
        // What the snapshot covers is committed, so it matches without looking.
        if prev_index >= base && self.log.term_at(prev_index) != Some(prev_term) {
            return Err(self.log.conflict_hint(prev_index, prev_term).max(self.commit + 1));
        }
        if self.cfg.mutants.has(Mutant::TruncateAlways) {
            self.truncate(prev_index.max(base));
        }
        let match_index = (prev_index + entries.len() as u64).max(base);
        // The message may be old and our log longer than it knows. Only a real conflict may drop entries.
        let news = entries.iter().position(|e| e.index > base && self.log.term_at(e.index) != Some(e.term));
        if let Some(k) = news {
            let index = entries[k].index;
            if index <= self.commit.min(self.log.last_index()) {
                return Err(self.commit + 1); // No correct leader contradicts a committed entry.
            }
            self.truncate(index - 1);
            self.log.extend(entries.into_iter().skip(k));
        }
        self.commit = self.commit.max(commit.min(match_index));
        Ok(match_index)
    }

    /// Returns the index up to which our log now equals the leader's.
    pub(super) fn on_snapshot(&mut self, from: NodeId, term: Term, snapshot: Snapshot) -> Index {
        // Welcome from a leader of the past too: a snapshot holds only what was decided, and every later
        // leader has that. If a snapshot takes longer than its leader stays in office, all of them are late.
        self.follow(from, term);
        let index = snapshot.last_index;
        if index <= self.commit {
            return self.commit;
        }
        self.commit = index;
        // If the log already has that entry, the snapshot has no news except that it is committed, and the
        // entries after it must stay: they may have been acknowledged.
        if self.log.term_at(index) != Some(snapshot.last_term) {
            self.truncate(0);
            self.log.restore(snapshot);
            self.stable = index;
            self.install = true;
        }
        index
    }
}
