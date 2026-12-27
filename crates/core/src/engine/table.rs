//! All runs, and the indexes that keep every command cheap however many runs there are.
use super::types::{Millis, Run, RunId, RunStatus, WorkerId};
use serde::{Deserialize, Serialize, Serializer};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Deref;
use std::sync::Arc;

/// Closed submissions kept for inspection, and as many closed sub-agents. The two do not compete, so a wide
/// tree cannot push out its own root. Closed children of an open parent are kept on top of these.
pub const RETAINED_RUNS: usize = 1000;

/// Engine time after its end for which a run keeps its submission key, even if the run itself was dropped.
pub const KEY_MEMORY_MS: Millis = 7 * 24 * 60 * 60 * 1000;

/// This many keys of dropped runs are kept however old they are. Engine time can jump, when a clock is wrong or a machine
/// slept, and must not make a repeated submission count twice.
pub const RETAINED_KEYS: usize = 10_000;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Slot {
    run: Run,
    /// When the lease or the wait ends. The key under which `timers` holds this run.
    deadline: Option<Millis>,
    /// When it last became ready. The key under which `ready` holds this run.
    ready_since: Millis,
    children: Vec<RunId>,
    open_children: u64,
    /// The last worker lost the run without letting go of it.
    abandoned: bool,
}

/// A run as it was when somebody asked for it. The engine goes on with a copy if it has to change it.
#[derive(Clone, Debug)]
pub struct SharedRun(Arc<Slot>);

impl Deref for SharedRun {
    type Target = Run;

    fn deref(&self) -> &Run {
        &self.0.run
    }
}

impl Serialize for SharedRun {
    fn serialize<S: Serializer>(&self, to: S) -> Result<S::Ok, S::Error> {
        self.0.run.serialize(to)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Table {
    last_id: RunId,
    /// Copied on write: snapshots, checkpoints and forks of the engine share the journals that did not change.
    slots: BTreeMap<RunId, Arc<Slot>>,
    /// Client submissions only. Sub-agents are not here, so no client key can collide with one.
    by_key: BTreeMap<String, RunId>,
    /// By agent, and then by the time they became ready, not by age: a run that comes back again and again
    /// queues behind the others instead of keeping them from ever starting. No queue is empty.
    ready: BTreeMap<String, BTreeSet<(Millis, RunId)>>,
    timers: BTreeSet<(Millis, RunId)>,
    /// A worker holds at most one run.
    leases: BTreeMap<WorkerId, RunId>,
    /// Closed submissions by the time they ended: next to be dropped first.
    closed_roots: BTreeSet<(Millis, RunId)>,
    /// The same for closed sub-agents whose parent is not open.
    closed_children: BTreeSet<(Millis, RunId)>,
    /// The keys of dropped runs, by the time those ended.
    bare_keys: BTreeMap<(Millis, RunId), String>,
}

pub fn is_open(run: &Run) -> bool {
    !matches!(run.status, RunStatus::Done(_) | RunStatus::Cancelled(_))
}

impl Table {
    pub fn get(&self, id: RunId) -> Option<&Run> {
        self.slots.get(&id).map(|s| &s.run)
    }

    pub fn share(&self, id: RunId) -> Option<SharedRun> {
        self.slots.get(&id).cloned().map(SharedRun)
    }

    /// Newest first, and only those with a lower id if there is one.
    pub fn share_newest(&self, before: Option<RunId>) -> impl Iterator<Item = SharedRun> + '_ {
        self.slots.range(..before.unwrap_or(RunId::MAX)).rev().map(|(_, slot)| SharedRun(slot.clone()))
    }

    /// For everything but `status`, which has indexes to keep: see `wake`, `lease`, `wait`, `pause`, `close`.
    pub fn get_mut(&mut self, id: RunId) -> Option<&mut Run> {
        self.slot(id).map(|s| &mut s.run)
    }

    fn slot(&mut self, id: RunId) -> Option<&mut Slot> {
        self.slots.get_mut(&id).map(Arc::make_mut)
    }

    pub fn runs(&self) -> impl Iterator<Item = &Run> {
        self.slots.values().map(|s| &s.run)
    }

    pub fn by_key(&self, key: &str) -> Option<RunId> {
        self.by_key.get(key).copied()
    }

    /// Of these agents, or of all if none is named.
    pub fn first_ready(&self, agents: &[String]) -> Option<RunId> {
        let first = if agents.is_empty() {
            self.ready.values().filter_map(BTreeSet::first).min()
        } else {
            agents.iter().filter_map(|agent| self.ready.get(agent)?.first()).min()
        };
        first.map(|&(_, id)| id)
    }

    pub fn ready(&self) -> impl Iterator<Item = (&str, usize)> {
        self.ready.iter().map(|(agent, queue)| (agent.as_str(), queue.len()))
    }

    pub fn next_timer(&self) -> Option<(Millis, RunId)> {
        self.timers.first().copied()
    }

    pub fn leased_by(&self, worker: WorkerId) -> Option<RunId> {
        self.leases.get(&worker).copied()
    }

    pub fn children(&self, id: RunId) -> &[RunId] {
        self.slots.get(&id).map_or(&[], |s| &s.children)
    }

    pub fn is_open(&self, id: RunId) -> bool {
        self.get(id).is_some_and(is_open)
    }

    /// Adds a run that is ready to go.
    pub fn insert(
        &mut self,
        parent: Option<RunId>,
        key: String,
        agent: &str,
        input: &str,
        token_budget: u64,
        now: Millis,
    ) -> RunId {
        self.last_id += 1;
        let id = self.last_id;
        match parent.and_then(|p| self.slot(p)) {
            Some(parent) => {
                parent.children.push(id);
                parent.open_children += 1;
            }
            None => {
                self.by_key.insert(key.clone(), id);
            }
        }
        let run = Run {
            id,
            key,
            agent: agent.to_owned(),
            input: input.to_owned(),
            parent,
            status: RunStatus::Ready,
            epoch: 0,
            token_budget,
            tokens_used: 0,
            journal: Vec::new(),
            mailbox: BTreeMap::new(),
            created_at: now,
            ended_at: None,
        };
        let slot = Slot {
            run,
            deadline: None,
            ready_since: now,
            children: Vec::new(),
            open_children: 0,
            abandoned: false,
        };
        self.slots.insert(id, Arc::new(slot));
        self.wake(id, now);
        id
    }

    /// Ready from `now` on, which is its place in the queue.
    pub fn wake(&mut self, id: RunId, now: Millis) {
        self.set_status(id, RunStatus::Ready, None);
        if let Some(slot) = self.slot(id) {
            slot.ready_since = now;
            let agent = slot.run.agent.clone();
            self.ready.entry(agent).or_default().insert((now, id));
        }
    }

    pub fn lease(&mut self, id: RunId, worker: WorkerId, until: Millis) {
        self.set_status(id, RunStatus::Leased { worker, until }, Some(until));
        self.leases.insert(worker, id);
    }

    /// Without `until` only an event ends the wait.
    pub fn wait(&mut self, id: RunId, until: Option<Millis>) {
        self.set_status(id, RunStatus::Waiting, until);
    }

    pub fn pause(&mut self, id: RunId) {
        self.set_status(id, RunStatus::Paused, None);
    }

    /// Takes the run out of the index of its old status; `wake` and `lease` put it into that of the new one.
    /// `deadline` is when the new status ends by itself.
    fn set_status(&mut self, id: RunId, status: RunStatus, deadline: Option<Millis>) {
        let Some(slot) = self.slots.get_mut(&id).map(Arc::make_mut) else {
            return;
        };
        match slot.run.status {
            RunStatus::Ready => {
                if let Some(queue) = self.ready.get_mut(&slot.run.agent) {
                    queue.remove(&(slot.ready_since, id));
                    if queue.is_empty() {
                        self.ready.remove(&slot.run.agent);
                    }
                }
            }
            RunStatus::Leased { worker, .. } => {
                self.leases.remove(&worker);
            }
            _ => {}
        }
        if let Some(at) = slot.deadline {
            self.timers.remove(&(at, id));
        }
        if let Some(at) = deadline {
            self.timers.insert((at, id));
        }
        slot.deadline = deadline;
        slot.run.status = status;
    }

    pub fn mark_abandoned(&mut self, id: RunId) {
        if let Some(slot) = self.slot(id) {
            slot.abandoned = true;
        }
    }

    pub fn take_abandoned(&mut self, id: RunId) -> bool {
        self.slot(id).is_some_and(|s| std::mem::take(&mut s.abandoned))
    }

    /// Closes a run for good. Returns its parent if this was the last child that one was waiting for.
    pub fn close(&mut self, id: RunId, status: RunStatus, now: Millis) -> Option<RunId> {
        self.set_status(id, status, None);
        let slot = self.slot(id)?;
        slot.run.ended_at = Some(now);
        let parent = slot.run.parent;
        for child in &self.slots[&id].children {
            if let Some(Run { ended_at: Some(at), .. }) = self.slots.get(child).map(|s| &s.run) {
                self.closed_children.insert((*at, *child));
            }
        }
        let Some(parent) = parent else {
            self.closed_roots.insert((now, id));
            return None;
        };
        match self.slot(parent).filter(|p| is_open(&p.run)) {
            Some(slot) => {
                slot.open_children -= 1;
                (slot.open_children == 0).then_some(parent)
            }
            None => {
                self.closed_children.insert((now, id));
                None
            }
        }
    }

    /// Bounds the memory: drops the oldest closed runs, and later their keys.
    pub fn forget(&mut self, now: Millis) {
        while self.closed_children.len() > RETAINED_RUNS {
            if let Some((_, id)) = self.closed_children.pop_first() {
                self.slots.remove(&id);
            }
        }
        while self.closed_roots.len() > RETAINED_RUNS {
            let Some((ended_at, id)) = self.closed_roots.pop_first() else {
                break;
            };
            if let Some(slot) = self.slots.remove(&id) {
                self.bare_keys.insert((ended_at, id), slot.run.key.clone());
            }
        }
        loop {
            let kept = self.bare_keys.len();
            let Some(oldest) = self.bare_keys.first_entry() else { break };
            let (ended_at, id) = *oldest.key();
            if now - ended_at <= KEY_MEMORY_MS || kept <= RETAINED_KEYS {
                break;
            }
            let key = oldest.remove();
            // Under the NoDedup mutant the key may name a later run by now.
            if self.by_key(&key) == Some(id) {
                self.by_key.remove(&key);
            }
        }
    }
}
