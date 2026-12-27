//! Client sessions: the memory that turns "at least once" delivery into "applied once".
use super::types::{ClientId, Epoch, Millis, Reply, RunId};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Engine time without a request after which a client may be forgotten.
pub const SESSION_IDLE_MS: Millis = 60 * 60 * 1000;

/// This many clients are remembered however long they are idle. Engine time can jump, when a clock is wrong or
/// a machine slept, and must not take away the memory of requests that are still being repeated.
pub const RETAINED_SESSIONS: usize = 1000;

/// The run and epoch whose lease a reply speaks for.
pub type Lease = (RunId, Epoch);

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Session {
    seq: u64,
    reply: Reply,
    /// Set if the reply lets a worker act. Such a reply is worth nothing once the lease is gone.
    permit: Option<Lease>,
    last_seen: Millis,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Sessions {
    by_client: BTreeMap<ClientId, Session>,
    /// The same sessions, longest idle first.
    by_age: BTreeSet<(Millis, ClientId)>,
}

impl Sessions {
    /// The answer to a request that must not be applied: a repeat, or one older than the last. The caller
    /// checks that the lease, if there is one, still stands.
    pub fn recall(&mut self, client: ClientId, seq: u64, now: Millis) -> Option<(Reply, Option<Lease>)> {
        let session = self.by_client.get_mut(&client)?;
        if seq > session.seq {
            return None;
        }
        if seq < session.seq {
            return Some((Reply::StaleSeq, None));
        }
        self.by_age.remove(&(session.last_seen, client));
        self.by_age.insert((now, client));
        session.last_seen = now;
        Some((session.reply.clone(), session.permit))
    }

    pub fn store(&mut self, client: ClientId, seq: u64, reply: Reply, permit: Option<Lease>, now: Millis) {
        let session = Session { seq, reply, permit, last_seen: now };
        if let Some(old) = self.by_client.insert(client, session) {
            self.by_age.remove(&(old.last_seen, client));
        }
        self.by_age.insert((now, client));
    }

    /// Driven by engine time only, so every replica forgets a client at the same log entry.
    pub fn expire(&mut self, now: Millis) {
        while let Some(&(last_seen, client)) = self.by_age.first() {
            if now - last_seen <= SESSION_IDLE_MS || self.by_age.len() <= RETAINED_SESSIONS {
                break;
            }
            self.by_age.pop_first();
            self.by_client.remove(&client);
        }
    }

    pub fn reply(&self, client: ClientId, seq: u64) -> Option<(&Reply, Option<Lease>)> {
        self.by_client.get(&client).filter(|s| s.seq == seq).map(|s| (&s.reply, s.permit))
    }
}
