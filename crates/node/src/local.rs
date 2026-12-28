//! A store for one machine: a cluster of one voter in a folder, shared by every `kin` process that needs it.
//!
//! ```text
//! store/     the log, see `storage`
//! results/   step results too large for the journal
//! sessions/  which session of Claude Code has which job, see `hook`
//! sock       where the process that has the log open serves the others
//! ```
//!
//! There is no daemon. Whoever finds the log unlocked opens it and serves the rest over the socket. When that
//! process dies, the kernel drops its lock, the others lose their connection, and the first to ask again takes
//! over. A request caught in between is repeated with its old number, and the engine's sessions make sure that it
//! counts once.
use crate::files;
use crate::storage::{self, Options, Storage};
use crate::wire::{read_frame, write_frame, MAX_FRAME};
use kintsugi_core::engine::{
    ClientId, Command, Engine, Envelope, HostClock, Millis, Query, QueryReply, Reply, Run, RunId,
};
use kintsugi_core::raft::{Config, Payload, Raft, Role, Snapshot};
use nix::unistd::geteuid;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::fs::{self, DirBuilder, File};
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use tokio::net::{UnixListener, UnixStream};
use tokio::signal::unix::{signal, Signal, SignalKind};
use tokio::sync::{mpsc, oneshot, Mutex};
use tokio::task::{AbortHandle, JoinSet};
use tokio::time::{sleep, timeout, timeout_at};

/// To be raised when [`Request`], [`Answer`] or an engine type in them changes: two versions of `kin` may meet during
/// an upgrade. `Query::Runs` got the field `before` without that, since nobody sends this query to a local store.
const PROTOCOL: u16 = 2;
const CLUSTER: u64 = 0;
/// Snapshot after this many entries. A session that only keeps its lease writes three a minute.
const COMPACT_AFTER: u64 = if cfg!(test) { 100 } else { 2000 };
/// How long to look for a process that answers.
const PATIENCE: Duration = Duration::from_secs(10);

#[derive(Clone, Debug)]
pub enum Error {
    /// The store refused or failed. Asking again may help if the cause is gone, such as a full disk.
    Store(String),
    /// Somebody has the store open and does not answer: stopped, or very slow.
    Silent { pid: Option<i32> },
    /// The process that has the store open is another version of `kin`.
    Version { pid: Option<i32> },
}

pub type Result<T> = std::result::Result<T, Error>;

impl std::error::Error for Error {}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let who = |pid: &Option<i32>| pid.map_or("another process".to_owned(), |p| format!("process {p}"));
        match self {
            Error::Store(why) => write!(f, "the local store failed: {why}"),
            Error::Silent { pid } => {
                write!(f, "{} has the local store open and does not answer; it may be stopped", who(pid))
            }
            Error::Version { pid } => {
                write!(f, "{} has the local store open and is another version of kin; end that session first", who(pid))
            }
        }
    }
}

impl From<storage::Error> for Error {
    fn from(e: storage::Error) -> Error {
        Error::Store(e.to_string())
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Error {
        Error::Store(e.to_string())
    }
}

/// `$XDG_DATA_HOME/kintsugi`, or `~/.local/share/kintsugi`.
pub fn default_dir() -> PathBuf {
    let set = |name| std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    set("XDG_DATA_HOME")
        .or_else(|| Some(set("HOME")?.join(".local/share")))
        .unwrap_or_else(|| ".".into())
        .join("kintsugi")
}

/// Makes a folder that only its owner can look into. One that is there already keeps its rights, as it may have been
/// made for other things too.
pub fn make_dir(dir: &Path) -> io::Result<()> {
    files::make_dir(dir, 0o700).map_err(files::at(dir))
}

/// The same for a folder that is all ours, which is closed to others whoever made it.
pub fn private_dir(dir: &Path) -> io::Result<()> {
    make_dir(dir)?;
    let mut rights = fs::metadata(dir)?.permissions();
    if rights.mode() & 0o077 != 0 {
        rights.set_mode(0o700);
        fs::set_permissions(dir, rights)?;
    }
    Ok(())
}

/// A folder for files that are not for the data folder. Everybody on the machine can write into the shared temporary
/// one, and what has our name there may be from somebody else. `None`: there is no folder that is ours alone.
pub fn own_folder() -> Option<PathBuf> {
    own_folder_in(std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from), &std::env::temp_dir())
}

/// `login`: the folder of the login session, which not every system has.
fn own_folder_in(login: Option<PathBuf>, shared: &Path) -> Option<PathBuf> {
    let user = geteuid().as_raw();
    // Nor a link, which could lead anywhere.
    let is_ours = |dir: &Path| {
        fs::symlink_metadata(dir).is_ok_and(|dir| dir.is_dir() && dir.uid() == user && dir.mode() & 0o022 == 0)
    };
    let dir = match login.filter(|dir| dir.is_absolute() && is_ours(dir)) {
        Some(login) => login.join("kintsugi"),
        None => shared.join(format!("kintsugi-{user}")),
    };
    // Mostly it is there already, and what is there is looked at anyway.
    let _ = DirBuilder::new().mode(0o700).create(&dir);
    is_ours(&dir).then_some(dir)
}

/// Ctrl-Z, which stops a whole process group. A process that is stopped with the store open locks out every other session,
/// so whoever uses the store catches this. Once caught, it stops the process no more.
pub fn ctrl_z() -> io::Result<Signal> {
    signal(SignalKind::from_raw(nix::sys::signal::Signal::SIGTSTP as i32))
}

/// 64 bits nobody else has.
pub fn random() -> io::Result<u64> {
    let mut bytes = [0; 8];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(u64::from_le_bytes(bytes))
}

#[derive(Clone, Debug, Serialize, Deserialize)]
enum Request {
    Apply {
        client: ClientId,
        seq: u64,
        cmd: Command,
    },
    Query(Query),
    OpenRuns,
    #[cfg(test)]
    Sleep(Millis),
}

#[derive(Debug, Serialize, Deserialize)]
enum Answer {
    Reply(Reply),
    Query(QueryReply),
    Runs(Vec<Run>),
    Failed(String),
}

/// One user of the store in a folder. Does nothing until the first request.
pub struct Local {
    dir: PathBuf,
    client: ClientId,
    seq: u64,
    link: Arc<Mutex<Option<Link>>>,
}

/// Closes the store of a [`Local`], which opens it again at the next request.
pub struct Closer(Arc<Mutex<Option<Link>>>);

impl Closer {
    /// Runs `then` when another process can open the store, and before this one does.
    pub async fn close(&self, then: impl FnOnce()) {
        let mut link = self.0.lock().await;
        if let Some(link) = link.take() {
            link.close().await;
        }
        then();
    }
}

impl Local {
    pub fn new(dir: impl Into<PathBuf>) -> io::Result<Local> {
        Ok(Local { dir: std::path::absolute(dir.into())?, client: random()?.max(1), seq: 0, link: Arc::default() })
    }

    pub fn closer(&self) -> Closer {
        Closer(self.link.clone())
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Applied once, however often the process that serves the store dies meanwhile.
    pub async fn apply(&mut self, cmd: Command) -> Result<Reply> {
        self.seq += 1;
        match self.ask(Request::Apply { client: self.client, seq: self.seq, cmd }).await? {
            Answer::Reply(reply) => Ok(reply),
            other => Err(confused(other)),
        }
    }

    pub async fn query(&mut self, query: Query) -> Result<QueryReply> {
        match self.ask(Request::Query(query)).await? {
            Answer::Query(reply) => Ok(reply),
            other => Err(confused(other)),
        }
    }

    pub async fn run(&mut self, id: RunId) -> Result<Option<Run>> {
        match self.query(Query::Run(id)).await? {
            QueryReply::Run(run) => Ok(run.map(|r| *r)),
            other => Err(confused(Answer::Query(other))),
        }
    }

    pub async fn run_by_key(&mut self, key: &str) -> Result<Option<Run>> {
        match self.query(Query::RunByKey(key.to_owned())).await? {
            QueryReply::Run(run) => Ok(run.map(|r| *r)),
            other => Err(confused(Answer::Query(other))),
        }
    }

    /// Newest first.
    pub async fn open_runs(&mut self) -> Result<Vec<Run>> {
        match self.ask(Request::OpenRuns).await? {
            Answer::Runs(runs) => Ok(runs),
            other => Err(confused(other)),
        }
    }

    /// The machine sleeps for this long: no request is served, and the clock goes on.
    #[cfg(test)]
    pub async fn sleep(&mut self, ms: Millis) {
        self.ask(Request::Sleep(ms)).await.unwrap();
    }

    /// If the future is dropped half way, so is the connection; the next request makes a new one.
    async fn ask(&mut self, request: Request) -> Result<Answer> {
        let deadline = tokio::time::Instant::now() + PATIENCE;
        let mut kept = self.link.lock().await;
        loop {
            let link = match kept.take() {
                None => connect(&self.dir).await?,
                link => link,
            };
            if let Some(mut link) = link {
                match timeout_at(deadline, link.ask(&request)).await {
                    Ok(Some(Answer::Failed(why))) => return Err(Error::Store(why)),
                    Ok(Some(answer)) => {
                        *kept = Some(link);
                        return Ok(answer);
                    }
                    Ok(None) => {} // it died; its successor gets the same request
                    Err(_) => return Err(Error::Silent { pid: link.pid() }),
                }
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(Error::Silent { pid: None });
            }
            sleep(Duration::from_millis(20)).await;
        }
    }
}

fn confused(answer: Answer) -> Error {
    Error::Store(format!("unexpected answer {answer:?}"))
}

type Work = (Request, oneshot::Sender<Answer>);

enum Link {
    /// This process has the store open.
    Own {
        store: mpsc::Sender<Work>,
        server: AbortHandle,
        /// Fails once the log is closed.
        closed: oneshot::Receiver<()>,
    },
    Peer(UnixStream),
}

impl Drop for Link {
    /// The server holds the store open for others. Without this it would outlive its owner.
    fn drop(&mut self) {
        if let Link::Own { server, .. } = self {
            server.abort();
        }
    }
}

impl Link {
    async fn close(mut self) {
        let (_, never) = oneshot::channel();
        let closed = match &mut self {
            Link::Own { closed, .. } => std::mem::replace(closed, never),
            Link::Peer(_) => never,
        };
        drop(self);
        let _ = closed.await;
    }

    /// `None`: the store at the other end is gone.
    async fn ask(&mut self, request: &Request) -> Option<Answer> {
        match self {
            Link::Own { store, .. } => pass_on(store, request.clone()).await,
            Link::Peer(stream) => {
                write_frame(stream, request).await.ok()?;
                read_frame(stream, MAX_FRAME).await.ok()?
            }
        }
    }

    fn pid(&self) -> Option<i32> {
        match self {
            Link::Own { .. } => Some(std::process::id() as i32),
            Link::Peer(stream) => stream.peer_cred().ok()?.pid(),
        }
    }
}

async fn pass_on(store: &mpsc::Sender<Work>, request: Request) -> Option<Answer> {
    let (tx, rx) = oneshot::channel();
    store.send((request, tx)).await.ok()?;
    rx.await.ok()
}

/// Opens the store, or reaches the process that has it open. `None`: neither right now, try again.
async fn connect(dir: &Path) -> Result<Option<Link>> {
    make_dir(dir)?;
    let (path, uid) = (socket_path(dir)?, fs::metadata(dir)?.uid());
    let log = dir.join("store");
    let opened = tokio::task::spawn_blocking(move || Store::open(&log)).await;
    match opened.map_err(|e| Error::Store(e.to_string()))? {
        Ok(store) => {
            // Left behind by a process that died: it would still have the store locked otherwise.
            fs::remove_file(&path).or_else(|e| if e.kind() == io::ErrorKind::NotFound { Ok(()) } else { Err(e) })?;
            let listener = UnixListener::bind(&path)?;
            let (tx, rx) = mpsc::channel(64);
            let runtime = tokio::runtime::Handle::current();
            let (open, closed) = oneshot::channel::<()>();
            std::thread::spawn(move || {
                runtime.block_on(work(store, rx));
                drop(open);
            });
            let server = tokio::spawn(serve(listener, uid, tx.clone())).abort_handle();
            Ok(Some(Link::Own { store: tx, server, closed }))
        }
        Err(storage::Error::Locked(_)) => {
            let Ok(mut stream) = UnixStream::connect(&path).await else { return Ok(None) };
            let cred = stream.peer_cred()?;
            if cred.uid() != uid {
                return Err(Error::Store(format!("{} belongs to another user", path.display())));
            }
            let theirs = timeout(PATIENCE, async {
                write_frame(&mut stream, &PROTOCOL).await?;
                read_frame::<u16, _>(&mut stream, MAX_FRAME).await
            });
            match theirs.await {
                Ok(Ok(Some(PROTOCOL))) => Ok(Some(Link::Peer(stream))),
                Ok(Ok(Some(_))) => Err(Error::Version { pid: cred.pid() }),
                Ok(_) => Ok(None),
                Err(_) => Err(Error::Silent { pid: cred.pid() }),
            }
        }
        Err(e) => Err(e.into()),
    }
}

/// In the folder if the name fits: the kernel takes about a hundred bytes. Otherwise a name in `/tmp` that every
/// process derives alike. Both ends check that the other belongs to the same user.
fn socket_path(dir: &Path) -> io::Result<PathBuf> {
    let dir = fs::canonicalize(dir)?;
    let path = dir.join("sock");
    if path.as_os_str().len() <= 100 {
        return Ok(path);
    }
    // FNV-1a
    let hash = dir
        .as_os_str()
        .as_bytes()
        .iter()
        .fold(0xcbf2_9ce4_8422_2325, |h: u64, b| (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3));
    Ok(format!("/tmp/kintsugi-{}-{hash:016x}.sock", fs::metadata(&dir)?.uid()).into())
}

async fn serve(listener: UnixListener, uid: u32, store: mpsc::Sender<Work>) {
    // Dropped with this future, which hangs up on everybody.
    let mut callers = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => { callers.spawn(converse(stream, uid, store.clone())); }
                Err(_) => sleep(Duration::from_millis(100)).await, // out of descriptors
            },
            Some(_) = callers.join_next() => {}
            () = store.closed() => return,
        }
    }
}

/// Ends, and thereby hangs up, at the first thing that is out of order.
async fn converse(mut stream: UnixStream, uid: u32, store: mpsc::Sender<Work>) -> Option<()> {
    stream.peer_cred().ok().filter(|c| c.uid() == uid)?;
    let theirs: u16 = read_frame(&mut stream, MAX_FRAME).await.ok()??;
    write_frame(&mut stream, &PROTOCOL).await.ok()?;
    if theirs != PROTOCOL {
        return None;
    }
    loop {
        let request = read_frame(&mut stream, MAX_FRAME).await.ok()??;
        let answer = pass_on(&store, request).await?;
        write_frame(&mut stream, &answer).await.ok()?;
    }
}

/// Runs the store on a thread of its own, since it blocks on fsync. Ends when nobody is left or a write failed;
/// then only opening the log again can tell what is in it.
async fn work(mut store: Store, mut inbox: mpsc::Receiver<Work>) {
    loop {
        let done = match timeout(store.until_deadline(), inbox.recv()).await {
            Ok(None) => return,
            Ok(Some((request, answer))) => {
                let result = store.handle(request);
                let failed = result.as_ref().err().map(|_| ());
                // A caller that no longer waits asks again if it cares.
                let _ = answer.send(result.unwrap_or_else(|e| Answer::Failed(e.to_string())));
                failed.is_none()
            }
            Err(_) => store.commit(0, 0, Command::Tick).is_ok(),
        };
        if !done {
            return;
        }
    }
}

/// When the log in this folder was last written to: segments have numbers for names, and only the last one grows.
fn last_write(dir: &Path) -> Option<SystemTime> {
    let files = fs::read_dir(dir).ok()?.flatten().map(|entry| entry.path());
    let last = files.filter(|path| path.extension().is_some_and(|e| e == "log")).max()?;
    fs::metadata(last).ok()?.modified().ok()
}

/// The host that `core` asks for, in its simplest form: one voter, no network, everything in order.
struct Store {
    storage: Storage,
    raft: Raft,
    engine: Engine,
    clock: HostClock,
    opened: Instant,
}

impl Store {
    fn open(dir: &Path) -> storage::Result<Store> {
        let options = Options { init: true, ..Options::new(CLUSTER, 1) };
        let last_write = last_write(dir);
        let (storage, durable) = Storage::open(dir, options)?;
        private_dir(dir).map_err(|e| storage::Error::Io { path: dir.to_owned(), source: e })?;
        let engine = durable.snapshot.as_ref().map_or_else(Engine::default, |s| s.engine.clone());
        let config = Config {
            id: 1,
            voters: vec![1],
            election_ticks: 2,
            heartbeat_ticks: 1,
            max_batch: 64,
            seed: 0,
            mutants: Default::default(),
        };
        let raft = Raft::new(config, durable);
        let mut store = Store { storage, raft, engine, clock: HostClock::default(), opened: Instant::now() };
        while store.raft.role() != Role::Leader {
            store.raft.tick();
        }
        store.settle()?;
        // The clock was ahead once. Waits and leases go by the time of the engine, which has stood still since the last
        // write, and would do so again after this process.
        if store.now() == store.engine.clock() {
            let passed = last_write.and_then(|at| at.elapsed().ok()).unwrap_or_default();
            let now = store.engine.clock().saturating_add(passed.as_millis() as Millis);
            store.commit_at(now, 0, 0, Command::Tick)?;
        }
        Ok(store)
    }

    fn now(&mut self) -> Millis {
        let wall = SystemTime::UNIX_EPOCH.elapsed().map_or(0, |d| d.as_millis() as Millis);
        self.clock.now(wall, self.opened.elapsed().as_millis() as Millis, self.engine.clock())
    }

    fn until_deadline(&mut self) -> Duration {
        let at = self.engine.next_deadline().unwrap_or(Millis::MAX);
        Duration::from_millis(at.saturating_sub(self.now()).min(3_600_000))
    }

    fn handle(&mut self, request: Request) -> storage::Result<Answer> {
        // A sleeping machine does not wake up for a timer. A query must not show a lease that ran out meanwhile.
        if self.until_deadline().is_zero() {
            self.commit(0, 0, Command::Tick)?;
        }
        Ok(match request {
            Request::Apply { client, seq, cmd } => Answer::Reply(self.commit(client, seq, cmd)?),
            Request::Query(query) => Answer::Query(self.engine.query(&query)),
            #[cfg(test)]
            Request::Sleep(ms) => {
                let awake = self.now() + ms;
                Answer::Reply(self.commit_at(awake, 0, 0, Command::Tick)?)
            }
            Request::OpenRuns => {
                let mut open: Vec<Run> = self.engine.runs().filter(|r| r.ended_at.is_none()).cloned().collect();
                open.reverse();
                Answer::Runs(open)
            }
        })
    }

    fn commit(&mut self, client: ClientId, seq: u64, cmd: Command) -> storage::Result<Reply> {
        let now = self.now();
        self.commit_at(now, client, seq, cmd)
    }

    fn commit_at(&mut self, now: Millis, client: ClientId, seq: u64, cmd: Command) -> storage::Result<Reply> {
        let env = Envelope { client, seq, now, cmd };
        self.raft.propose(env).map_err(|_| storage::Error::Misuse("the only voter does not lead"))?;
        let reply = self.settle()?.ok_or(storage::Error::Misuse("the only voter did not commit"))?;
        if self.raft.applied() - self.raft.first_index() >= COMPACT_AFTER {
            self.compact()?;
        }
        Ok(reply)
    }

    /// Does what Raft asks for until it asks for nothing more. Returns the last reply.
    fn settle(&mut self) -> storage::Result<Option<Reply>> {
        let mut last = None;
        while self.raft.has_ready() {
            let ready = self.raft.ready();
            if let Some(writes) = ready.writes() {
                self.storage.save(writes)?;
            }
            for entry in &ready.written().committed {
                if let Payload::Cmd(env) = &entry.payload {
                    last = Some(self.engine.apply(env));
                }
            }
            self.raft.advance();
        }
        Ok(last)
    }

    fn compact(&mut self) -> storage::Result<()> {
        let last_index = self.raft.applied();
        let Some(last_term) = self.raft.term_at(last_index) else { return Ok(()) };
        let snapshot = Snapshot { last_index, last_term, engine: self.engine.for_snapshot() };
        self.storage.compact(&snapshot)?;
        self.raft.compact(snapshot);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn submit(key: &str) -> Command {
        Command::Submit { key: key.into(), agent: "a".into(), input: String::new(), token_budget: 1 }
    }

    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kin-local-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn the_log_stays_short_and_the_state_whole() {
        let dir = folder("compact");
        let mut store = Store::open(&dir).unwrap();
        for n in 0..COMPACT_AFTER + 10 {
            store.commit(7, n + 1, submit(&format!("k{}", n % 50))).unwrap();
        }
        assert!(store.raft.entries().len() < 20);
        let mut before = store.engine.clone();
        drop(store);
        let store = Store::open(&dir).unwrap();
        // Opening may move the time on, which happens on a fast disk. Nothing else may differ.
        before.apply(&Envelope { client: 0, seq: 0, now: store.engine.clock(), cmd: Command::Tick });
        assert_eq!(store.engine.digest(), before.digest());
        assert_eq!(store.engine.runs().count(), 50);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn time_goes_on_after_a_clock_that_was_far_ahead() {
        let dir = folder("clock");
        let mut store = Store::open(&dir).unwrap();
        let ahead = store.now() + 1_000_000_000;
        store.commit_at(ahead, 0, 0, Command::Tick).unwrap();
        drop(store);
        let mut store = Store::open(&dir).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        assert!(store.now() >= ahead + 20);
        drop(store);

        // Nobody has the store open for a quarter of an hour, twice. That time counts too.
        const QUARTER: Millis = 900_000;
        let written_ago = |ago: i64| {
            let log = fs::read_dir(&dir).unwrap().map(|e| e.unwrap().path());
            let log = log.filter(|p| p.extension().is_some_and(|e| e == "log")).max().unwrap();
            let by = Duration::from_millis(ago.unsigned_abs());
            let time = if ago < 0 { SystemTime::now() + by } else { SystemTime::now() - by };
            File::options().write(true).open(log).unwrap().set_modified(time).unwrap();
        };
        for quarters in 1..=2 {
            written_ago(QUARTER as i64);
            let store = Store::open(&dir).unwrap();
            let passed = store.engine.clock() - ahead;
            assert!((quarters * QUARTER..quarters * QUARTER + 60_000).contains(&passed), "{passed}");
        }
        // Written while the clock was ahead, so nobody knows how long ago that was.
        written_ago(-1_000_000);
        let passed = Store::open(&dir).unwrap().engine.clock() - ahead;
        assert!(passed < 2 * QUARTER + 60_000, "{passed}");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn only_a_folder_that_is_ours_alone_is_our_own() {
        let shared = folder("own");
        let (login, own) = (shared.join("login"), shared.join(format!("kintsugi-{}", geteuid())));
        let rights = |dir: &Path, mode| fs::set_permissions(dir, fs::Permissions::from_mode(mode)).unwrap();
        fs::create_dir_all(&login).unwrap();
        rights(&login, 0o700);
        for _ in 0..2 {
            assert_eq!(own_folder_in(Some(login.clone()), &shared), Some(login.join("kintsugi")));
            assert_eq!(own_folder_in(None, &shared), Some(own.clone()));
        }
        assert_eq!([&own, &login.join("kintsugi")].map(|dir| fs::metadata(dir).unwrap().mode() & 0o777), [0o700; 2]);
        // Of another user, not a whole path, not there, or open to others.
        rights(&login, 0o777);
        let others = if geteuid().is_root() { "/nowhere" } else { "/" };
        for login in [others.into(), "login".into(), shared.join("none"), login] {
            assert_eq!(own_folder_in(Some(login), &shared), Some(own.clone()));
        }

        rights(&own, 0o770);
        assert_eq!(own_folder_in(None, &shared), None);
        fs::remove_dir(&own).unwrap();
        std::os::unix::fs::symlink(shared.join("login/kintsugi"), &own).unwrap();
        assert_eq!(own_folder_in(None, &shared), None);
        fs::remove_file(&own).unwrap();
        fs::write(&own, "").unwrap();
        assert_eq!(own_folder_in(None, &shared), None);
        fs::remove_dir_all(shared).unwrap();
    }

    #[test]
    fn nobody_else_can_look_into_the_store() {
        let dir = folder("rights");
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        let rights = |dir: &Path| fs::metadata(dir).unwrap().mode() & 0o777;
        for _ in 0..2 {
            drop(Store::open(&dir.join("store")).unwrap());
            assert_eq!(rights(&dir.join("store")), 0o700);
            // As an earlier version left it.
            fs::set_permissions(dir.join("store"), fs::Permissions::from_mode(0o755)).unwrap();
        }
        assert_eq!(rights(&dir), 0o755, "a folder that was there may be for other things too");
        make_dir(&dir.join("a/b")).unwrap();
        assert_eq!([rights(&dir.join("a")), rights(&dir.join("a/b"))], [0o700, 0o700]);
        fs::remove_dir_all(dir).unwrap();
    }
}
