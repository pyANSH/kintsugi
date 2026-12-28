//! Commands, replies and records of the durable agent engine.
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub type RunId = u64;
pub type WorkerId = u64;
pub type ClientId = u64;
/// Grows every time a run is handed to a worker. Anything stamped with an older epoch is refused.
pub type Epoch = u64;
pub type Millis = u64;

/// One client request as it is stored in the log.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Envelope {
    /// `client == 0` means "the leader itself" (clock ticks): no session, no dedup.
    pub client: ClientId,
    /// Starts at 1 and grows by one per new request. A client has one request in flight at a time and
    /// repeats it with the same `seq` until it gets a reply.
    pub seq: u64,
    /// Stamped by the leader when it proposes, see [`HostClock`](super::HostClock). The engine clock is the
    /// maximum it has seen.
    pub now: Millis,
    pub cmd: Command,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum StepKind {
    /// Safe to run any number of times (model calls, lookups). May run again after a crash.
    Idempotent,
    /// The service remembers `key` and repeats its first answer, so retries are safe.
    Keyed,
    /// The service cannot deduplicate. After a crash the step is in doubt and is never blindly repeated.
    AtMostOnce,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Command {
    /// `key` makes submission idempotent across clients: the same key always names the same run.
    Submit {
        key: String,
        agent: String,
        input: String,
        token_budget: u64,
    },
    /// Ask for one ready run of these `agents`, or of any if the list is empty. Grants a lease for `lease_ms`.
    Poll {
        worker: WorkerId,
        agents: Vec<String>,
        lease_ms: Millis,
    },
    /// Ask for this very run, if given only while it is still at `epoch`. See the rules in [`crate::engine`].
    Claim {
        run: RunId,
        worker: WorkerId,
        epoch: Option<Epoch>,
        lease_ms: Millis,
    },
    Heartbeat {
        run: RunId,
        epoch: Epoch,
        lease_ms: Millis,
    },
    /// Record the intent to run step `seq` before touching the outside world.
    StepBegin {
        run: RunId,
        epoch: Epoch,
        seq: u32,
        name: String,
        kind: StepKind,
        input: String,
    },
    /// `retry_ms: Some(..)` on an `Err` asks for another attempt after that long.
    StepEnd {
        run: RunId,
        epoch: Epoch,
        seq: u32,
        result: Result<String, String>,
        tokens: u64,
        retry_ms: Option<Millis>,
    },
    /// The worker fenced the old attempt at the service and learned what happened.
    /// `Some(result)`: it did happen. `None`: it did not and now never will, so the step may run again.
    StepResolve {
        run: RunId,
        epoch: Epoch,
        seq: u32,
        happened: Option<Result<String, String>>,
    },
    /// The next three journal a wait as step `seq` and release the worker. Waiting costs nothing.
    Sleep {
        run: RunId,
        epoch: Epoch,
        seq: u32,
        ms: Millis,
    },
    AwaitSignal {
        run: RunId,
        epoch: Epoch,
        seq: u32,
        name: String,
        timeout_ms: Option<Millis>,
    },
    /// Start sub-agents as `(agent, input, token_budget)` and wait for all of them.
    SpawnAll {
        run: RunId,
        epoch: Epoch,
        seq: u32,
        children: Vec<(String, String, u64)>,
    },
    Finish {
        run: RunId,
        epoch: Epoch,
        result: Result<String, String>,
    },
    /// Signals are kept until awaited. The signal `budget` with a number adds that many tokens.
    Signal {
        run: RunId,
        name: String,
        payload: String,
    },
    Cancel {
        run: RunId,
        reason: String,
    },
    /// Proposed by the leader so leases and timers expire even when nobody calls.
    Tick,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Reply {
    Ok,
    Submitted {
        run: RunId,
        existing: bool,
    },
    /// `None`: nothing to do right now.
    Assigned(Option<Box<Assignment>>),
    /// Go ahead. `key` identifies this step at the service and is the same on every attempt.
    Proceed {
        attempt: u32,
        key: String,
    },
    /// Already journalled; do not run it.
    Recorded(Result<String, String>),
    /// An earlier attempt may or may not have happened. Fence and probe the service, then `StepResolve`.
    InDoubt {
        key: String,
    },
    /// The run was parked (waiting, paused or backing off); the worker should drop it and poll again.
    Parked,
    /// The lease belongs to somebody else, or the run is over. Stop immediately.
    Fenced {
        current: Epoch,
    },
    /// The step does not match the journal: the agent is not deterministic. The run fails with this text.
    Diverged(String),
    NotFound,
    /// `seq` is older than the session's last request; its reply is no longer kept.
    StaleSeq,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Assignment {
    pub run: RunId,
    pub epoch: Epoch,
    pub agent: String,
    pub input: String,
    pub journal: Vec<StepRecord>,
    pub lease_until: Millis,
    pub tokens_left: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum StepState {
    /// Intent recorded, outcome unknown. `epoch` is the attempt's lease.
    Started {
        epoch: Epoch,
    },
    /// An `AtMostOnce` step whose worker disappeared.
    InDoubt {
        epoch: Epoch,
    },
    /// Failed, waiting for its next attempt.
    Backoff {
        until: Millis,
        error: String,
    },
    Sleeping {
        until: Millis,
    },
    AwaitingSignal {
        name: String,
        until: Option<Millis>,
    },
    AwaitingChildren {
        runs: Vec<RunId>,
    },
    /// Final and immutable. A finished wait stores: sleep `Ok("")`; signal `Ok(payload)` or
    /// `Err("timeout")`; children `Ok` with a JSON array of `{"ok":..}` or `{"err":..}` in spawn order.
    Done(Result<String, String>),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepRecord {
    pub seq: u32,
    pub name: String,
    /// `None` for waits.
    pub kind: Option<StepKind>,
    pub input: String,
    pub attempts: u32,
    pub tokens: u64,
    pub started_at: Millis,
    pub ended_at: Option<Millis>,
    pub state: StepState,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RunStatus {
    Ready,
    Leased {
        worker: WorkerId,
        until: Millis,
    },
    /// Parked on a sleep, a signal, sub-agents or a retry.
    Waiting,
    /// Token budget used up. Resumes on the signal `budget`.
    Paused,
    Done(Result<String, String>),
    Cancelled(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Run {
    pub id: RunId,
    pub key: String,
    pub agent: String,
    pub input: String,
    pub parent: Option<RunId>,
    pub status: RunStatus,
    pub epoch: Epoch,
    pub token_budget: u64,
    pub tokens_used: u64,
    pub journal: Vec<StepRecord>,
    /// Signals that arrived before anyone awaited them, oldest first.
    pub mailbox: BTreeMap<String, Vec<String>>,
    pub created_at: Millis,
    pub ended_at: Option<Millis>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Query {
    Run(RunId),
    RunByKey(String),
    /// Newest first. With `before` only those with a lower id, so that a long list can be had in parts.
    Runs {
        limit: u32,
        #[serde(default)]
        before: Option<RunId>,
    },
    Stats,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum QueryReply {
    Run(Option<Box<Run>>),
    Runs(Vec<Run>),
    Stats(Stats),
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stats {
    pub ready: u64,
    pub leased: u64,
    pub waiting: u64,
    pub paused: u64,
    pub done: u64,
    pub failed: u64,
    pub cancelled: u64,
    pub tokens_used: u64,
    /// Times a run was taken over from a worker that stopped answering.
    pub takeovers: u64,
    /// Requests refused because their epoch was old.
    pub fenced: u64,
    /// Requests answered from the session table instead of being applied twice.
    pub deduped: u64,
    pub clock: Millis,
}
