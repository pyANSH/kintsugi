//! Who is in the cluster, where its files are, and the processes that run on this machine.
use crate::files::{self, SafeFile};
use crate::local::random;
use crate::worker::Provider;
use crate::{Error, Result};
use kintsugi_core::raft::NodeId;
use nix::errno::Errno;
use nix::sys::signal::{kill, Signal};
use nix::unistd::Pid;
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, ErrorKind, Read, Write};
use std::net::{Ipv4Addr, TcpListener};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// `cluster.json`, the same file for every node, worker and client.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cluster {
    /// Nodes of different clusters refuse to talk to each other.
    pub id: u64,
    pub nodes: Vec<Member>,
    /// `host:port` of the bank and mail office.
    pub ledger: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Member {
    pub id: NodeId,
    /// `host:port` for the other nodes. They prove that they know the token, but nothing is encrypted, and whoever
    /// can change what is on the network can rewrite the log. So a node wants to be told that it may open this port to
    /// other machines.
    pub peer: String,
    /// `host:port` for everybody else.
    pub http: String,
}

impl Cluster {
    /// On this machine only. Ports count up from `base`: the ledger, then two for each node.
    pub fn local(nodes: u8, base: u16) -> Result<Cluster> {
        if base == 0 {
            return Err("ports start at 1".into());
        }
        if !matches!(nodes, 1 | 3 | 5 | 7) {
            return Err("a cluster has 1, 3, 5 or 7 nodes".into());
        }
        if base.checked_add(2 * u16::from(nodes)).is_none() {
            return Err("the ports would go past 65535".into());
        }
        let at = |n: u16| format!("127.0.0.1:{}", base + n);
        let member = |id: u8| Member { id, http: at(2 * u16::from(id) - 1), peer: at(2 * u16::from(id)) };
        Ok(Cluster { id: random()?, nodes: (1..=nodes).map(member).collect(), ledger: at(0) })
    }

    /// What a process that `kin up` starts under this name listens on.
    pub fn addresses(&self, name: &str) -> Vec<&str> {
        if name == "ledger" {
            return vec![&self.ledger];
        }
        let node = self.nodes.iter().find(|m| name == format!("node{}", m.id));
        node.map_or(Vec::new(), |m| vec![&m.http, &m.peer])
    }

    pub fn member(&self, id: NodeId) -> Result<&Member> {
        self.nodes.iter().find(|m| m.id == id).ok_or_else(|| format!("node {id} is not in the cluster").into())
    }
}

/// `count` ports in a row that are free right now, below the range the system hands out by itself.
pub fn free_ports(count: u16) -> Result<u16> {
    for _ in 0..100 {
        let base = 18_000 + (random()? % 12_000) as u16;
        // All held at once, or a port could be counted twice.
        let held: io::Result<Vec<_>> = (0..count).map(|n| TcpListener::bind((Ipv4Addr::LOCALHOST, base + n))).collect();
        if held.is_ok() {
            return Ok(base);
        }
    }
    Err("no free ports".into())
}

/// `Err` if a process of ours could not listen here. Waits a moment for one that is about to go, as after `kill -9`.
pub fn check_free(addresses: &[&str]) -> Result<()> {
    let patience = Instant::now() + Duration::from_secs(2);
    for address in addresses {
        while let Err(e) = TcpListener::bind(address) {
            match e.kind() {
                ErrorKind::AddrInUse if Instant::now() < patience => thread::sleep(Duration::from_millis(20)),
                ErrorKind::AddrInUse => return Err(format!("{address} is in use by another program").into()),
                _ => return Err(format!("{address}: {e}").into()),
            }
        }
    }
    Ok(())
}

/// This very program, also after its file was replaced or deleted, as an upgrade does.
pub fn own_binary() -> io::Result<PathBuf> {
    let path = std::env::current_exe()?;
    // Linux finds the program by what is running here, whatever has become of its name.
    Ok(if path.exists() { path } else { "/proc/self/exe".into() })
}

/// The secret that makes a process a part of the cluster. It is never sent anywhere, see [`crate::proof`]. The first
/// process to ask creates it.
pub fn token(path: &Path) -> Result<String> {
    if !path.exists() {
        let draft = path.with_extension(format!("{:016x}", random()?));
        let mut file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&draft)?;
        write!(file, "{:016x}{:016x}", random()?, random()?)?;
        file.sync_all()?;
        // Appears complete or not at all, and never replaces one that somebody already uses.
        let linked = fs::hard_link(&draft, path);
        fs::remove_file(&draft)?;
        linked.or_else(|e| if e.kind() == ErrorKind::AlreadyExists { Ok(()) } else { Err(e) })?;
    }
    match fs::read_to_string(path)?.trim() {
        "" => Err(format!("{} is empty", path.display()).into()),
        token => Ok(token.to_owned()),
    }
}

/// `workers.json`: how many workers `kin up` started, and who answers their model steps. The next `kin up` goes on with
/// that unless it is told otherwise.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Crew {
    pub workers: u8,
    pub provider: Provider,
    /// `None`: the default of the provider.
    pub model: Option<String>,
}

/// The folder of a cluster that `kin up` runs on this machine.
#[derive(Clone, Debug)]
pub struct Home(pub PathBuf);

impl Home {
    pub fn config(&self) -> PathBuf {
        self.0.join("cluster.json")
    }
    pub fn token(&self) -> PathBuf {
        self.0.join("token")
    }
    pub fn ledger(&self) -> PathBuf {
        self.0.join("ledger.txt")
    }
    pub fn node(&self, id: NodeId) -> PathBuf {
        self.0.join(format!("node{id}"))
    }
    pub fn log(&self, name: &str) -> PathBuf {
        self.0.join(format!("{name}.log"))
    }
    pub fn pid(&self, name: &str) -> PathBuf {
        self.0.join(format!("{name}.pid"))
    }

    pub fn load(&self) -> Result<Cluster> {
        read_config(&self.config())
    }

    pub fn save(&self, cluster: &Cluster) -> Result<()> {
        self.replace(&self.config(), cluster)
    }

    /// `None`: no `kin up` has got as far as its workers.
    pub fn crew(&self) -> Result<Option<Crew>> {
        let path = self.0.join("workers.json");
        match fs::read(&path) {
            Ok(text) => Ok(serde_json::from_slice(&text).map_err(|e| format!("{}: {e}", path.display()))?),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("{}: {e}", path.display()).into()),
        }
    }

    pub fn save_crew(&self, crew: &Crew) -> Result<()> {
        self.replace(&self.0.join("workers.json"), crew)
    }

    /// Durable, and never half of it: without its id the data of a cluster is worth nothing. For the owner only,
    /// like everything here.
    fn replace(&self, path: &Path, value: &impl Serialize) -> Result<()> {
        files::promise(|| {
            let draft = path.with_extension(format!("json.{:016x}", random()?));
            let mut file = SafeFile::open(OpenOptions::new().write(true).create_new(true).mode(0o600), &draft)?;
            file.write_all(&serde_json::to_vec_pretty(value)?)?;
            file.sync_all()?;
            file.rename(path)?;
            Ok(files::sync_dir(&self.0)?)
        })
    }

    /// The file `complete` says that every node has its data folder. If it got lost, a lost disk could pass for a new
    /// one at the next `kin up`.
    pub fn is_complete(&self) -> bool {
        self.0.join("complete").exists()
    }

    pub fn set_complete(&self) -> io::Result<()> {
        files::promise(|| {
            SafeFile::create(&self.0.join("complete"))?.sync_all()?;
            files::sync_dir(&self.0)
        })
    }

    /// Waits until nobody else starts or stops processes here. The folder has to exist.
    pub fn lock(&self) -> Result<Locked<'_>> {
        let file = self.lock_file()?;
        if let Err(TryLockError::WouldBlock) = file.try_lock() {
            eprintln!("waiting for another `kin up` or `kin down` in {}", self.0.display());
            file.lock()?;
        }
        Ok(Locked { home: self, _file: file })
    }

    /// `None`: somebody else is at it.
    pub fn try_lock(&self) -> Result<Option<Locked<'_>>> {
        let file = self.lock_file()?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Locked { home: self, _file: file })),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(e)) => Err(e.into()),
        }
    }

    fn lock_file(&self) -> io::Result<File> {
        OpenOptions::new().create(true).append(true).open(self.0.join("lock"))
    }

    /// The nodes, the workers and the ledger that have a pid file here, and the process behind it if it lives. Pid
    /// files of anybody else are not looked at. `Err` if one of them runs where nobody can see it from here.
    pub fn processes(&self) -> Result<Vec<(String, Option<u32>)>> {
        let mut found = Vec::new();
        if !self.config().exists() {
            return Ok(found);
        }
        for entry in fs::read_dir(&self.0)? {
            let file = entry?.file_name();
            let Some(name) = file.to_str().and_then(|f| f.strip_suffix(".pid")).filter(|n| is_ours(n)) else {
                continue;
            };
            match PidFile::look(&self.pid(name))? {
                Holder::Nobody => found.push((name.to_owned(), None)),
                Holder::Process(process) => found.push((name.to_owned(), Some(process.pid))),
                Holder::NoFile | Holder::Stranger => {}
                Holder::Elsewhere => return Err(elsewhere(name)),
            }
        }
        found.sort();
        Ok(found)
    }

    /// Sends a signal to the process that was started here under this name, and to no other. False: it is gone.
    pub fn signal(&self, name: &str, sig: Signal) -> Result<bool> {
        let path = self.pid(name);
        if !path.exists() {
            return Err(format!("`kin up` did not start {name} here, so it is left alone").into());
        }
        match PidFile::look(&path)? {
            Holder::Process(process) => process.signal(sig),
            Holder::Elsewhere => Err(elsewhere(name)),
            Holder::NoFile | Holder::Nobody | Holder::Stranger => Ok(false),
        }
    }

    /// The last thing a process of ours wrote before it gave up.
    pub fn last_words(&self, name: &str) -> String {
        let text = fs::read_to_string(self.log(name)).unwrap_or_default();
        text.lines().last().unwrap_or("nothing in its log").to_owned()
    }
}

fn elsewhere(name: &str) -> Error {
    format!("{name} runs in another container or on another machine. Only `kin` there can stop it").into()
}

/// The names under which `kin up` starts processes.
fn is_ours(name: &str) -> bool {
    let numbered = name.strip_prefix("node").or(name.strip_prefix("worker"));
    name == "ledger" || numbered.is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// A folder in which nobody else starts or stops processes now. Two at once would lose track of some of them.
pub struct Locked<'a> {
    home: &'a Home,
    _file: File,
}

impl Locked<'_> {
    /// Starts `kin <args>` for this folder, so that it outlives this process. When this returns, its pid file is in
    /// place or it has ended.
    pub fn launch(&self, name: &str, args: &[String]) -> Result<Child> {
        let path = self.home.pid(name);
        let log = OpenOptions::new().create(true).append(true).open(self.home.log(name))?;
        loop {
            match PidFile::look(&path)? {
                Holder::NoFile | Holder::Nobody => {}
                // The caller found nobody, and nobody else starts anything here now. So this one comes from a `kin up`
                // that was killed just then, and who knows what it was told.
                Holder::Process(_) => drop(self.stop(name)?),
                Holder::Elsewhere => return Err(elsewhere(name)),
                Holder::Stranger => return Err(format!("{} belongs to another program", path.display()).into()),
            }
            let mut child = Command::new(own_binary()?)
                .arg("--home")
                .arg(&self.home.0)
                .args(args)
                .arg("--pid-file")
                .arg(&path)
                .stdin(Stdio::null())
                .stdout(log.try_clone()?)
                .stderr(log.try_clone()?)
                .process_group(0)
                .spawn()?;
            loop {
                match PidFile::look(&path)? {
                    Holder::Process(process) if process.pid == child.id() => return Ok(child),
                    // As above, and it was quicker. Without the file ours has not done anything yet.
                    Holder::Process(_) => break,
                    _ if child.try_wait()?.is_some() => return Ok(child),
                    _ => thread::sleep(Duration::from_millis(1)),
                }
            }
            child.kill()?;
            child.wait()?;
        }
    }

    /// Ends the process behind this pid file, politely at first.
    pub fn stop(&self, name: &str) -> Result<bool> {
        let path = self.home.pid(name);
        let holder = PidFile::look(&path)?;
        if let Holder::Process(process) = holder {
            process.signal(Signal::SIGTERM)?;
            process.signal(Signal::SIGCONT)?; // a frozen process cannot hear the first one
            let patience = Instant::now() + Duration::from_secs(5);
            while PidFile::look(&path)? == holder {
                if Instant::now() > patience {
                    process.signal(Signal::SIGKILL)?;
                }
                thread::sleep(Duration::from_millis(20));
            }
        }
        if matches!(holder, Holder::Nobody | Holder::Process(_)) {
            PidFile::discard(&path)?;
        }
        Ok(matches!(holder, Holder::Process(_)))
    }
}

pub fn read_config(path: &Path) -> Result<Cluster> {
    let text = fs::read(path).map_err(|e| format!("{}: {e}. `kin up` creates it", path.display()))?;
    Ok(serde_json::from_slice(&text).map_err(|e| format!("{}: {e}", path.display()))?)
}

/// To a process that may be gone already.
pub fn signal(pid: u32, signal: Signal) -> Result<()> {
    match kill(Pid::from_raw(i32::try_from(pid)?), signal) {
        Ok(()) | Err(Errno::ESRCH) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// What the system says about a process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Vitality {
    /// Ticks from the start of the machine to the start of the process. With the pid, this names a process for good.
    pub born: u64,
    /// Stopped by SIGSTOP.
    pub frozen: bool,
}

/// `None` if there is no such process, or no `/proc`.
pub fn vitality(pid: u32) -> Option<Vitality> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The name of the program comes second, in brackets, and may hold anything.
    let fields: Vec<_> = stat.rsplit_once(')')?.1.split_whitespace().collect();
    Some(Vitality { frozen: *fields.first()? == "T", born: fields.get(19)?.parse().ok()? })
}

/// A pid is given to somebody else some day, a pid and a start time never.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Process {
    pid: u32,
    /// 0 where the system does not say.
    born: u64,
}

impl Process {
    fn lives(self) -> bool {
        vitality(self.pid).map_or(0, |v| v.born) == self.born
    }

    /// False: it is gone.
    fn signal(self, sig: Signal) -> Result<bool> {
        if !self.lives() {
            return Ok(false);
        }
        signal(self.pid, sig)?;
        Ok(true)
    }
}

/// Where a pid means something: in one container, between two starts of one machine.
fn here() -> String {
    let start = fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap_or_default();
    let container = fs::read_link("/proc/self/ns/pid").unwrap_or_default();
    format!("{}/{}", start.trim(), container.display())
}

/// Holds a pid file for as long as the process lives. The lock says that somebody does, since the system drops it with
/// the process. The text says who: pid, start time, and where these two mean anything, each on a line of its own.
pub struct PidFile(#[allow(dead_code)] File);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Holder {
    NoFile,
    /// The process that wrote it is gone.
    Nobody,
    Process(Process),
    /// A `kin` in another container or on another machine. Its pid is that of somebody else here.
    Elsewhere,
    /// Somebody has it locked, and it is not a pid file as `kin` writes it.
    Stranger,
}

impl PidFile {
    pub fn claim(path: &Path) -> Result<PidFile> {
        for attempt in 0.. {
            let mut file = OpenOptions::new().create(true).truncate(false).write(true).open(path)?;
            match file.try_lock() {
                // Otherwise somebody has deleted it since, and nobody would find us through it.
                Ok(()) if is_at(&file, path)? => {
                    let pid = std::process::id();
                    let born = vitality(pid).map_or(0, |v| v.born);
                    file.set_len(0)?;
                    file.write_all(format!("{pid}\n{born}\n{}\n", here()).as_bytes())?;
                    return Ok(PidFile(file));
                }
                Ok(()) => {}
                // `look` may have it for a moment.
                Err(TryLockError::WouldBlock) if attempt < 50 => thread::sleep(Duration::from_millis(10)),
                Err(TryLockError::WouldBlock) => break,
                Err(TryLockError::Error(e)) => return Err(e.into()),
            }
        }
        Err(format!("{}: already running", path.display()).into())
    }

    /// Deletes the file, unless somebody holds it.
    fn discard(path: &Path) -> Result<()> {
        for _ in 0..50 {
            let file = match File::open(path) {
                Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
                file => file?,
            };
            match file.try_lock() {
                Ok(()) if is_at(&file, path)? => return Ok(fs::remove_file(path)?),
                Ok(()) => {}
                Err(TryLockError::WouldBlock) => thread::sleep(Duration::from_millis(1)),
                Err(TryLockError::Error(e)) => return Err(e.into()),
            }
        }
        Ok(())
    }

    fn look(path: &Path) -> Result<Holder> {
        let mut holder = Holder::Stranger;
        for _ in 0..100 {
            let mut file = match File::open(path) {
                Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Holder::NoFile),
                file => file?,
            };
            match file.try_lock_shared() {
                Ok(()) => return Ok(Holder::Nobody),
                Err(TryLockError::WouldBlock) => {}
                Err(TryLockError::Error(e)) => return Err(e.into()),
            }
            let mut text = Vec::new();
            file.read_to_end(&mut text)?;
            holder = Holder::named_in(&text);
            if let Holder::Process(_) = holder {
                break;
            }
            // It may be starting this very moment. Then there is nothing yet, or what its predecessor wrote.
            thread::sleep(Duration::from_millis(1));
        }
        Ok(holder)
    }
}

impl Holder {
    /// Whom the text of a locked pid file means.
    fn named_in(text: &[u8]) -> Holder {
        let lines = std::str::from_utf8(text).ok().and_then(|t| t.strip_suffix('\n'));
        let lines: Vec<_> = lines.unwrap_or_default().split('\n').collect();
        let [pid, born, place] = lines[..] else { return Holder::Stranger };
        let (Ok(pid), Ok(born)) = (pid.parse(), born.parse()) else { return Holder::Stranger };
        let process = Process { pid, born };
        match place == here() {
            true if process.lives() => Holder::Process(process),
            true => Holder::Stranger,
            false => Holder::Elsewhere,
        }
    }
}

/// Whether this is the file that has this name now.
fn is_at(file: &File, path: &Path) -> io::Result<bool> {
    let ours = file.metadata()?;
    match fs::metadata(path) {
        Ok(there) => Ok((ours.dev(), ours.ino()) == (there.dev(), there.ino())),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(name: &str) -> PathBuf {
        let folder = std::env::temp_dir().join(format!("kin-{name}-{:016x}", random().unwrap()));
        fs::create_dir(&folder).unwrap();
        folder
    }

    /// `kin up` clears a stale file away at the very moment in which a process has opened it to lock it.
    #[test]
    fn whoever_claims_a_pid_file_can_be_found_by_it() {
        let folder = folder("claim");
        let path = folder.join("worker1.pid");
        let stale = File::create(&path).unwrap();
        stale.lock().unwrap();
        thread::scope(|s| {
            let claimed = s.spawn(|| PidFile::claim(&path).unwrap());
            thread::sleep(Duration::from_millis(50));
            fs::remove_file(&path).unwrap();
            drop(stale);
            let _file = claimed.join().unwrap();
            let holder = PidFile::look(&path).unwrap();
            assert!(matches!(holder, Holder::Process(p) if p.pid == std::process::id()), "{holder:?}");
            PidFile::discard(&path).unwrap();
            assert!(path.exists(), "somebody holds it");
        });
        PidFile::discard(&path).unwrap();
        assert!(!path.exists());
        fs::remove_dir(folder).unwrap();
    }

    #[test]
    fn a_pid_that_belongs_to_somebody_else_now_is_left_alone() {
        let mut stranger = Command::new("sleep").arg("60").spawn().unwrap();
        let pid = stranger.id();
        let process = Process { pid, born: vitality(pid).unwrap().born };
        assert!(!Process { born: process.born - 1, ..process }.signal(Signal::SIGKILL).unwrap());
        thread::sleep(Duration::from_millis(50));
        assert!(stranger.try_wait().unwrap().is_none(), "killed a stranger");
        assert!(process.signal(Signal::SIGSTOP).unwrap());
        let patience = Instant::now() + Duration::from_secs(5);
        while !vitality(pid).unwrap().frozen {
            assert!(Instant::now() < patience, "it does not stop");
        }
        assert!(process.signal(Signal::SIGKILL).unwrap());
        stranger.wait().unwrap();
        assert!(vitality(pid).is_none());
    }
}
