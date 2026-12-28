//! The disk of one node: what Raft was promised is durable, stays durable, or the node refuses to start.
//!
//! ```text
//! MEMBER                 who this directory belongs to; written once, when the node first starts
//! LOCK                   held until nobody in the process that has the directory open can write to it any more
//! <seq>.log              log segments, consecutive; only the newest is ever written to
//! <index>-<term>.snap    the engine after `index`; the log says which one counts
//! ```
//!
//! Two habits keep recovery decidable.
//!
//! *Every file except the newest segment appears whole or not at all*: written under a temporary name, fsynced,
//! renamed, directory fsynced. Damage in such a file is never the trace of a crash, so it is always an error.
//!
//! *One `save` is one frame and one fsync, and nothing is written after a frame until it is durable.* So a crash
//! can damage the last frame only, that frame was never acknowledged, and recovery may cut it. Any trace of a
//! later frame proves the damaged one had been acknowledged. Even the last frame is cut only if it looks
//! unfinished, meaning that part of it is past the end of the file or reads as a hole of zeros; a last frame that
//! is all there but fails its checksum has rotted, and that too is an error.
//!
//! A segment opens with a `Head`: the state it continues from. That is what allows older segments to be deleted,
//! and what reveals that one went missing.

use crate::crc::crc32c;
use crate::files::{self, SafeFile};
use kintsugi_core::raft::{Durable, Entry, HardState, Index, NodeId, Snapshot, Term, Writes};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::collections::VecDeque;
use std::fmt;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const FORMAT: u32 = 2;
const MEMBER: &str = "MEMBER";
const LOCK: &str = "LOCK";

#[derive(Clone, Debug)]
pub struct Options {
    pub cluster: u64,
    pub node: NodeId,
    /// Allows a directory without data to become a new voter. Give it on the first start only: a voter that lost
    /// its disk has forgotten its votes and its acknowledgements, and must not come back as if nothing happened.
    pub init: bool,
    /// Start a new segment once the newest is this long.
    pub segment_bytes: u64,
}

impl Options {
    pub fn new(cluster: u64, node: NodeId) -> Self {
        Options { cluster, node, init: false, segment_bytes: 16 << 20 }
    }
}

#[derive(Debug)]
pub enum Error {
    Io {
        path: PathBuf,
        source: io::Error,
    },
    /// Another process has the directory open.
    Locked(PathBuf),
    /// No data here, and `Options::init` was not given.
    NotInitialised(PathBuf),
    /// The directory belongs to another node or cluster.
    WrongMember {
        cluster: u64,
        node: NodeId,
    },
    /// Data that had been acknowledged is damaged or missing. Rebuild the node from its peers.
    Corrupt {
        path: PathBuf,
        offset: u64,
        why: &'static str,
    },
    /// The host asked for something that would break the log. Nothing was written.
    Misuse(&'static str),
    /// An earlier write failed, so what is on disk is unknown. Only opening again can tell.
    Broken,
}

pub type Result<T> = std::result::Result<T, Error>;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Error::Io { path, source } => write!(f, "{}: {source}", path.display()),
            Error::Locked(dir) => write!(f, "{}: in use by another process", dir.display()),
            Error::NotInitialised(dir) => write!(
                f,
                "{}: no data here. If this node has never run, start it once with the init flag. If it has, its \
                 disk was lost and it must not vote again under this id",
                dir.display()
            ),
            Error::WrongMember { cluster, node } => {
                write!(f, "the data directory belongs to node {node} of cluster {cluster}")
            }
            Error::Corrupt { path, offset, why } => {
                write!(f, "{} is corrupt at byte {offset}: {why}. Refusing to start", path.display())
            }
            Error::Misuse(why) => write!(f, "storage misuse: {why}"),
            Error::Broken => write!(f, "storage stopped after a failed write"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

trait At<T> {
    fn at(self, path: &Path) -> Result<T>;
}

impl<T> At<T> for io::Result<T> {
    fn at(self, path: &Path) -> Result<T> {
        self.map_err(|source| Error::Io { path: path.to_owned(), source })
    }
}

fn corrupt<T>(path: &Path, offset: usize, why: &'static str) -> Result<T> {
    Err(Error::Corrupt { path: path.to_owned(), offset: offset as u64, why })
}

// Frames: MARK, length, checksum of place and length, checksum of place and body, body. The body ends in MARK.

/// At both ends of a frame, so that no part of a frame in a sector of its own is all zeros.
const MARK: u8 = 0xA5;
const HEADER: usize = 13;
/// A snapshot goes to the disk in pieces of this size, or an fsync of the log would have to wait for all of it.
const PIECE: usize = 4 << 20;
/// The smallest unit a disk writes whole.
const SECTOR: usize = 512;

/// Where a frame belongs: segment and offset, or index and term of a snapshot. It is part of the checksums, so a
/// frame that turns up anywhere else is not taken for a valid one.
type Place = (u64, u64);

fn checksum(place: Place, bytes: &[u8]) -> u32 {
    let crc = crc32c(crc32c(0, &place.0.to_le_bytes()), &place.1.to_le_bytes());
    crc32c(crc, bytes)
}

/// `body` is the checksum of the body, which has `len` bytes.
fn header(place: Place, len: u64, body: u32) -> Result<[u8; HEADER]> {
    let len = u32::try_from(len).map_err(|_| Error::Misuse("record over 4 GiB"))?.to_le_bytes();
    let mut header = [MARK; HEADER];
    header[1..5].copy_from_slice(&len);
    header[5..9].copy_from_slice(&checksum(place, &len).to_le_bytes());
    header[9..13].copy_from_slice(&body.to_le_bytes());
    Ok(header)
}

fn encode(place: Place, value: &impl Serialize) -> Result<Vec<u8>> {
    let mut frame = postcard::to_extend(value, vec![0; HEADER]).map_err(|_| Error::Misuse("not serialisable"))?;
    frame.push(MARK);
    let header = header(place, (frame.len() - HEADER) as u64, checksum(place, &frame[HEADER..]))?;
    frame[..HEADER].copy_from_slice(&header);
    Ok(frame)
}

/// The length of the whole frame that starts here, if its header is intact.
fn frame_len(place: Place, bytes: &[u8]) -> Option<usize> {
    let header = bytes.get(..HEADER)?;
    let len = &header[1..5];
    (header[0] == MARK && header[5..9] == checksum(place, len).to_le_bytes())
        .then(|| HEADER + u32::from_le_bytes(len.try_into().unwrap()) as usize)
}

/// The value of the frame that starts here and the frame's length, if it is intact.
fn decode<T: DeserializeOwned>(place: Place, bytes: &[u8]) -> Option<(T, usize)> {
    let len = frame_len(place, bytes)?;
    let body = bytes.get(HEADER..len)?;
    if bytes[9..13] != checksum(place, body).to_le_bytes() {
        return None;
    }
    match postcard::take_from_bytes(body) {
        Ok((value, [MARK])) => Some((value, len)),
        _ => None,
    }
}

/// Whether the bad frame at `at` in the newest segment is a write that a crash interrupted.
fn is_torn(segment: u64, data: &[u8], at: usize) -> bool {
    let started_later = |p: usize| frame_len((segment, p as u64), &data[p..]).is_some();
    if (at + 1..data.len()).any(started_later) {
        return false;
    }
    let end = match frame_len((segment, at as u64), &data[at..]) {
        Some(len) => at + len,
        None if data.len() - at < HEADER => return true,
        None => data.len(),
    };
    if end != data.len() {
        return end > data.len();
    }
    let mut from = at;
    while from < end {
        let to = end.min((from / SECTOR + 1) * SECTOR);
        if data[from..to].iter().all(|&b| b == 0) {
            return true;
        }
        from = to;
    }
    false
}

/// A position in the log. Index 0 is "nothing yet".
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Mark {
    index: Index,
    term: Term,
}

/// First frame of every segment: the state at the moment it was opened.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
struct Head {
    hard_state: HardState,
    snapshot: Mark,
    /// End of the log. Equal to `snapshot` when nothing of the older segments counts any more.
    last: Mark,
}

/// Writes a snapshot next to the log, which may go on meanwhile: this can be sent to another thread.
pub struct Folder {
    dir: PathBuf,
    /// The [`Storage`] may be gone before the snapshot is written, and nobody else may write here until then.
    _lock: Arc<Lock>,
    /// What the snapshot will make superfluous, see [`Storage::log_bytes`].
    log_bytes: u64,
}

/// A snapshot that is on disk and does not count yet.
pub struct Folded {
    at: Mark,
    bytes: u64,
    log_bytes: u64,
}

impl Folder {
    pub fn write(self, snap: &Snapshot) -> Result<Folded> {
        // Not the name for one that comes from the leader, which may come at the same time. The lock keeps others out.
        let (at, bytes) = files::promise(|| write_snapshot(&self.dir, "folding.tmp", snap))?;
        Ok(Folded { at, bytes, log_bytes: self.log_bytes })
    }
}

/// The body of a frame on its way to the disk, without a copy of all of it in memory.
struct Body {
    file: SafeFile,
    crc: u32,
    len: u64,
    /// The serialiser says that something went wrong, but not what.
    trouble: Option<io::Error>,
}

impl Write for Body {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if let Err(e) = self.file.write_all(bytes).and_then(|()| self.file.sync_data()) {
            let kind = e.kind();
            self.trouble = Some(e);
            return Err(kind.into());
        }
        self.crc = crc32c(self.crc, bytes);
        self.len += bytes.len() as u64;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Puts a snapshot in the directory, whole or not at all. Returns its place and the length of the file.
fn write_snapshot(dir: &Path, tmp: &str, snap: &Snapshot) -> Result<(Mark, u64)> {
    let at = Mark { index: snap.last_index, term: snap.last_term };
    let (place, tmp, path) = ((at.index, at.term), dir.join(tmp), dir.join(snapshot_name(at)));
    let mut file = SafeFile::create(&tmp).at(&tmp)?;
    file.write_all(&[0; HEADER]).at(&tmp)?;
    let body = Body { file, crc: checksum(place, &[]), len: 0, trouble: None };
    let mut body = BufWriter::with_capacity(PIECE, body);
    if postcard::to_io(snap, &mut body).is_err() {
        return match body.get_mut().trouble.take() {
            Some(e) => Err(e).at(&tmp),
            None => Err(Error::Misuse("not serialisable")),
        };
    }
    body.write_all(&[MARK]).at(&tmp)?;
    let Body { mut file, crc, len, .. } = body.into_inner().map_err(|e| e.into_error()).at(&tmp)?;
    file.rewind().at(&tmp)?;
    file.write_all(&header(place, len, crc)?).at(&tmp)?;
    file.sync_all().at(&tmp)?;
    file.rename(&path).at(&path)?;
    sync_dir(dir)?;
    Ok((at, HEADER as u64 + len))
}

/// Every other frame: what one `save` was asked for.
type Record = (Option<HardState>, Vec<Entry>);

#[derive(Serialize, Deserialize, PartialEq)]
struct Member {
    format: u32,
    cluster: u64,
    node: NodeId,
}

fn segment_name(seq: u64) -> String {
    format!("{seq:020}.log")
}

fn snapshot_name(at: Mark) -> String {
    format!("{:020}-{:020}.snap", at.index, at.term)
}

/// Creates or replaces a file so that a crash leaves the old state or the new one. Returns it open for appending.
fn publish(dir: &Path, name: &str, bytes: &[u8]) -> Result<SafeFile> {
    let (path, tmp) = (dir.join(name), dir.join(format!("{name}.tmp")));
    let mut file = SafeFile::create(&tmp).at(&tmp)?;
    file.write_all(bytes).at(&tmp)?;
    file.sync_all().at(&tmp)?;
    file.rename(&path).at(&path)?;
    sync_dir(dir)?;
    Ok(file)
}

fn sync_dir(dir: &Path) -> Result<()> {
    files::sync_dir(dir).at(dir)
}

struct Lock(File);

impl Lock {
    fn take(dir: &Path) -> Result<Lock> {
        let path = dir.join(LOCK);
        let file = OpenOptions::new().create(true).append(true).open(&path).at(&path)?;
        match file.try_lock() {
            Ok(()) => Ok(Lock(file)),
            Err(TryLockError::WouldBlock) => Err(Error::Locked(dir.to_owned())),
            Err(TryLockError::Error(e)) => Err(e).at(&path),
        }
    }
}

impl Drop for Lock {
    /// Closing is not enough: a child process being started at this moment has a copy of the descriptor.
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

struct Segment {
    seq: u64,
    /// Highest index of any entry in it, overwritten ones included.
    max: Index,
}

/// The write side. Any error other than `Misuse` is final: after a failed fsync the kernel may have dropped the
/// data and still report success next time, so the node must stop and recover from what is really there.
pub struct Storage {
    dir: PathBuf,
    segment_bytes: u64,
    /// Oldest first, never empty; the last one is `file`.
    segments: VecDeque<Segment>,
    file: SafeFile,
    len: u64,
    /// Bytes of records since the newest snapshot.
    fresh: u64,
    snapshot_bytes: u64,
    head: Head,
    torn: u64,
    broken: bool,
    lock: Arc<Lock>,
}

impl Storage {
    /// Opens the directory and reads back everything that was saved, or says why that is impossible.
    pub fn open(dir: impl AsRef<Path>, opts: Options) -> Result<(Storage, Durable)> {
        let dir = dir.as_ref();
        files::promise(|| {
            if opts.init {
                files::make_dir(dir, 0o777).at(dir)?;
            }
            if !dir.is_dir() {
                return Err(Error::NotInitialised(dir.to_owned()));
            }
            let lock = Lock::take(dir)?;
            identify(dir, &opts)?;
            recover(dir.to_owned(), opts.segment_bytes, Arc::new(lock))
        })
    }

    /// When this returns, the writes are durable, and the host may say so to `Ready::written`.
    pub fn save(&mut self, writes: &Writes) -> Result<()> {
        self.check(writes)?;
        self.guarded(|s| s.write(writes))
    }

    /// Replaces the log up to `snap.last_index` with the snapshot and deletes the files that no longer count.
    pub fn compact(&mut self, snap: &Snapshot) -> Result<()> {
        if snap.last_index > self.head.last.index {
            return Err(Error::Misuse("snapshot is ahead of the log"));
        }
        if snap.last_index <= self.head.snapshot.index {
            return Ok(());
        }
        let folded = self.guarded(|s| s.folder().write(snap))?;
        self.fold(folded)
    }

    /// The slow half of `compact`, for as soon as there is a snapshot of what the log says now.
    pub fn folder(&self) -> Folder {
        Folder { dir: self.dir.clone(), _lock: self.lock.clone(), log_bytes: self.fresh }
    }

    /// The other half. Does nothing if a newer snapshot has come from the leader meanwhile.
    pub fn fold(&mut self, Folded { at, bytes, log_bytes }: Folded) -> Result<()> {
        if at.index > self.head.last.index {
            return Err(Error::Misuse("snapshot is ahead of the log"));
        }
        self.guarded(|s| {
            if at.index > s.head.snapshot.index {
                s.head.snapshot = at;
                (s.fresh, s.snapshot_bytes) = (s.fresh.saturating_sub(log_bytes), bytes);
                s.open_segment()?;
            }
            s.delete_obsolete()
        })
    }

    /// Bytes of an unfinished, never acknowledged write that `open` cut off.
    pub fn torn_bytes(&self) -> u64 {
        self.torn
    }

    /// Bytes that entries took in the log since the newest snapshot.
    pub fn log_bytes(&self) -> u64 {
        self.fresh
    }

    pub fn snapshot_bytes(&self) -> u64 {
        self.snapshot_bytes
    }

    fn guarded<T>(&mut self, work: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        if self.broken {
            return Err(Error::Broken);
        }
        self.broken = true;
        let done = files::promise(|| work(self))?;
        self.broken = false;
        Ok(done)
    }

    fn check(&self, writes: &Writes) -> Result<()> {
        let old = self.head.hard_state;
        if let Some(new) = writes.hard_state {
            let revoted = new.term == old.term && old.voted_for.is_some() && new.voted_for != old.voted_for;
            if new.term < old.term || revoted {
                return Err(Error::Misuse("hard state takes back a term or a vote"));
            }
        }
        let (mut start, mut last) = (self.head.snapshot.index, self.head.last.index);
        if let Some(snap) = &writes.snapshot {
            if snap.last_index < start || snap.last_index == 0 {
                return Err(Error::Misuse("snapshot is older than the one in place"));
            }
            (start, last) = (snap.last_index, snap.last_index);
        }
        if let Some(first) = writes.entries.first() {
            if first.index <= start || first.index > last + 1 {
                return Err(Error::Misuse("entries do not connect to the log"));
            }
            if writes.entries.windows(2).any(|w| w[1].index != w[0].index + 1) {
                return Err(Error::Misuse("entries are not consecutive"));
            }
        }
        Ok(())
    }

    fn write(&mut self, writes: &Writes) -> Result<()> {
        let mut hard_state = writes.hard_state.filter(|new| *new != self.head.hard_state);
        self.head.hard_state = hard_state.unwrap_or(self.head.hard_state);
        if let Some(snap) = &writes.snapshot {
            self.write_snapshot(snap)?;
            self.head.last = self.head.snapshot;
        }
        if writes.snapshot.is_some() || self.len >= self.segment_bytes {
            self.open_segment()?;
            hard_state = None; // the new head has it
        }
        if hard_state.is_some() || !writes.entries.is_empty() {
            let place = (self.segments.back().unwrap().seq, self.len);
            let frame = encode(place, &(hard_state, &writes.entries))?;
            let path = self.dir.join(segment_name(place.0));
            self.file.write_all(&frame).at(&path)?;
            // fdatasync: skips the timestamps but not the new length.
            self.file.sync_data().at(&path)?;
            self.len += frame.len() as u64;
            self.fresh += frame.len() as u64;
        }
        if let Some(e) = writes.entries.last() {
            self.head.last = Mark { index: e.index, term: e.term };
            let segment = self.segments.back_mut().unwrap();
            segment.max = segment.max.max(e.index);
        }
        match writes.snapshot {
            Some(_) => self.delete_obsolete(),
            None => Ok(()),
        }
    }

    /// The snapshot counts only once a segment head names it.
    fn write_snapshot(&mut self, snap: &Snapshot) -> Result<()> {
        (self.head.snapshot, self.snapshot_bytes) = write_snapshot(&self.dir, "snap.tmp", snap)?;
        self.fresh = 0;
        Ok(())
    }

    fn open_segment(&mut self) -> Result<()> {
        let seq = self.segments.back().unwrap().seq + 1;
        let frame = encode((seq, 0), &self.head)?;
        self.file = publish(&self.dir, &segment_name(seq), &frame)?;
        self.len = frame.len() as u64;
        self.segments.push_back(Segment { seq, max: 0 });
        Ok(())
    }

    fn delete_obsolete(&mut self) -> Result<()> {
        let Head { snapshot, last, .. } = self.head;
        while self.segments.len() > 1 && (last == snapshot || self.segments[0].max <= snapshot.index) {
            let path = self.dir.join(segment_name(self.segments[0].seq));
            files::remove(&path).at(&path)?;
            self.segments.pop_front();
        }
        let keep = snapshot_name(snapshot);
        for name in list(&self.dir)?.iter().filter(|n| n.ends_with(".snap") && **n != keep) {
            let path = self.dir.join(name);
            files::remove(&path).at(&path)?;
        }
        Ok(())
    }
}

fn list(dir: &Path) -> Result<Vec<String>> {
    let names: io::Result<Vec<_>> = fs::read_dir(dir).at(dir)?.map(|e| Ok(e?.file_name())).collect();
    Ok(names.at(dir)?.into_iter().filter_map(|n| n.into_string().ok()).collect())
}

/// Checks that the directory is ours, or makes it ours if it is new and that is allowed.
fn identify(dir: &Path, opts: &Options) -> Result<()> {
    let ours = Member { format: FORMAT, cluster: opts.cluster, node: opts.node };
    let path = dir.join(MEMBER);
    match fs::read(&path) {
        Ok(bytes) => match serde_json::from_slice::<Member>(&bytes) {
            Ok(found) if found == ours => return Ok(()),
            Ok(found) if found.format == FORMAT => {
                return Err(Error::WrongMember { cluster: found.cluster, node: found.node })
            }
            _ => return corrupt(&path, 0, "unreadable, or of an unknown format"),
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).at(&path),
    }
    // A first start interrupted before MEMBER appeared leaves at most the empty first segment.
    let first = encode((1, 0), &Head::default())?;
    for name in list(dir)?.iter().filter(|n| n.ends_with(".log") || n.ends_with(".snap")) {
        let file = dir.join(name);
        if *name != segment_name(1) || fs::read(&file).at(&file)? != first {
            return corrupt(&path, 0, "missing, although there is data");
        }
    }
    if !opts.init {
        return Err(Error::NotInitialised(dir.to_owned()));
    }
    // From here on the folder may hold what was acknowledged, and it is worth nothing if nobody can find it.
    files::sync_way_to(dir).at(dir)?;
    publish(dir, &segment_name(1), &first)?;
    publish(dir, MEMBER, &serde_json::to_vec(&ours).expect("plain struct"))?;
    Ok(())
}

fn recover(dir: PathBuf, segment_bytes: u64, lock: Arc<Lock>) -> Result<(Storage, Durable)> {
    let names = list(&dir)?;
    let mut seqs: Vec<u64> = names.iter().filter_map(|n| n.strip_suffix(".log")?.parse().ok()).collect();
    seqs.sort_unstable();
    let Some(&newest) = seqs.last() else {
        return corrupt(&dir, 0, "the log is gone");
    };
    // Deletions of old segments may reach the disk in any order, so a gap is normal and what is before it is
    // left over. Had the gap swallowed anything that still counts, `start` below would say so.
    let gap = seqs.windows(2).rposition(|w| w[1] != w[0] + 1).map_or(0, |i| i + 1);
    let leftover = seqs.drain(..gap).map(segment_name).collect::<Vec<_>>();

    let mut segments = VecDeque::new();
    let mut head = Head::default();
    let mut entries: Vec<Entry> = Vec::new();
    let (mut len, mut torn, mut fresh, mut snapshot_bytes) = (0, 0, 0, 0);
    for seq in seqs {
        let path = dir.join(segment_name(seq));
        let data = fs::read(&path).at(&path)?;
        let Some((next, mut at)) = decode::<Head>((seq, 0), &data) else {
            return corrupt(&path, 0, "damaged segment head");
        };
        if segments.is_empty() || next.last == next.snapshot {
            entries.clear();
        } else if next.last != head.last {
            return corrupt(&path, 0, "the segment before it lost its end");
        }
        head = next;
        let mut max = 0;
        while at < data.len() {
            let Some(((hard_state, batch), n)) = decode::<Record>((seq, at as u64), &data[at..]) else {
                if seq == newest && is_torn(seq, &data, at) {
                    break;
                }
                return corrupt(&path, at, "damaged record that had been acknowledged");
            };
            head.hard_state = hard_state.unwrap_or(head.hard_state);
            if let (Some(first), Some(last)) = (batch.first(), batch.last()) {
                head.last = Mark { index: last.index, term: last.term };
                max = max.max(last.index);
                entries.truncate(entries.partition_point(|e| e.index < first.index));
                entries.extend(batch);
            }
            at += n;
        }
        segments.push_back(Segment { seq, max });
        (len, torn) = (at as u64, (data.len() - at) as u64);
        fresh += len;
    }

    let start = entries.first().map_or(head.last.index, |e| e.index - 1);
    if !(start..=head.last.index).contains(&head.snapshot.index) {
        return corrupt(&dir, 0, "log segments are missing");
    }
    entries.drain(..entries.partition_point(|e| e.index <= head.snapshot.index));
    let snapshot = match head.snapshot {
        Mark { index: 0, .. } => None,
        mark => {
            let path = dir.join(snapshot_name(mark));
            match decode::<Snapshot>((mark.index, mark.term), &fs::read(&path).at(&path)?) {
                Some((snap, bytes)) => {
                    snapshot_bytes = bytes as u64;
                    Some(snap)
                }
                None => return corrupt(&path, 0, "damaged snapshot"),
            }
        }
    };

    // After a mere process crash the last write may have been read back from memory. It is about to be acted
    // upon, so make it durable first.
    let path = dir.join(segment_name(newest));
    let mut file = SafeFile::open(OpenOptions::new().append(true), &path).at(&path)?;
    file.set_len(len).and_then(|()| file.sync_all()).at(&path)?;
    sync_dir(&dir)?;
    for name in names.into_iter().filter(|n| n.ends_with(".tmp")).chain(leftover) {
        let path = dir.join(name);
        files::remove(&path).at(&path)?;
    }

    let durable = Durable { hard_state: head.hard_state, snapshot, entries };
    let broken = false;
    let mut storage =
        Storage { dir, segment_bytes, segments, file, len, fresh, snapshot_bytes, head, torn, broken, lock };
    storage.guarded(Storage::delete_obsolete)?;
    Ok((storage, durable))
}
