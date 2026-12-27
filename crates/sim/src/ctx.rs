//! What every actor needs: the clock, the queue, the network, and somebody who watches.
use crate::check::Checker;
use crate::client::{Errand, Job};
use crate::net::{Addr, Body, Net, Packet};
use crate::op::{Micros, Service};
use crate::story::Story;
use crate::timing::Timing;
use kintsugi_core::engine::ClientId;
use kintsugi_core::mutants::Mutants;
use kintsugi_core::raft::NodeId;
use kintsugi_core::rng::Rng;
use std::collections::BTreeMap;
use std::sync::Arc;

#[derive(Clone, Debug)]
pub enum Event {
    Deliver(Arc<Packet>),
    /// A service has finished thinking.
    Depart {
        from: Service,
        to: Addr,
        body: Body,
    },
    /// `start` counts the starts of a node, so timers of an earlier life die with it.
    Tick {
        node: NodeId,
        start: u32,
    },
    DiskDone {
        node: NodeId,
        start: u32,
    },
    Resend {
        owner: Addr,
        client: ClientId,
        tries: u64,
    },
    Alarm {
        worker: u64,
        token: u64,
    },
    Beat {
        worker: u64,
        token: u64,
    },
    Wake {
        worker: u64,
    },
    Errand {
        client: u64,
        errand: Errand,
    },
    Look {
        client: u64,
    },
    /// Time to ask whether everything still moves.
    Watch,
}

#[derive(Clone, Debug)]
pub struct Ctx {
    pub now: Micros,
    pub timing: Timing,
    pub mutants: Mutants,
    /// How many nodes there are.
    pub nodes: u8,
    /// Ordered by time, then by who was queued first.
    pub queue: BTreeMap<(Micros, u64), Event>,
    last_id: u64,
    pub net: Net,
    /// For the waits and whims of workers and clients.
    pub rng: Rng,
    pub check: Checker,
    pub story: Story,
    /// Runs people told each other about.
    pub jobs: Vec<Job>,
}

impl Ctx {
    pub fn new(timing: Timing, mutants: Mutants, nodes: u8, rng: &mut Rng) -> Ctx {
        Ctx {
            now: 0,
            timing,
            mutants,
            nodes,
            queue: BTreeMap::new(),
            last_id: 0,
            net: Net::new(rng.split()),
            rng: rng.split(),
            check: Checker::new(nodes),
            story: Story::default(),
            jobs: Vec::new(),
        }
    }

    /// Never the same number twice, whatever it is for.
    pub fn next_id(&mut self) -> u64 {
        self.last_id += 1;
        self.last_id
    }

    pub fn after(&mut self, delay: Micros, event: Event) {
        let id = self.next_id();
        self.queue.insert((self.now.saturating_add(delay), id), event);
    }

    /// Some time within the range.
    pub fn draw(&mut self, (lo, hi): (Micros, Micros)) -> Micros {
        self.rng.range(lo, hi)
    }

    pub fn send(&mut self, from: Addr, to: Addr, body: Body) {
        for trip in self.net.trips(self.now, from, to, &self.timing) {
            let id = self.next_id();
            let (sent, arrives, lost) = (self.now, trip.arrives, trip.lost);
            let packet = Packet { id, from, to, body: body.clone(), sent, arrives, lost };
            self.queue.insert((arrives, id), Event::Deliver(Arc::new(packet)));
        }
    }
}
