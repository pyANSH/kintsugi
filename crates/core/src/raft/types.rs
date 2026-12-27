//! Data that crosses the boundary between the consensus core and its host.
use crate::engine::{Engine, Envelope};
use crate::mutants::Mutants;
use serde::{Deserialize, Serialize};

pub type NodeId = u8;
pub type Term = u64;
pub type Index = u64;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Payload {
    /// Appended by every new leader so entries of earlier terms can commit.
    Noop,
    Cmd(Envelope),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub term: Term,
    pub index: Index,
    pub payload: Payload,
}

/// Must be on stable storage before any message of the same `Ready` leaves.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HardState {
    pub term: Term,
    pub voted_for: Option<NodeId>,
}

/// The engine after applying everything up to and including `last_index`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    pub last_index: Index,
    pub last_term: Term,
    pub engine: Engine,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Msg {
    PreVote { term: Term, last_index: Index, last_term: Term },
    PreVoteResp { term: Term, granted: bool },
    Vote { term: Term, last_index: Index, last_term: Term },
    VoteResp { term: Term, granted: bool },
    /// Also the heartbeat, when `entries` is empty. `round` is echoed back and is how a leader proves it
    /// was still the leader after a read arrived.
    Append { term: Term, prev_index: Index, prev_term: Term, entries: Vec<Entry>, commit: Index, round: u64 },
    /// On success `match_index` is the last index known to equal the leader's log. On failure `hint` is
    /// where the leader should try next.
    AppendResp { term: Term, ok: bool, match_index: Index, hint: Index, round: u64 },
    InstallSnapshot { term: Term, snapshot: Box<Snapshot>, round: u64 },
    SnapshotResp { term: Term, match_index: Index, round: u64 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Role {
    Follower,
    PreCandidate,
    Candidate,
    Leader,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Config {
    pub id: NodeId,
    /// Every voter, this node included.
    pub voters: Vec<NodeId>,
    /// In ticks. A node campaigns after a random wait in `election_ticks..2*election_ticks`.
    pub election_ticks: u32,
    pub heartbeat_ticks: u32,
    /// Largest number of entries in one append.
    pub max_batch: usize,
    pub seed: u64,
    pub mutants: Mutants,
}

/// Work for the host, in this order: install `snapshot`, write `entries` and `hard_state`, fsync, send
/// `messages`, apply `committed`, answer `reads`, then call `Raft::advance`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Ready {
    /// Replaces the engine, the log and the previous snapshot.
    pub snapshot: Option<Snapshot>,
    /// Overwrites the stored log from `entries[0].index` on; whatever was stored after that is gone.
    pub entries: Vec<Entry>,
    pub hard_state: Option<HardState>,
    pub messages: Vec<(NodeId, Msg)>,
    pub committed: Vec<Entry>,
    /// `(ctx, index)`: the read may be answered once the engine has applied `index`.
    pub reads: Vec<(u64, Index)>,
    /// Reads this node can no longer answer because it lost leadership; the host tells the client to retry.
    pub dropped_reads: Vec<u64>,
}

impl Ready {
    pub fn is_empty(&self) -> bool {
        self.snapshot.is_none()
            && self.entries.is_empty()
            && self.hard_state.is_none()
            && self.messages.is_empty()
            && self.committed.is_empty()
            && self.reads.is_empty()
            && self.dropped_reads.is_empty()
    }
    pub fn needs_sync(&self) -> bool {
        self.snapshot.is_some() || !self.entries.is_empty() || self.hard_state.is_some()
    }
}

/// What a node finds on disk when it starts.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Durable {
    pub hard_state: HardState,
    pub snapshot: Option<Snapshot>,
    /// Contiguous, starting right after the snapshot.
    pub entries: Vec<Entry>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotLeader {
    pub leader: Option<NodeId>,
}
