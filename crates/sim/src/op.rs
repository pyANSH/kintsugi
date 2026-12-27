//! Everything that can be done to a universe from outside. A scenario plus a list of timed ops is a
//! complete, replayable description of a history; the hunter shrinks that list, the lab records it.
use kintsugi_core::mutants::Mutant;
use kintsugi_core::raft::NodeId;
use serde::{Deserialize, Serialize};

/// Virtual time in microseconds since the universe began.
pub type Micros = u64;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Service {
    /// Language model: idempotent but costs tokens and answers differently each time it is asked.
    Model,
    /// Deduplicates on the idempotency key.
    Bank,
    /// Cannot deduplicate, but can fence an old attempt and say whether it happened.
    Mail,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Op {
    /// Power loss: memory and everything not yet fsynced is gone. `torn`: the last write is
    /// partly on disk, or whole and nobody was told.
    CrashNode {
        node: NodeId,
        torn: bool,
    },
    RestartNode {
        node: NodeId,
    },
    /// Nodes in different groups cannot talk. Nodes not listed are alone. Workers and clients reach all.
    Partition {
        groups: Vec<Vec<NodeId>>,
    },
    /// One direction only.
    CutLink {
        from: NodeId,
        to: NodeId,
    },
    Heal,
    /// What is on its way between these nodes now arrives this long from now, whenever it was due. A long time holds it
    /// back, and a short one lets it go.
    Delay {
        from: NodeId,
        to: NodeId,
        us: Micros,
    },
    /// Per message, in parts per million.
    NetFaults {
        drop_ppm: u32,
        dup_ppm: u32,
        slow_ppm: u32,
    },
    SlowDisk {
        node: NodeId,
        fsync_us: Micros,
    },
    /// Shift this node's clock (it stamps engine time when it leads).
    SkewClock {
        node: NodeId,
        ms: i64,
    },
    CrashWorker {
        worker: u64,
    },
    RestartWorker {
        worker: u64,
    },
    /// The worker freezes (long GC, laptop lid) and wakes up believing nothing happened: a zombie.
    PauseWorker {
        worker: u64,
        us: Micros,
    },
    ServiceDown {
        service: Service,
        us: Micros,
    },
    Submit {
        agent: String,
        input: String,
    },
    Signal {
        run: u64,
        name: String,
        payload: String,
    },
    Cancel {
        run: u64,
    },
    /// Whoever submits a run from now on gives it this many tokens.
    Budget {
        tokens: u64,
    },
    /// Somebody wants to see the newest runs.
    List {
        limit: u32,
    },
    /// From now on workers ask a person, not the mail service, what became of a mail.
    AskPeople,
    /// If the last step of this run is a mail in doubt, a person bars whatever is still on its way to the mail
    /// service, looks into the outbox, and tells the cluster whether the mail went out.
    LookUp {
        run: u64,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimedOp {
    pub at: Micros,
    #[serde(flatten)]
    pub op: Op,
}

/// How fast things happen in virtual time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Pace {
    /// Realistic milliseconds, for hunting.
    #[default]
    Fast,
    /// Slow enough to watch: at speed 1x every message can be followed by eye.
    Lab,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Scenario {
    pub seed: u64,
    pub nodes: u8,
    pub workers: u8,
    /// Runs submitted by the built-in clients, spread over the first part of the run. 0: none.
    pub load: u32,
    /// Approvals are given automatically after a random wait. Off in the lab, where a person approves.
    pub auto_approve: bool,
    #[serde(default)]
    pub timing: Pace,
    pub mutants: Vec<Mutant>,
    pub ops: Vec<TimedOp>,
}
