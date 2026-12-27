//! Who leads: pre-vote, vote, and the timers behind them.
//!
//! Pre-vote and check-quorum work as a pair. A leader that hears no majority steps down by itself, so
//! followers that do hear it can safely refuse everybody who asks for votes. A node that was cut off can
//! then neither raise the term nor unseat a leader that works.
use super::*;

impl Raft {
    pub(super) fn reset_timer(&mut self) {
        self.elapsed = 0;
        let ticks = u64::from(self.cfg.election_ticks);
        self.timeout = u32::try_from(self.rng.range(ticks, 2 * ticks)).unwrap_or(u32::MAX);
    }

    pub(super) fn become_follower(&mut self, term: Term, leader: Option<NodeId>) {
        if term > self.term {
            self.term = term;
            self.voted_for = None;
        }
        if self.role == Role::Leader {
            self.peers.clear();
            self.dropped_reads.extend(self.reads.drain(..).map(|r| r.ctx));
            self.reset_timer();
        }
        self.role = Role::Follower;
        self.leader = leader;
        self.votes.clear();
    }

    /// Asks whether an election could be won, without touching the term.
    pub(super) fn campaign(&mut self) {
        self.reset_timer();
        if self.term + 1 >= LIMIT {
            return;
        }
        self.role = Role::PreCandidate;
        self.leader = None;
        self.votes.clear();
        let ask = Msg::PreVote {
            term: self.term + 1,
            last_index: self.log.last_index(),
            last_term: self.log.last_term(),
        };
        self.send_to_all(ask);
        self.count_vote(self.cfg.id);
    }

    fn stand_for_election(&mut self) {
        self.reset_timer();
        self.role = Role::Candidate;
        self.term += 1;
        self.voted_for = Some(self.cfg.id);
        self.votes.clear();
        let ask =
            Msg::Vote { term: self.term, last_index: self.log.last_index(), last_term: self.log.last_term() };
        self.send_to_all(ask);
        self.count_vote(self.cfg.id);
    }

    fn count_vote(&mut self, from: NodeId) {
        self.votes.insert(from);
        if self.votes.len() < self.quorum() {
            return;
        }
        match self.role {
            Role::PreCandidate => self.stand_for_election(),
            Role::Candidate => self.become_leader(),
            Role::Follower | Role::Leader => {}
        }
    }

    pub(super) fn on_pre_vote(&mut self, from: NodeId, term: Term, last_index: Index, last_term: Term) {
        let granted = term > self.term && !self.hears_leader() && self.is_current(last_index, last_term);
        // A refusal carries our own term, which is how a node that fell behind catches up.
        let term = if granted { term } else { self.term };
        self.send(from, Msg::PreVoteResp { term, granted });
    }

    pub(super) fn on_pre_vote_resp(&mut self, from: NodeId, term: Term, granted: bool) {
        if granted {
            if self.role == Role::PreCandidate && term == self.term + 1 {
                self.count_vote(from);
            }
        } else if term > self.term {
            self.become_follower(term, None);
        }
    }

    pub(super) fn on_vote(&mut self, from: NodeId, term: Term, last_index: Index, last_term: Term) {
        if term > self.term {
            if self.hears_leader() {
                return;
            }
            self.become_follower(term, None);
        }
        let free = self.voted_for.is_none() || self.voted_for == Some(from);
        let granted = term == self.term && free && self.is_current(last_index, last_term);
        if granted {
            self.voted_for = Some(from);
            self.reset_timer();
        }
        self.send(from, Msg::VoteResp { term: self.term, granted });
    }

    pub(super) fn on_vote_resp(&mut self, from: NodeId, term: Term, granted: bool) {
        if term > self.term {
            self.become_follower(term, None);
        } else if granted && term == self.term && self.role == Role::Candidate {
            self.count_vote(from);
        }
    }

    /// A working leader is known. A leader knows itself: check-quorum deposes it when that is wrong.
    fn hears_leader(&self) -> bool {
        self.role == Role::Leader || (self.leader.is_some() && self.elapsed < self.cfg.election_ticks)
    }

    /// A log ending like this holds everything ours can have helped to commit.
    fn is_current(&self, last_index: Index, last_term: Term) -> bool {
        (last_term, last_index) >= (self.log.last_term(), self.log.last_index())
    }
}
