//! Known-bad variants of the protocol. A checker that never fires proves nothing, so the simulator turns
//! these on one at a time and must catch every one.
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[repr(u32)]
pub enum Mutant {
    /// Leader commits entries of older terms by counting replicas (Raft paper, figure 8).
    CommitOldTerm = 1 << 0,
    /// `voted_for` is not written to disk, so a restarted node can vote twice in one term.
    ForgetVote = 1 << 1,
    /// Messages leave before the write they promise has been fsynced.
    AckBeforeFsync = 1 << 2,
    /// Followers drop their tail on every append, so a delayed old message erases acknowledged entries.
    TruncateAlways = 1 << 3,
    /// Leader answers reads from memory without confirming it is still the leader.
    StaleReads = 1 << 4,
    /// The engine accepts work from a worker whose lease was given to somebody else.
    NoFencing = 1 << 5,
    /// Retried client requests are applied again.
    NoDedup = 1 << 6,
    /// Snapshots leave out the client sessions, so dedup forgets after a restore.
    SnapshotDropsSessions = 1 << 7,
    /// Workers call the outside world before the journal has recorded the intent.
    EffectBeforeIntent = 1 << 8,
    /// An in-doubt at-most-once step is simply run again.
    BlindRetry = 1 << 9,
    /// In doubt, the worker asks "did it happen?" but does not fence the old attempt first.
    ProbeWithoutFence = 1 << 10,
    /// Retries use a fresh idempotency key each time.
    FreshKeyOnRetry = 1 << 11,
}

impl Mutant {
    pub const ALL: [Mutant; 12] = [
        Mutant::CommitOldTerm,
        Mutant::ForgetVote,
        Mutant::AckBeforeFsync,
        Mutant::TruncateAlways,
        Mutant::StaleReads,
        Mutant::NoFencing,
        Mutant::NoDedup,
        Mutant::SnapshotDropsSessions,
        Mutant::EffectBeforeIntent,
        Mutant::BlindRetry,
        Mutant::ProbeWithoutFence,
        Mutant::FreshKeyOnRetry,
    ];
}

/// A set of mutants. Without the `mutants` feature none has any effect and every check compiles away.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mutants(u32);

impl Mutants {
    pub const NONE: Mutants = Mutants(0);

    pub fn with(self, m: Mutant) -> Self {
        Mutants(self.0 | m as u32)
    }
    #[inline(always)]
    pub fn has(self, m: Mutant) -> bool {
        cfg!(feature = "mutants") && self.0 & m as u32 != 0
    }
    pub fn is_empty(self) -> bool {
        self.0 == 0
    }
}
