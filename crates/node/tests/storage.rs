//! What the disk may do to a node, and what the node must make of it.
use kintsugi_core::engine::{Command, Engine, Envelope};
use kintsugi_core::raft::{Durable, Entry, HardState, Payload, Snapshot, Writes};
use kintsugi_core::rng::Rng;
use kintsugi_node::storage::{Error, Options, Storage};
use std::collections::BTreeSet;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Stdio};
use std::time::Duration;

/// Small, so that segments change often.
const SEGMENT: u64 = 2048;

fn fresh(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = fs::remove_dir_all(&dir);
    dir
}

fn copy(from: &Path, name: &str) -> PathBuf {
    let to = fresh(name);
    fs::create_dir_all(&to).unwrap();
    for file in files(from) {
        fs::copy(from.join(&file), to.join(&file)).unwrap();
    }
    to
}

fn files(dir: &Path) -> BTreeSet<String> {
    fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect()
}

fn newest_segment(dir: &Path) -> PathBuf {
    dir.join(files(dir).into_iter().rfind(|n| n.ends_with(".log")).unwrap())
}

fn open(dir: &Path) -> Result<(Storage, Durable), Error> {
    Storage::open(dir, Options { segment_bytes: SEGMENT, ..Options::new(7, 1) })
}

fn create(dir: &Path) -> Storage {
    Storage::open(dir, Options { segment_bytes: SEGMENT, init: true, ..Options::new(7, 1) }).unwrap().0
}

fn envelope(seq: u64, size: usize) -> Envelope {
    let cmd = Command::Submit { key: format!("k{seq}"), agent: "a".into(), input: "x".repeat(size), token_budget: 9 };
    Envelope { client: 5, seq, now: seq, cmd }
}

fn entry(index: u64, term: u64, size: usize) -> Entry {
    Entry { term, index, payload: Payload::Cmd(envelope(index, size)) }
}

fn snapshot(last_index: u64, last_term: u64) -> Snapshot {
    let mut engine = Engine::default();
    for seq in 1..=last_index % 4 + 1 {
        engine.apply(&envelope(seq, 20));
    }
    Snapshot { last_index, last_term, engine }
}

fn vote(term: u64, voted_for: u8) -> Option<HardState> {
    Some(HardState { term, voted_for: Some(voted_for) })
}

fn append(entries: impl IntoIterator<Item = Entry>) -> Writes {
    Writes { entries: entries.into_iter().collect(), ..Writes::default() }
}

/// The contract of storage, as a plain value.
#[derive(Clone)]
enum Step {
    Save(Writes),
    Compact(Snapshot),
}

impl Step {
    fn run(&self, storage: &mut Storage) -> Result<(), Error> {
        match self {
            Step::Save(writes) => storage.save(writes),
            Step::Compact(snap) => storage.compact(snap),
        }
    }

    fn model(&self, d: &mut Durable) {
        match self {
            Step::Save(writes) => {
                if let Some(snap) = &writes.snapshot {
                    d.snapshot = Some(snap.clone());
                    d.entries.clear();
                }
                if let Some(first) = writes.entries.first() {
                    d.entries.retain(|e| e.index < first.index);
                    d.entries.extend(writes.entries.iter().cloned());
                }
                d.hard_state = writes.hard_state.unwrap_or(d.hard_state);
            }
            Step::Compact(snap) => {
                d.entries.retain(|e| e.index > snap.last_index);
                d.snapshot = Some(snap.clone());
            }
        }
    }

    /// Some valid next step from `d`. The same `n` and `d` always give the same step.
    fn random(n: u64, d: &Durable) -> Step {
        let mut rng = Rng::new(n);
        let base = d.snapshot.as_ref().map_or(0, |s| s.last_index);
        let last = base + d.entries.len() as u64;
        let mut term = d.hard_state.term;
        if rng.chance(100_000) && last > base {
            let at = &d.entries[rng.range(0, last - base) as usize];
            return Step::Compact(snapshot(at.index, at.term));
        }
        let mut writes = Writes::default();
        if term == 0 || rng.chance(200_000) {
            term += 1;
            writes.hard_state = vote(term, rng.range(1, 4) as u8);
        }
        let mut first = if rng.chance(200_000) { rng.range(base + 1, last + 2) } else { last + 1 };
        if rng.chance(50_000) {
            let index = rng.range(base + 1, last + 9);
            writes.snapshot = Some(snapshot(index, term));
            first = index + 1;
        }
        let count = rng.range(0, 5);
        writes.entries = (first..first + count).map(|i| entry(i, term, rng.range(0, 700) as usize)).collect();
        Step::Save(writes)
    }
}

fn run(storage: &mut Storage, state: &mut Durable, step: Step) {
    step.run(storage).unwrap();
    step.model(state);
}

/// Writing a large snapshot takes a while. Meanwhile the log goes on, or a newer snapshot comes from the leader.
#[test]
fn the_log_goes_on_while_a_snapshot_is_written() {
    let dir = fresh("folding");
    let mut storage = create(&dir);
    let entries: Vec<_> = (1..=30).map(|index| entry(index, 1, 300)).collect();
    storage.save(&append(entries[..10].to_vec())).unwrap();
    let folder = storage.folder();
    storage.save(&append(entries[10..].to_vec())).unwrap();
    let folded = folder.write(&snapshot(10, 1)).unwrap();
    // A crash here: the snapshot is on disk, and nothing says that it counts.
    let (_, durable) = open(&copy(&dir, "folding-crash")).unwrap();
    assert_eq!((durable.snapshot, durable.entries), (None, entries.clone()));

    storage.fold(folded).unwrap();
    let kept = storage.log_bytes();
    assert!((6_000..8_000).contains(&kept), "{kept}");
    let (_, durable) = open(&copy(&dir, "folding-done")).unwrap();
    assert_eq!((durable.snapshot, durable.entries), (Some(snapshot(10, 1)), entries[10..].to_vec()));

    let folder = storage.folder();
    storage.save(&Writes { snapshot: Some(snapshot(40, 2)), ..Writes::default() }).unwrap();
    storage.fold(folder.write(&snapshot(20, 1)).unwrap()).unwrap();
    drop(storage);
    assert_eq!(files(&dir).iter().filter(|name| name.contains("snap")).count(), 1);
    assert_eq!(open(&dir).unwrap().1.snapshot, Some(snapshot(40, 2)));
}

/// The host decides by these when/// The host decides by these when to take the next snapshot.
#[test]
fn bytes_are_counted_from_the_newest_snapshot() {
    let dir = fresh("bytes");
    let mut storage = create(&dir);
    for index in 1..=9 {
        storage.save(&append([entry(index, 1, 1000)])).unwrap();
    }
    assert!((9_000..10_000).contains(&storage.log_bytes()), "{}", storage.log_bytes());
    let (before, snap) = (storage.log_bytes(), snapshot(9, 1));
    drop(storage);
    let (mut storage, _) = open(&dir).unwrap();
    // The heads of the segments come on top.
    assert!((before..before + 500).contains(&storage.log_bytes()), "{}", storage.log_bytes());
    storage.compact(&snap).unwrap();
    let size = storage.snapshot_bytes();
    assert!(storage.log_bytes() == 0 && size > 0);
    drop(storage);
    let (storage, _) = open(&dir).unwrap();
    assert!(storage.log_bytes() < 500 && storage.snapshot_bytes() == size);
}

/// Not only the last folder is new. A debug build panics if the entry of any of them was not synced, see `files`.
#[test]
fn a_new_folder_is_durable_with_those_above_it() {
    let dir = fresh("way").join("a/b/c");
    drop(create(&dir));
    assert_eq!(open(&dir).unwrap().1, Durable::default());
}

#[test]
fn what_was_saved_is_read_back() {
    let dir = fresh("read_back");
    let mut storage = create(&dir);
    let mut state = Durable::default();
    for n in 0..600 {
        let step = Step::random(n, &state);
        run(&mut storage, &mut state, step);
        if n % 10 == 0 {
            drop(storage);
            let (again, read) = open(&dir).unwrap();
            assert_eq!(read, state, "after step {n}");
            assert_eq!(again.torn_bytes(), 0);
            storage = again;
        }
    }
    assert!(files(&dir).len() < 20, "obsolete files pile up: {:?}", files(&dir));
}

#[test]
fn nothing_is_written_when_nothing_must_be() {
    let dir = fresh("nothing");
    let mut storage = create(&dir);
    storage.save(&Writes { hard_state: vote(1, 2), ..append([entry(1, 1, 5)]) }).unwrap();
    let before = fs::metadata(newest_segment(&dir)).unwrap().len();
    storage.save(&Writes::default()).unwrap();
    storage.save(&Writes { hard_state: vote(1, 2), ..Writes::default() }).unwrap();
    assert_eq!(fs::metadata(newest_segment(&dir)).unwrap().len(), before);
}

/// Five saves in one segment: the directory, and the segment's length and expected state after each.
fn five_saves(name: &str) -> (PathBuf, Vec<(u64, Durable)>) {
    let dir = fresh(name);
    let mut storage = create(&dir);
    let mut state = Durable::default();
    let mut history = Vec::new();
    let mut note = |state: &Durable| {
        history.push((fs::metadata(newest_segment(&dir)).unwrap().len(), state.clone()));
    };
    note(&state);
    for writes in [
        Writes { hard_state: vote(1, 1), ..append([entry(1, 1, 3), entry(2, 1, 3)]) },
        append([entry(3, 1, 1)]),
        Writes { hard_state: vote(2, 3), ..Writes::default() },
        append([entry(2, 2, 4), entry(3, 2, 0)]),
        append([entry(4, 2, 2)]),
    ] {
        run(&mut storage, &mut state, Step::Save(writes));
        note(&state);
    }
    (dir, history)
}

#[test]
fn a_tail_torn_at_any_byte_is_cut() {
    let (dir, history) = five_saves("torn_origin");
    let (head, end) = (history[0].0, history[5].0);
    for cut in 0..end {
        let dir = copy(&dir, "torn");
        fs::OpenOptions::new().write(true).open(newest_segment(&dir)).unwrap().set_len(cut).unwrap();
        if cut < head {
            assert!(matches!(open(&dir), Err(Error::Corrupt { .. })), "a head is never torn, cut at {cut}");
            continue;
        }
        let (len, expected) = history.iter().rfind(|(len, _)| *len <= cut).unwrap();
        let (mut storage, read) = open(&dir).unwrap();
        assert_eq!((&read, storage.torn_bytes()), (expected, cut - len), "cut at {cut}");

        // The node carries on over the scar.
        let mut state = read;
        run(&mut storage, &mut state, Step::Save(Writes { hard_state: vote(9, 1), ..Writes::default() }));
        drop(storage);
        assert_eq!(open(&dir).unwrap().1, state);
    }
}

#[test]
fn a_flipped_bit_is_never_mistaken_for_a_torn_write() {
    let (dir, _) = five_saves("flip_origin");
    let mut storage = open(&dir).unwrap().0;
    storage.compact(&snapshot(1, 1)).unwrap();
    storage.save(&append([entry(5, 2, 9)])).unwrap();
    storage.save(&append([entry(6, 2, 9)])).unwrap();
    drop(storage);
    let mut checked = 0;
    for name in files(&dir).into_iter().filter(|n| n != "LOCK") {
        let whole = fs::read(dir.join(&name)).unwrap();
        for bit in 0..whole.len() * 8 {
            let dir = copy(&dir, "flip");
            let mut bad = whole.clone();
            bad[bit / 8] ^= 1 << (bit % 8);
            fs::write(dir.join(&name), bad).unwrap();
            assert!(open(&dir).is_err(), "bit {bit} of {name} went unnoticed");
            checked += 1;
        }
    }
    assert!(checked > 2000);
}

/// A crash can also leave holes: the file has its new length, but some sectors were never written.
#[test]
fn holes_are_cut_from_the_last_write_and_refused_anywhere_else() {
    let dir = fresh("holes_origin");
    let mut storage = create(&dir);
    let mut lens = Vec::new();
    let entries = [entry(1, 1, 700), entry(2, 1, 1000), entry(3, 1, 1500)];
    for e in &entries {
        storage.save(&append([e.clone()])).unwrap();
        lens.push(fs::metadata(newest_segment(&dir)).unwrap().len() as usize);
    }
    drop(storage);
    assert!(lens.is_sorted() && lens[1] > 1536, "one segment, and the middle record has sectors of its own");
    let whole = fs::read(newest_segment(&dir)).unwrap();
    let sectors = |from: usize, to: usize| {
        (from / 512..to.div_ceil(512)).map(move |s| (s * 512).max(from)..((s + 1) * 512).min(to)).collect::<Vec<_>>()
    };
    let last = sectors(lens[1], lens[2]);
    for lost in 1..1u32 << last.len() {
        let dir = copy(&dir, "holes");
        let mut data = whole.clone();
        for (_, sector) in last.iter().enumerate().filter(|(i, _)| lost >> i & 1 == 1) {
            data[sector.clone()].fill(0);
        }
        fs::write(newest_segment(&dir), data).unwrap();
        assert_eq!(open(&dir).unwrap().1.entries, entries[..2], "lost sectors {lost:b}");
    }
    for sector in sectors(0, lens[0]).into_iter().chain(sectors(lens[0], lens[1])) {
        let dir = copy(&dir, "holes");
        let mut data = whole.clone();
        data[sector.clone()].fill(0);
        fs::write(newest_segment(&dir), data).unwrap();
        assert!(matches!(open(&dir), Err(Error::Corrupt { .. })), "hole at {sector:?}");
    }
}

/// Every order in which the files of one compaction can reach the disk.
#[test]
fn compaction_can_be_interrupted_anywhere() {
    let dir = fresh("compact_before");
    let mut storage = create(&dir);
    let mut state = Durable::default();
    for i in 1..=12 {
        run(&mut storage, &mut state, Step::Save(append([entry(i, 1, 900)])));
        if i == 5 {
            run(&mut storage, &mut state, Step::Compact(snapshot(2, 1)));
        }
    }
    let before = state.clone();
    let old = copy(&dir, "compact_old");
    run(&mut storage, &mut state, Step::Compact(snapshot(10, 1)));
    drop(storage);

    let added: Vec<_> = files(&dir).difference(&files(&old)).cloned().collect();
    let [segment, snap] = &added[..] else { panic!("{added:?}") };
    let step = copy(&old, "compact_step");
    fs::write(step.join(format!("{snap}.tmp")), b"half").unwrap();
    assert_eq!(open(&step).unwrap().1, before);
    fs::copy(dir.join(snap), step.join(snap)).unwrap();
    assert_eq!(open(&step).unwrap().1, before);
    assert_eq!(files(&step), files(&old), "leftovers stay behind");

    let deleted: Vec<_> = files(&old).difference(&files(&dir)).cloned().collect();
    assert!(deleted.len() >= 4, "{deleted:?}");
    for kept in 0..1u32 << deleted.len() {
        let step = copy(&dir, "compact_step");
        for (_, name) in deleted.iter().enumerate().filter(|(i, _)| kept >> i & 1 == 1) {
            fs::copy(old.join(name), step.join(name)).unwrap();
        }
        assert!(step.join(segment).exists());
        assert_eq!(open(&step).unwrap().1, state, "still there: {kept:b}");
        assert_eq!(files(&step), files(&dir));
    }
}

#[test]
fn a_missing_or_shortened_file_is_noticed() {
    let dir = fresh("missing_origin");
    let mut storage = create(&dir);
    for i in 1..=12 {
        storage.save(&append([entry(i, 1, 900)])).unwrap();
    }
    storage.compact(&snapshot(3, 1)).unwrap();
    storage.save(&append([entry(13, 1, 900)])).unwrap();
    drop(storage);
    let newest = newest_segment(&dir);
    let names = files(&dir);
    assert!(names.len() >= 6, "{names:?}");
    for name in names.iter().filter(|n| *n != "LOCK" && dir.join(n) != newest) {
        let without = copy(&dir, "missing");
        fs::remove_file(without.join(name)).unwrap();
        assert!(open(&without).is_err(), "{name} is missing");

        let shorter = copy(&dir, "missing");
        let data = fs::read(dir.join(name)).unwrap();
        for keep in [0, 40, data.len() / 2, data.len() - 1] {
            fs::write(shorter.join(name), &data[..keep.min(data.len() - 1)]).unwrap();
            assert!(open(&shorter).is_err(), "{name} has {keep} bytes left");
        }
    }
}

#[test]
fn an_emptied_directory_is_not_a_new_voter() {
    let dir = fresh("emptied");
    assert!(matches!(open(&dir), Err(Error::NotInitialised(_))));
    assert!(!dir.exists());
    let mut storage = create(&dir);
    storage.save(&Writes { hard_state: vote(3, 2), ..Writes::default() }).unwrap();
    drop(storage);

    // The flag does no harm to a node that has data.
    drop(create(&dir));
    assert_eq!(open(&dir).unwrap().1.hard_state.term, 3);

    let no_member = copy(&dir, "emptied_member");
    fs::remove_file(no_member.join("MEMBER")).unwrap();
    let init = Options { init: true, ..Options::new(7, 1) };
    assert!(matches!(Storage::open(&no_member, init), Err(Error::Corrupt { .. })));

    for name in files(&dir) {
        fs::remove_file(dir.join(name)).unwrap();
    }
    assert!(matches!(open(&dir), Err(Error::NotInitialised(_))));
}

#[test]
fn an_interrupted_first_start_can_be_repeated() {
    let dir = fresh("first_start");
    drop(create(&dir));
    fs::remove_file(dir.join("MEMBER")).unwrap();
    assert!(matches!(open(&dir), Err(Error::NotInitialised(_))));
    drop(create(&dir));
    assert_eq!(open(&dir).unwrap().1, Durable::default());
}

#[test]
fn one_directory_one_node_one_process() {
    let dir = fresh("exclusive");
    let storage = create(&dir);
    assert!(matches!(open(&dir), Err(Error::Locked(_))));
    drop(storage);
    assert!(matches!(Storage::open(&dir, Options::new(7, 2)), Err(Error::WrongMember { cluster: 7, node: 1 })));
    assert!(matches!(Storage::open(&dir, Options::new(8, 1)), Err(Error::WrongMember { .. })));
    open(&dir).unwrap();
}

/// A node that stops does not wait for its snapshot. Until that is written, nobody else may write here.
#[test]
fn a_directory_is_in_use_until_its_snapshot_is_written() {
    let dir = fresh("still_folding");
    let mut storage = create(&dir);
    storage.save(&append([entry(1, 1, 1), entry(2, 1, 1)])).unwrap();
    let folder = storage.folder();
    drop(storage);
    assert!(matches!(open(&dir), Err(Error::Locked(_))));
    folder.write(&snapshot(2, 1)).unwrap();
    assert_eq!(open(&dir).unwrap().1.entries.len(), 2, "it did not count yet");
}

#[test]
fn requests_that_would_break_the_log_are_refused() {
    let dir = fresh("misuse");
    let mut storage = create(&dir);
    let mut state = Durable::default();
    let six = append((1..=6).map(|i| entry(i, 4, 1)));
    run(&mut storage, &mut state, Step::Save(Writes { hard_state: vote(4, 1), ..six }));
    run(&mut storage, &mut state, Step::Compact(snapshot(3, 4)));
    let hard_state = |hard_state| Writes { hard_state, ..Writes::default() };
    for bad in [
        append([entry(8, 4, 1)]),
        append([entry(3, 4, 1)]),
        append([entry(7, 4, 1), entry(9, 4, 1)]),
        hard_state(vote(3, 1)),
        hard_state(vote(4, 2)),
        hard_state(Some(HardState { term: 4, voted_for: None })),
        Writes { snapshot: Some(snapshot(2, 4)), ..Writes::default() },
        Writes { snapshot: Some(snapshot(9, 4)), ..append([entry(7, 4, 1)]) },
    ] {
        assert!(matches!(storage.save(&bad), Err(Error::Misuse(_))), "{bad:?}");
    }
    assert!(matches!(storage.compact(&snapshot(7, 4)), Err(Error::Misuse(_))));
    storage.compact(&snapshot(2, 4)).unwrap(); // an old snapshot is no news
    drop(storage);
    assert_eq!(open(&dir).unwrap().1, state);
}

#[test]
fn after_a_failed_write_nothing_more_is_promised() {
    let dir = fresh("broken");
    let mut storage = create(&dir);
    storage.save(&append([entry(1, 1, 1)])).unwrap();
    fs::remove_dir_all(&dir).unwrap();
    assert!(matches!(storage.compact(&snapshot(1, 1)), Err(Error::Io { .. })));
    assert!(matches!(storage.save(&append([entry(2, 1, 1)])), Err(Error::Broken)));
}

const CHILD_DIR: &str = "KINTSUGI_TEST_CHILD_DIR";
const CHILD_START: &str = "KINTSUGI_TEST_CHILD_START";

/// Not a test of its own: the process that `kill_nine` kills.
#[test]
#[ignore]
fn child() {
    let (Ok(dir), Ok(start)) = (std::env::var(CHILD_DIR), std::env::var(CHILD_START)) else { return };
    let (mut storage, mut state) = open(Path::new(&dir)).unwrap();
    let mut n = start.parse().unwrap();
    loop {
        let step = Step::random(n, &state);
        run(&mut storage, &mut state, step);
        println!("\nack {n}");
        n += 1;
    }
}

/// A child saves and reports what is durable; it is killed at a random moment; whatever it reported must be there,
/// exactly, and at most the one step it was working on besides.
#[test]
fn kill_nine() {
    let dir = fresh("kill_nine");
    drop(create(&dir));
    let mut rng = Rng::new(std::process::id() as u64);
    let mut state = Durable::default();
    let mut next = 0;
    let (mut kills, mut unreported) = (0, 0);
    while kills < 60 || next < 200 {
        kills += 1;
        let mut child = Process::new(std::env::current_exe().unwrap())
            .args(["--exact", "child", "--ignored", "--nocapture"])
            .envs([(CHILD_DIR, dir.to_str().unwrap()), (CHILD_START, &next.to_string())])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdout = child.stdout.take().unwrap();
        let reader = std::thread::spawn(move || {
            let mut out = String::new();
            stdout.read_to_string(&mut out).unwrap();
            out
        });
        std::thread::sleep(Duration::from_micros(rng.range(0, 120_000)));
        child.kill().unwrap(); // SIGKILL
        assert_eq!(child.wait().unwrap().code(), None, "the child ended by itself");

        for ack in reader.join().unwrap().lines().filter_map(|l| l.strip_prefix("ack ")) {
            assert_eq!(ack.parse(), Ok(next));
            Step::random(next, &state).model(&mut state);
            next += 1;
        }
        let read = open(&dir).unwrap().1;
        if read != state {
            // A step that opens a segment does so before it appends, so it can also be half done.
            let step = Step::random(next, &state);
            let (mut done, mut half) = (state.clone(), state.clone());
            step.model(&mut done);
            if let Step::Save(writes) = &step {
                Step::Save(Writes { entries: vec![], ..writes.clone() }).model(&mut half);
            }
            assert!(read == done || read == half, "kill {kills}: lost something acknowledged before step {next}");
            state = read;
            unreported += 1;
        }
    }
    println!("{next} acknowledged steps, {kills} kills, {unreported} of them between write and report");
}
