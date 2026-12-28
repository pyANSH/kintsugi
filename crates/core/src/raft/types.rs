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

/// The term and the vote, which a node must never take back.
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
    PreVote {
        term: Term,
        last_index: Index,
        last_term: Term,
    },
    PreVoteResp {
        term: Term,
        granted: bool,
    },
    Vote {
        term: Term,
        last_index: Index,
        last_term: Term,
    },
    VoteResp {
        term: Term,
        granted: bool,
    },
    /// Also the heartbeat, when `entries` is empty. `round` is echoed back and is how a leader proves it
    /// was still the leader after a read arrived.
    Append {
        term: Term,
        prev_index: Index,
        prev_term: Term,
        entries: Vec<Entry>,
        commit: Index,
        round: u64,
    },
    /// On success `match_index` is the last index known to equal the leader's log. On failure `hint` is
    /// where the leader should try next.
    AppendResp {
        term: Term,
        ok: bool,
        match_index: Index,
        hint: Index,
        round: u64,
    },
    InstallSnapshot {
        term: Term,
        snapshot: Box<Snapshot>,
        round: u64,
    },
    SnapshotResp {
        term: Term,
        match_index: Index,
        round: u64,
    },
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

/// What has to be on stable storage before the host does anything else that the same [`Ready`] asks for.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Writes {
    /// Replaces the engine, the log and the previous snapshot.
    pub snapshot: Option<Snapshot>,
    /// Overwrites the stored log from `entries[0].index` on; whatever was stored after that is gone.
    pub entries: Vec<Entry>,
    pub hard_state: Option<HardState>,
}

impl Writes {
    pub fn is_empty(&self) -> bool {
        self.snapshot.is_none() && self.entries.is_empty() && self.hard_state.is_none()
    }
}

/// What the host does once the writes are on stable storage, in this order. After that it calls `Raft::advance`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Work {
    pub messages: Vec<(NodeId, Msg)>,
    /// It is on disk. Its engine replaces the one of the host.
    pub snapshot: Option<Snapshot>,
    /// To be applied to the engine.
    pub committed: Vec<Entry>,
    /// `(ctx, index)`: the read may be answered once the engine has applied `index`.
    pub reads: Vec<(u64, Index)>,
    /// Reads this node can no longer answer because it lost leadership; the host tells the client to retry.
    pub dropped_reads: Vec<u64>,
}

/// What Raft wants of its host: first the writes, then the work. A host cannot take the work first, because the writes
/// are gone when it has it:
///
/// ```
/// # use kintsugi_core::raft::{Ready, Work, Writes};
/// fn host(ready: Ready, fsync: impl Fn(&Writes)) -> Work {
///     if let Some(writes) = ready.writes() {
///         fsync(writes);
///     }
///     ready.written()
/// }
/// ```
///
/// ```compile_fail,E0382
/// # use kintsugi_core::raft::{Ready, Work, Writes};
/// fn host(ready: Ready, fsync: impl Fn(&Writes)) -> Work {
///     let work = ready.written();
///     if let Some(writes) = ready.writes() {
///         fsync(writes);
///     }
///     work
/// }
/// ```
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[must_use]
pub struct Ready {
    pub(super) writes: Writes,
    pub(super) work: Work,
}

impl Ready {
    pub fn is_empty(&self) -> bool {
        self.writes.is_empty() && self.work == Work::default()
    }

    /// `None`: nothing has to be written.
    pub fn writes(&self) -> Option<&Writes> {
        Some(&self.writes).filter(|writes| !writes.is_empty())
    }

    /// By this call the host says that the writes, if there are any, are on stable storage. In return it gets the work.
    pub fn written(self) -> Work {
        Work { snapshot: self.writes.snapshot, ..self.work }
    }

    /// Breaks the order on purpose, for `Mutant::AckBeforeFsync`.
    #[cfg(feature = "mutants")]
    pub fn messages_before_the_fsync(&mut self) -> Vec<(NodeId, Msg)> {
        std::mem::take(&mut self.work.messages)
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
