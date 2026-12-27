//! The log: a snapshot, then the entries after it. A leader may keep a tail of entries from before its
//! snapshot, for a follower that is still catching up. The tail is only in memory.
use super::{Entry, Index, Snapshot, Term};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct Log {
    snapshot: Option<Snapshot>,
    /// Index and term of the entry before the first one held here. Never above `base`.
    start: (Index, Term),
    /// `entries[k].index == start.0 + 1 + k`, always.
    entries: Vec<Entry>,
}

impl Log {
    pub fn new(snapshot: Option<Snapshot>, mut entries: Vec<Entry>) -> Log {
        let start = snapshot.as_ref().map_or((0, 0), |s| (s.last_index, s.last_term));
        entries.retain(|e| e.index > start.0);
        let contiguous = entries.iter().zip(start.0 + 1..).take_while(|(e, i)| e.index == *i).count();
        entries.truncate(contiguous);
        Log { snapshot, start, entries }
    }

    pub fn snapshot(&self) -> Option<&Snapshot> {
        self.snapshot.as_ref()
    }
    /// Everything after the snapshot.
    pub fn entries(&self) -> &[Entry] {
        self.slice(self.base() + 1, self.last_index())
    }
    /// The first index whose term is known.
    pub fn start(&self) -> Index {
        self.start.0
    }
    /// Index of the last entry the snapshot covers.
    pub fn base(&self) -> Index {
        self.snapshot.as_ref().map_or(0, |s| s.last_index)
    }
    pub fn last_index(&self) -> Index {
        self.start.0 + self.entries.len() as u64
    }
    pub fn last_term(&self) -> Term {
        self.term_at(self.last_index()).unwrap_or(0)
    }
    /// `None` for what is compacted away or not there yet.
    pub fn term_at(&self, index: Index) -> Option<Term> {
        let offset = index.checked_sub(self.start.0)?;
        if offset == 0 {
            return Some(self.start.1);
        }
        let k = usize::try_from(offset - 1).ok()?;
        self.entries.get(k).map(|e| e.term)
    }
    /// The last index whose term is not above `term`. Terms never fall along a log.
    pub fn last_index_up_to(&self, term: Term) -> Index {
        self.start.0 + self.entries.partition_point(|e| e.term <= term) as u64
    }
    /// Entries `from..=to`, or as much of that as there is.
    pub fn slice(&self, from: Index, to: Index) -> &[Entry] {
        let (start, len) = (self.start.0, self.entries.len() as u64);
        let hi = to.saturating_sub(start).min(len);
        let lo = from.saturating_sub(start + 1).min(hi);
        &self.entries[lo as usize..hi as usize]
    }

    /// Where a leader should try next after its `(prev_index, prev_term)` did not match here.
    ///
    /// Below `prev_index` the leader has nothing newer than `prev_term`, so all our newer entries can be
    /// skipped at once. Otherwise the whole conflicting term is skipped: one round trip per term, not per
    /// entry.
    pub fn conflict_hint(&self, prev_index: Index, prev_term: Term) -> Index {
        let Some(ours) = self.term_at(prev_index) else {
            return self.last_index() + 1;
        };
        let candidates = self.slice(self.base() + 1, prev_index).iter().rev();
        let agreed = candidates.skip_while(|e| e.term == ours || e.term > prev_term).map(|e| e.index).next();
        agreed.unwrap_or(self.base()) + 1
    }

    pub fn push(&mut self, entry: Entry) {
        self.entries.push(entry);
    }
    pub fn extend(&mut self, entries: impl IntoIterator<Item = Entry>) {
        self.entries.extend(entries);
    }
    /// Drops everything after `last`, but nothing the snapshot covers.
    pub fn truncate(&mut self, last: Index) {
        let keep = (last.max(self.base()) - self.start.0).min(self.entries.len() as u64);
        self.entries.truncate(keep as usize);
    }
    /// Moves the base up to `snapshot`, which must describe a prefix of this log. Of what it covers, the
    /// entries after `keep` stay, as far as they are still here.
    pub fn compact(&mut self, snapshot: Snapshot, keep: Index) {
        let start = keep.max(self.start.0).min(snapshot.last_index);
        if let Some(term) = self.term_at(start) {
            self.entries.drain(..(start - self.start.0) as usize);
            self.start = (start, term);
            self.snapshot = Some(snapshot);
        }
    }
    /// Forgets everything and starts over from `snapshot`.
    pub fn restore(&mut self, snapshot: Snapshot) {
        self.entries.clear();
        self.start = (snapshot.last_index, snapshot.last_term);
        self.snapshot = Some(snapshot);
    }
}
