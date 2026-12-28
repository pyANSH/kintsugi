//! One node's disk: an append-only log of records behind a write cache.
//!
//! Only `sync` puts records on the platter for sure. Power loss drops the cache, or leaves the first few cached
//! records behind with the next one half written, which recovery has to notice by its checksum. Or all of them
//! made it, and only the news of that did not.
use kintsugi_core::raft::{Durable, Entry, HardState, Index, Snapshot, Term, Writes};
use kintsugi_core::rng::Rng;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::ops::Deref;
use std::sync::Arc;

/// Immutable data shared between forks of a universe, so cloning a disk copies pointers, not logs.
#[derive(Clone, Debug, PartialEq)]
struct Shared<T>(Arc<T>);

impl<T> Shared<T> {
    fn new(value: T) -> Self {
        Shared(Arc::new(value))
    }
}

impl<T> Deref for Shared<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T: Serialize> Serialize for Shared<T> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        T::serialize(self, s)
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Shared<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        T::deserialize(d).map(Shared::new)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
enum Record {
    /// Received from the leader: replaces the snapshot and the whole log.
    Install(Shared<Snapshot>),
    /// Taken by this node itself: the log after it stays.
    Compact(Shared<Snapshot>),
    /// Supersedes everything stored from its index on.
    Entry(Shared<Entry>),
    HardState(HardState),
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Platter {
    hard_state: HardState,
    snapshot: Option<Shared<Snapshot>>,
    /// Contiguous, starting right after the snapshot.
    entries: Vec<Shared<Entry>>,
    /// What a torn write left behind the last good record.
    tail: Vec<u8>,
}

impl Platter {
    /// Index of the last entry covered by the snapshot.
    fn base(&self) -> Index {
        self.snapshot.as_ref().map_or(0, |s| s.last_index)
    }

    fn last_index(&self) -> Index {
        self.base() + self.entries.len() as Index
    }

    fn apply(&mut self, record: Record) {
        match record {
            Record::HardState(hs) => self.hard_state = hs,
            Record::Install(snapshot) => {
                self.entries.clear();
                self.snapshot = Some(snapshot);
            }
            Record::Compact(snapshot) => {
                let covered = snapshot.last_index.saturating_sub(self.base()) as usize;
                debug_assert!(covered <= self.entries.len(), "compacted beyond the end of the log");
                self.entries.drain(..covered.min(self.entries.len()));
                self.snapshot = Some(snapshot);
            }
            Record::Entry(entry) => {
                debug_assert!(
                    (self.base() + 1..=self.last_index() + 1).contains(&entry.index),
                    "entry {} does not follow a log that ends at {}",
                    entry.index,
                    self.last_index()
                );
                self.entries.truncate((entry.index - self.base() - 1) as usize);
                self.entries.push(entry);
            }
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Disk {
    platter: Platter,
    cache: Vec<Record>,
    /// Records written since the disk was new.
    written: u64,
}

impl Disk {
    /// Buffers the snapshot, the entries and the hard state, in that order.
    pub fn write(&mut self, writes: &Writes) {
        if let Some(snapshot) = &writes.snapshot {
            self.push(Record::Install(Shared::new(snapshot.clone())));
        }
        for entry in &writes.entries {
            self.push(Record::Entry(Shared::new(entry.clone())));
        }
        if let Some(hs) = writes.hard_state {
            self.push(Record::HardState(hs));
        }
    }

    /// Buffers a snapshot this node took itself. Once durable, the log up to `last_index` is dropped.
    pub fn compact(&mut self, snapshot: Snapshot) {
        self.push(Record::Compact(Shared::new(snapshot)));
    }

    fn push(&mut self, record: Record) {
        self.cache.push(record);
        self.written += 1;
    }

    /// Everything written so far is on the platter.
    pub fn sync(&mut self) {
        self.sync_to(self.written);
    }

    /// Everything written before `mark` was taken is on the platter. An fsync promises nothing about
    /// writes that came after it started: take the mark at the start, call this when it completes.
    pub fn sync_to(&mut self, mark: u64) {
        let newer = self.written.saturating_sub(mark) as usize;
        let covered = self.cache.len().saturating_sub(newer);
        for record in self.cache.drain(..covered) {
            self.platter.apply(record);
        }
    }

    pub fn mark(&self) -> u64 {
        self.written
    }

    pub fn is_synced(&self) -> bool {
        self.cache.is_empty()
    }

    /// Power loss. With `torn`, some of the unsynced records made it, in order, and the next one, if any, is damaged.
    pub fn crash(&mut self, torn: bool, rng: &mut Rng) {
        let cache = std::mem::take(&mut self.cache);
        if !torn || cache.is_empty() {
            return;
        }
        let intact = rng.range(0, cache.len() as u64 + 1) as usize;
        for (i, record) in cache.into_iter().enumerate().take(intact + 1) {
            if i < intact {
                self.platter.apply(record);
            } else {
                self.platter.tail = damage(&record, rng);
            }
        }
    }

    /// Reads the disk as a starting node does: checks what follows the last good record and cuts it off.
    pub fn recover(&mut self) -> Durable {
        debug_assert!(self.cache.is_empty(), "recovering a disk that is still in use");
        if let Some(record) = unframe(&self.platter.tail) {
            self.platter.apply(record);
        }
        self.platter.tail.clear();
        Durable {
            hard_state: self.platter.hard_state,
            snapshot: self.platter.snapshot.as_deref().cloned(),
            entries: self.platter.entries.iter().map(|e| Entry::clone(e)).collect(),
        }
    }

    /// A damaged record is waiting for `recover` to cut it.
    pub fn has_torn_tail(&self) -> bool {
        !self.platter.tail.is_empty()
    }

    /// Highest index that would survive a power cut now.
    pub fn durable_index(&self) -> Index {
        self.platter.last_index()
    }

    /// The term of entry `index`, if that entry is on the platter or the last one in the snapshot there.
    pub fn term_at(&self, index: Index) -> Option<Term> {
        match index.checked_sub(self.platter.base())? {
            0 => Some(self.platter.snapshot.as_ref().map_or(0, |s| s.last_term)),
            nth => self.platter.entries.get(nth as usize - 1).map(|e| e.term),
        }
    }

    /// Would entry `index` of `term` survive a power cut now? Inside a snapshot its term is no longer known.
    pub fn holds(&self, index: Index, term: Term) -> bool {
        let base = self.platter.base();
        index <= base || self.platter.entries.get((index - base - 1) as usize).is_some_and(|e| e.term == term)
    }
}

const HEADER: usize = 8;

/// On-disk form of a record: length and CRC-32C, then the body.
fn frame(record: &Record) -> Vec<u8> {
    let body = serde_json::to_vec(record).expect("log records are plain data");
    let mut out = Vec::with_capacity(HEADER + body.len());
    out.extend((body.len() as u32).to_le_bytes());
    out.extend(crc32c(&body).to_le_bytes());
    out.extend(body);
    out
}

fn unframe(bytes: &[u8]) -> Option<Record> {
    let (len, rest) = bytes.split_first_chunk::<4>()?;
    let (crc, body) = rest.split_first_chunk::<4>()?;
    let body = body.get(..u32::from_le_bytes(*len) as usize)?;
    (crc32c(body) == u32::from_le_bytes(*crc)).then(|| serde_json::from_slice(body).ok())?
}

fn damage(record: &Record, rng: &mut Rng) -> Vec<u8> {
    if matches!(record, Record::Install(_) | Record::Compact(_)) {
        // Snapshots go to a temporary file that is renamed when complete, so half of one is never seen.
        return Vec::new();
    }
    let mut bytes = frame(record);
    let len = bytes.len() as u64;
    if rng.chance(500_000) {
        bytes.truncate(rng.range(1, len) as usize);
    } else {
        // The file grew but this part of the data never arrived. The body is text, so zeros always differ.
        let from = rng.range(HEADER as u64, len);
        let to = rng.range(from + 1, len + 1);
        bytes[from as usize..to as usize].fill(0);
    }
    bytes
}

/// CRC-32C (Castagnoli), bit by bit: it only runs on the one record a crash has torn.
fn crc32c(bytes: &[u8]) -> u32 {
    !bytes
        .iter()
        .fold(!0, |crc, &b| (0..8).fold(crc ^ b as u32, |c, _| (c >> 1) ^ (0x82F6_3B78 & (c & 1).wrapping_neg())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use kintsugi_core::engine::{Command, Engine, Envelope};
    use kintsugi_core::raft::Payload;

    fn entry(term: Term, index: Index) -> Entry {
        let cmd = Command::Cancel { run: index, reason: format!("t{term}") };
        Entry { term, index, payload: Payload::Cmd(Envelope { client: 1, seq: index, now: 0, cmd }) }
    }

    fn append(term: Term, indexes: std::ops::RangeInclusive<Index>) -> Writes {
        Writes { entries: indexes.map(|i| entry(term, i)).collect(), ..Writes::default() }
    }

    fn vote(term: Term) -> Writes {
        Writes { hard_state: Some(HardState { term, voted_for: Some(1) }), ..Writes::default() }
    }

    fn snapshot(last_index: Index) -> Snapshot {
        Snapshot { last_index, last_term: 1, engine: Engine::default() }
    }

    fn terms(d: &Durable) -> Vec<(Index, Term)> {
        d.entries.iter().map(|e| (e.index, e.term)).collect()
    }

    #[test]
    fn crc_matches_the_published_check_value() {
        assert_eq!(crc32c(b"123456789"), 0xE306_9283);
    }

    #[test]
    fn only_synced_writes_survive() {
        let mut disk = Disk::default();
        disk.write(&append(1, 1..=2));
        disk.write(&vote(1));
        disk.sync();
        disk.write(&append(1, 3..=4));
        disk.write(&vote(2));
        assert_eq!(disk.durable_index(), 2);
        disk.crash(false, &mut Rng::new(1));
        let d = disk.recover();
        assert_eq!(terms(&d), [(1, 1), (2, 1)]);
        assert_eq!(d.hard_state.term, 1);
    }

    #[test]
    fn an_fsync_does_not_cover_later_writes() {
        let mut disk = Disk::default();
        disk.write(&append(1, 1..=2));
        let mark = disk.mark();
        disk.write(&append(1, 3..=3));
        disk.sync_to(mark);
        assert_eq!(disk.durable_index(), 2);
        assert!(!disk.is_synced());
        disk.sync_to(mark);
        assert_eq!(disk.durable_index(), 2);
        disk.sync();
        assert_eq!(disk.durable_index(), 3);
    }

    #[test]
    fn entries_overwrite_from_their_first_index() {
        let mut disk = Disk::default();
        disk.write(&append(1, 1..=5));
        disk.write(&append(2, 3..=3));
        disk.sync();
        assert_eq!(terms(&disk.recover()), [(1, 1), (2, 1), (3, 2)]);
        assert!(disk.holds(3, 2) && !disk.holds(3, 1) && !disk.holds(4, 1));
    }

    #[test]
    fn snapshots_replace_or_shorten_the_log() {
        let mut disk = Disk::default();
        disk.write(&append(1, 1..=5));
        disk.compact(snapshot(3));
        disk.sync();
        let d = disk.recover();
        assert_eq!(d.snapshot.as_ref().unwrap().last_index, 3);
        assert_eq!(terms(&d), [(4, 1), (5, 1)]);
        assert!(disk.holds(2, 1));

        disk.write(&Writes { snapshot: Some(snapshot(9)), ..append(2, 10..=10) });
        disk.sync();
        assert_eq!(terms(&disk.recover()), [(10, 2)]);
        assert_eq!(disk.durable_index(), 10);
    }

    #[test]
    fn a_torn_write_leaves_a_clean_prefix() {
        let mut kept = [0; 6];
        for seed in 0..600 {
            let mut disk = Disk::default();
            disk.write(&append(1, 1..=4));
            disk.write(&vote(1));
            disk.sync();
            disk.write(&Writes { hard_state: vote(2).hard_state, ..append(2, 3..=6) });
            disk.crash(true, &mut Rng::new(seed));
            let torn = disk.has_torn_tail();

            let d = disk.recover();
            let new = d.entries.iter().filter(|e| e.term == 2).count();
            kept[new + usize::from(!torn)] += 1;
            let old = if new == 0 { 4 } else { 2 };
            let want: Vec<_> = (1..=old).map(|i| (i, 1)).chain((3..3 + new as u64).map(|i| (i, 2))).collect();
            assert_eq!(terms(&d), want);
            assert_eq!(d.hard_state.term, if torn { 1 } else { 2 }, "the hard state was last in line");
            assert!(!disk.has_torn_tail());
            assert_eq!(disk.recover(), d);
        }
        assert!(kept.iter().all(|&n| n > 0), "every cut point is reached: {kept:?}");
    }

    #[test]
    fn every_damaged_frame_is_detected_and_a_whole_one_is_not() {
        let record = Record::Entry(Shared::new(entry(3, 7)));
        assert_eq!(unframe(&frame(&record)), Some(record.clone()));
        let mut rng = Rng::new(5);
        for _ in 0..2_000 {
            assert_eq!(unframe(&damage(&record, &mut rng)), None);
        }
    }

    #[test]
    fn clones_share_entries_and_serialise() {
        fn send<T: Send + Sync>(_: &T) {}
        let mut disk = Disk::default();
        disk.write(&append(1, 1..=3));
        disk.compact(snapshot(1));
        disk.sync();
        disk.write(&vote(4));
        send(&disk);
        let copy = disk.clone();
        assert!(Arc::ptr_eq(&copy.platter.entries[0].0, &disk.platter.entries[0].0));
        let json = serde_json::to_string(&disk).unwrap();
        assert_eq!(serde_json::from_str::<Disk>(&json).unwrap(), disk);
    }
}
