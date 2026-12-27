//! What the lab draws. Plain data, serialised to JSON for the page; also what the real cluster streams in
//! live mode, so one page shows both.
use crate::op::Micros;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct View {
    pub now: Micros,
    pub headline: Headline,
    pub nodes: Vec<NodeView>,
    /// In flight right now.
    pub messages: Vec<MsgView>,
    /// Pairs that cannot talk, `(from, to)`.
    pub cuts: Vec<(u8, u8)>,
    pub workers: Vec<WorkerView>,
    /// Newest first, at most 40.
    pub runs: Vec<RunView>,
    pub services: Vec<ServiceView>,
    /// Newest last, at most 200; `id` grows by one, so the page can tell what is new.
    pub events: Vec<EventView>,
    pub violations: Vec<ViolationView>,
    pub totals: Totals,
}

/// What is going on now, for somebody who does not know Raft.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Headline {
    pub title: String,
    pub detail: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct NodeView {
    pub id: u8,
    pub up: bool,
    /// "follower" | "pre_candidate" | "candidate" | "leader", and of real nodes also "silent": gives no answer, and
    /// "stopped": it is down, but did not crash
    pub role: String,
    pub term: u64,
    pub voted_for: Option<u8>,
    pub first_index: u64,
    pub last_index: u64,
    /// Highest index that would survive a power cut now.
    pub durable_index: u64,
    pub commit: u64,
    pub applied: u64,
    /// Terms of the last (up to) 24 entries of the record, oldest first. Those that are folded into the snapshot are
    /// part of it, though the log does not hold them any more.
    pub tail_terms: Vec<u64>,
    /// Times this node has crashed. The page draws one gold seam for each.
    pub crashes: u32,
    pub fsyncing: bool,
    pub clock_skew_ms: i64,
    /// Engine state digest at `applied`, as hex.
    pub digest: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct MsgView {
    pub id: u64,
    /// "n0".."n6" node, "w1".. worker, "c1".. client, "model" | "bank" | "mail" service
    pub from: String,
    pub to: String,
    /// "vote" | "append" | "heartbeat" | "ack" | "snapshot" | "request" | "reply" | "call" | "result"
    pub kind: String,
    pub sent: Micros,
    pub arrives: Micros,
    /// Will be lost on the way.
    pub lost: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct WorkerView {
    pub id: u64,
    /// "idle" | "busy" | "paused" | "down"
    pub state: String,
    pub run: Option<u64>,
    pub epoch: u64,
    /// What it is doing, in a few words.
    pub doing: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RunView {
    pub id: u64,
    pub agent: String,
    pub title: String,
    /// "ready" | "leased" | "waiting" | "paused" | "done" | "failed" | "cancelled"
    pub status: String,
    pub worker: Option<u64>,
    pub parent: Option<u64>,
    pub epoch: u64,
    pub tokens: u64,
    pub budget: u64,
    pub result: Option<String>,
    /// Set while a person has to approve something.
    pub needs_approval: bool,
    /// How many steps it will probably take in all. 0: unknown.
    pub planned: u32,
    /// Anything worth saying about it now: "Worker 1 vanished. Worker 2 carries on from step 4."
    pub note: Option<String>,
    pub steps: Vec<StepView>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct StepView {
    pub name: String,
    /// "idempotent" | "keyed" | "at_most_once" | "wait"
    pub kind: String,
    /// "started" | "in_doubt" | "backoff" | "waiting" | "done" | "failed"
    pub state: String,
    pub attempts: u32,
    pub tokens: u64,
    pub result: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ServiceView {
    /// "model" | "bank" | "mail"
    pub id: String,
    pub up: bool,
    pub calls: u64,
    /// Calls that changed the world.
    pub effects: u64,
    /// Repeats the service recognised and answered from memory, or fenced off.
    pub absorbed: u64,
    /// Effects that happened twice for one step. Anything but 0 is a bug.
    pub duplicates: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct EventView {
    pub id: u64,
    pub at: Micros,
    /// "crash" | "restart" | "leader" | "partition" | "heal" | "takeover" | "fenced" | "in_doubt" |
    /// "resolved" | "submit" | "done" | "failed" | "effect" | "approval" | "snapshot" | "violation" | "info"
    pub kind: String,
    pub text: String,
    /// Ids as in `MsgView`, or "r12" for a run.
    pub about: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ViolationView {
    pub at: Micros,
    /// Name of the broken rule, e.g. "election_safety".
    pub rule: String,
    pub text: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Totals {
    pub runs_done: u64,
    pub runs_open: u64,
    pub crashes: u64,
    pub elections: u64,
    pub takeovers: u64,
    pub fenced: u64,
    pub tokens: u64,
    /// Model tokens a runtime without a journal would have spent again after every crash.
    pub tokens_saved: u64,
    /// Model tokens really spent twice (a crash hit before the answer was journalled).
    pub tokens_respent: u64,
    pub checks: u64,
}
