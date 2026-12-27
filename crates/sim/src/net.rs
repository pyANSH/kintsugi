//! The network: who can reach whom, how long it takes, and what gets lost.
use crate::op::{Micros, Service};
use crate::services::{Answer, Request};
use crate::timing::Timing;
use kintsugi_core::engine::{ClientId, Command, Query, QueryReply, Reply};
use kintsugi_core::raft::{Msg, NodeId};
use kintsugi_core::rng::Rng;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Addr {
    Node(NodeId),
    Worker(u64),
    Client(u64),
    Service(Service),
}

/// The short form used in views: "n0", "w1", "c1", "bank".
impl fmt::Display for Addr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Addr::Node(id) => write!(f, "n{id}"),
            Addr::Worker(id) => write!(f, "w{id}"),
            Addr::Client(id) => write!(f, "c{id}"),
            Addr::Service(Service::Model) => f.write_str("model"),
            Addr::Service(Service::Bank) => f.write_str("bank"),
            Addr::Service(Service::Mail) => f.write_str("mail"),
        }
    }
}

/// What a client or worker asks the cluster.
#[derive(Clone, Debug)]
pub enum Ask {
    Do(Command),
    See(Query),
}

#[derive(Clone, Debug)]
pub enum Told {
    Done(Reply),
    Seen(QueryReply),
    NotLeader(Option<NodeId>),
}

#[derive(Clone, Debug)]
pub enum Body {
    Raft(Msg),
    Ask { client: ClientId, seq: u64, ask: Arc<Ask> },
    Told { client: ClientId, seq: u64, told: Told },
    Call { ticket: u64, request: Arc<Request> },
    Result { ticket: u64, answer: Answer },
}

impl Body {
    pub fn kind(&self) -> &'static str {
        match self {
            Body::Raft(msg) => match msg {
                Msg::PreVote { .. } | Msg::PreVoteResp { .. } | Msg::Vote { .. } | Msg::VoteResp { .. } => "vote",
                Msg::Append { entries, .. } if entries.is_empty() => "heartbeat",
                Msg::Append { .. } => "append",
                Msg::AppendResp { .. } | Msg::SnapshotResp { .. } => "ack",
                Msg::InstallSnapshot { .. } => "snapshot",
            },
            Body::Ask { .. } => "request",
            Body::Told { .. } => "reply",
            Body::Call { .. } => "call",
            Body::Result { .. } => "result",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Packet {
    pub id: u64,
    pub from: Addr,
    pub to: Addr,
    pub body: Body,
    pub sent: Micros,
    pub arrives: Micros,
    pub lost: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Faults {
    pub drop_ppm: u32,
    pub dup_ppm: u32,
    pub slow_ppm: u32,
}

/// When one copy of a message arrives, or would have.
pub struct Trip {
    pub arrives: Micros,
    pub lost: bool,
}

#[derive(Clone, Debug)]
pub struct Net {
    rng: Rng,
    pub cuts: BTreeSet<(NodeId, NodeId)>,
    pub faults: Faults,
    /// Last regular arrival per link. Links are connections: they keep the order unless a fault strikes.
    links: BTreeMap<(Addr, Addr), Micros>,
}

impl Net {
    pub fn new(rng: Rng) -> Net {
        Net { rng, cuts: BTreeSet::new(), faults: Faults::default(), links: BTreeMap::new() }
    }

    /// The copies of a message sent now, one as a rule.
    pub fn trips(&mut self, now: Micros, from: Addr, to: Addr, timing: &Timing) -> Vec<Trip> {
        // A service is called over a connection of its own, which may break but never repeats a request.
        let service = matches!((from, to), (Addr::Service(_), _) | (_, Addr::Service(_)));
        let copies = if !service && self.rng.chance(self.faults.dup_ppm) { 2 } else { 1 };
        (0..copies).map(|copy| self.trip(now, from, to, copy > 0, timing)).collect()
    }

    fn trip(&mut self, now: Micros, from: Addr, to: Addr, stray: bool, timing: &Timing) -> Trip {
        let cut = matches!((from, to), (Addr::Node(a), Addr::Node(b)) if self.cuts.contains(&(a, b)));
        let lost = cut | self.rng.chance(self.faults.drop_ppm);
        let slow = self.rng.chance(self.faults.slow_ppm);
        let (lo, hi) = if slow { timing.slow_latency } else { timing.latency };
        let mut arrives = now + self.rng.range(lo, hi);
        if !slow && !stray {
            let last = self.links.entry((from, to)).or_default();
            arrives = arrives.max(*last + 1);
            *last = arrives;
        }
        Trip { arrives, lost }
    }

    pub fn partition(&mut self, nodes: u8, groups: &[Vec<NodeId>]) {
        let group = |id: NodeId| groups.iter().position(|g| g.contains(&id));
        self.cuts.clear();
        for a in 0..nodes {
            for b in 0..nodes {
                if a != b && (group(a).is_none() || group(a) != group(b)) {
                    self.cuts.insert((a, b));
                }
            }
        }
    }
}
