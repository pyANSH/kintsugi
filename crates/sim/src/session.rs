//! One conversation with the cluster: finds the leader and repeats a request until it is answered.
use crate::ctx::{Ctx, Event};
use crate::net::{Addr, Ask, Body, Told};
use kintsugi_core::engine::{ClientId, QueryReply, Reply};
use kintsugi_core::raft::NodeId;
use std::sync::Arc;

#[derive(Clone, Debug)]
pub struct Session {
    pub client: ClientId,
    owner: Addr,
    seq: u64,
    /// The node that led when last heard of.
    node: NodeId,
    ask: Option<Arc<Ask>>,
    /// Counts sends, so that a timer can tell whether it is about the last one.
    tries: u64,
}

pub enum Heard {
    Done(Reply),
    Seen(QueryReply),
}

/// Session ids of a worker carry its number and how often it has started: after a crash it does not know
/// where it was in the old session, so it opens a new one.
pub fn worker_session(worker: u64, start: u32, heart: bool) -> ClientId {
    (worker << 32) | (u64::from(start) << 1) | u64::from(heart)
}

/// The worker behind a session, if it is one.
pub fn worker_of(client: ClientId) -> Option<u64> {
    (client >> 32 != 0).then_some(client >> 32)
}

impl Session {
    pub fn new(owner: Addr, client: ClientId, ctx: &mut Ctx) -> Session {
        let node = ctx.rng.range(0, ctx.nodes.into()) as NodeId;
        Session { client, owner, seq: 0, node, ask: None, tries: 0 }
    }

    /// Two sessions of one process share what they know about the leader.
    pub fn follow(&mut self, other: &Session) {
        self.node = other.node;
    }

    pub fn is_idle(&self) -> bool {
        self.ask.is_none()
    }

    /// Asks something new. Whatever was asked before is forgotten, answered or not.
    pub fn ask(&mut self, ctx: &mut Ctx, ask: Ask) {
        self.seq += 1;
        self.ask = Some(Arc::new(ask));
        self.send(ctx);
    }

    fn send(&mut self, ctx: &mut Ctx) {
        let Some(ask) = &self.ask else { return };
        let body = Body::Ask { client: self.client, seq: self.seq, ask: ask.clone() };
        ctx.send(self.owner, Addr::Node(self.node), body);
        self.wait(ctx, ctx.timing.request_timeout);
    }

    fn wait(&mut self, ctx: &mut Ctx, delay: u64) {
        self.tries += 1;
        ctx.after(delay, Event::Resend { owner: self.owner, client: self.client, tries: self.tries });
    }

    pub fn on_resend(&mut self, ctx: &mut Ctx, tries: u64) {
        if tries == self.tries && self.ask.is_some() {
            self.node = (self.node + 1) % ctx.nodes;
            self.send(ctx);
        }
    }

    /// The question and its answer, if this settles it.
    pub fn on_told(&mut self, ctx: &mut Ctx, seq: u64, told: Told) -> Option<(Arc<Ask>, Heard)> {
        if seq != self.seq || self.ask.is_none() {
            return None;
        }
        let heard = match told {
            Told::Done(reply) => Heard::Done(reply),
            Told::Seen(reply) => Heard::Seen(reply),
            Told::NotLeader(Some(leader)) if leader != self.node => {
                self.node = leader;
                self.send(ctx);
                return None;
            }
            Told::NotLeader(_) => {
                self.wait(ctx, ctx.timing.redirect_wait);
                return None;
            }
        };
        let ask = self.ask.take()?;
        if let (Ask::Do(cmd), Heard::Done(reply)) = (&*ask, &heard) {
            ctx.check.told(ctx.now, self.client, seq, cmd, reply);
        }
        Some((ask, heard))
    }
}
