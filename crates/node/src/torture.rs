//! `kin torture`: a cluster of real processes in a temporary folder, real load, and somebody who kills and
//! freezes them at random. Afterwards everything heals, and the ledger's file is compared line by line with the
//! journals of the submitted runs.
//!
//! The audit reads the file by itself and works out from the journals what must be in it. With the workers it
//! shares only the types of what the steps and the ledger say, and the name of an [`Escrow`]. The seed fixes the load
//! and the plan of the faults, but not how the processes interleave, so a failure may need several attempts to come
//! back. What `kill -9` cannot show is what a power cut does to the disk, or a network that splits; that is the
//! simulator's part.
use crate::client::Client;
use crate::cluster::{free_ports, own_binary, signal, token, Cluster, Home};
use crate::crc::crc32c;
use crate::ledger::{Event, Line, Mail, Transfer};
use crate::local::random;
use crate::server::Status;
use crate::worker::Escrow;
use crate::Result;
use kintsugi_core::engine::{Reply, Run, RunId, RunStatus, Stats, StepRecord, StepState};
use kintsugi_core::rng::Rng;
use kintsugi_sim::agents::{self, APPROVAL_SIGNAL, TOKEN_BUDGET};
use kintsugi_sim::services::{self, Letter, Payment, Receipt, Release};
use nix::sys::signal::Signal;
use serde::de::DeserializeOwned;
use std::collections::BTreeMap;
use std::fmt::{self, Display};
use std::fs::{self, File};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::process::{Child, Command};
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};

const LEASE_MS: u64 = 2_000;
/// The ledger acts at once and answers up to this much later, so that many are killed in between.
const LEDGER_SLOW_MS: u64 = 400;
/// Often enough that snapshots are taken, installed and recovered from all the time.
const SNAPSHOT_EVERY: u64 = 300;
/// How long everything may take to finish once the faults have stopped.
const RECOVERY: Duration = Duration::from_secs(120);

pub struct Options {
    pub minutes: f64,
    pub seed: u64,
    pub nodes: u8,
    pub workers: u8,
    pub clients: u8,
    /// Leave the folder behind. It stays anyway if something is wrong.
    pub keep: bool,
    /// Tell the ledger not to deduplicate. The audit must then fail.
    pub forget_keys: bool,
}

pub async fn main(opts: Options) -> Result<Report> {
    let home = Home(std::env::temp_dir().join(format!("kin-torture-{:08x}", random()? as u32)));
    fs::create_dir(&home.0)?;
    let cluster = Cluster::local(opts.nodes, free_ports(2 * u16::from(opts.nodes) + 1)?)?;
    home.save(&cluster)?;
    let client = |token: &str| Client::new(&cluster, token).patience(Duration::from_secs(60));
    let token = token(&home.token())?;

    let mut rng = Rng::new(opts.seed);
    let mut cast = Cast::start(&home, &opts)?;
    client(&token).stats().await.map_err(|e| format!("the cluster did not start: {e}, see {}", home.0.display()))?;

    let stop = Arc::new(AtomicBool::new(false));
    let mut load = JoinSet::new();
    for n in 0..opts.clients {
        load.spawn(submit_and_follow(client(&token), n, rng.split(), stop.clone()));
    }
    let started = Instant::now();
    let mut report = Report { seed: opts.seed, folder: home.0.clone(), ..Report::default() };
    cast.torment(&mut rng, client(&token), Duration::from_secs_f64(opts.minutes * 60.0), &mut report).await?;
    stop.store(true, Relaxed);
    cast.heal()?;

    let mut runs = Vec::new();
    let finished = timeout(RECOVERY, async {
        while let Some(done) = load.join_next().await {
            match done {
                Ok((followed, trouble)) => {
                    runs.extend(followed);
                    report.problems.extend(trouble);
                }
                Err(e) => report.problems.push(format!("a client crashed: {e}")),
            }
        }
    });
    if finished.await.is_err() {
        report.problems.push(format!("runs were still open {} s after the last fault", RECOVERY.as_secs()));
    }
    report.took = started.elapsed();
    report.count(&runs);
    let complete = report.problems.is_empty();
    if complete {
        match agreement(client(&token), &cluster).await {
            Ok(stats) => report.stats = stats,
            Err(why) => report.problems.push(why),
        }
        report.problems.extend(still_the_same(client(&token), &runs).await?);
    }
    cast.look_for_the_dead(&mut report.problems)?;
    cast.end().await?;

    if complete {
        let audit = audit(&fs::read(home.ledger())?, &runs);
        report.lines = audit.lines;
        report.effects = audit.effects;
        report.moved_cents = audit.moved_cents;
        report.problems.extend(audit.problems);
    } else {
        // Without all journals every other line would look like a stranger.
        report.problems.push("the ledger was not audited, because not all runs could be followed to their end".into());
    }
    report.kept = opts.keep || !report.problems.is_empty();
    if !report.kept {
        fs::remove_dir_all(&home.0)?;
    }
    Ok(report)
}

// ------------------------------------------------------------------------------------------------ processes

#[derive(Clone, Copy, PartialEq)]
enum State {
    Up,
    Frozen { until: Instant },
    Down { until: Instant },
}

struct Actor {
    name: String,
    args: Vec<String>,
    child: Child,
    state: State,
}

/// All processes. They die with this struct, and on Linux also when this process is killed.
struct Cast {
    home: Home,
    ledger: usize,
    nodes: Vec<usize>,
    workers: Vec<usize>,
    actors: Vec<Actor>,
}

impl Cast {
    fn start(home: &Home, opts: &Options) -> Result<Cast> {
        let mut cast = Cast { home: home.clone(), ledger: 0, nodes: vec![], workers: vec![], actors: vec![] };
        let mut ledger = vec!["ledger".to_owned(), format!("--slow-ms={LEDGER_SLOW_MS}")];
        ledger.extend(opts.forget_keys.then(|| "--forget-keys".to_owned()));
        cast.ledger = cast.add("ledger".to_owned(), ledger, &[])?;
        for id in 1..=opts.nodes {
            let args = vec!["node".to_owned(), id.to_string(), format!("--snapshot-every={SNAPSHOT_EVERY}")];
            let i = cast.add(format!("node{id}"), args, &["--init"])?;
            cast.nodes.push(i);
        }
        for id in 1..=opts.workers {
            let args = vec!["worker".to_owned(), id.to_string(), format!("--lease-ms={LEASE_MS}")];
            let i = cast.add(format!("worker{id}"), args, &[])?;
            cast.workers.push(i);
        }
        Ok(cast)
    }

    fn add(&mut self, name: String, args: Vec<String>, first_time: &[&str]) -> Result<usize> {
        let child = spawn(&self.home, &name, &args, first_time)?;
        self.actors.push(Actor { name, args, child, state: State::Up });
        Ok(self.actors.len() - 1)
    }

    /// Hits somebody every now and then until the time is up.
    async fn torment(&mut self, rng: &mut Rng, client: Client, time: Duration, report: &mut Report) -> Result<()> {
        let end = Instant::now() + time;
        let mut next = Instant::now() + Duration::from_secs(1);
        while Instant::now() < end {
            sleep(Duration::from_millis(50)).await;
            self.look_for_the_dead(&mut report.problems)?;
            if !report.problems.is_empty() {
                return Ok(());
            }
            self.revive(Instant::now())?;
            if Instant::now() < next {
                continue;
            }
            next = Instant::now() + Duration::from_millis(rng.range(200, 1_200));
            let (group, freeze) = match rng.range(0, 100) {
                0..=44 => (&self.nodes, false),
                45..=54 => (&self.nodes, true),
                55..=79 => (&self.workers, false),
                80..=94 => (&self.workers, true),
                _ => (&vec![self.ledger], false),
            };
            let mut victim = group[rng.range(0, group.len() as u64) as usize];
            let is_node = self.nodes.contains(&victim);
            if is_node && rng.chance(400_000) {
                victim = self.leader(&client).await.unwrap_or(victim);
            }
            let actor = &mut self.actors[victim];
            if actor.state != State::Up {
                continue;
            }
            let pid = actor.child.id().ok_or("a process without an id")?;
            // Long enough for a lease to run out and somebody else to carry on.
            let until = Instant::now() + Duration::from_millis(rng.range(100, 2 * LEASE_MS));
            if freeze {
                signal(pid, Signal::SIGSTOP)?;
                actor.state = State::Frozen { until: until + Duration::from_millis(LEASE_MS) };
                report.frozen += 1;
            } else {
                actor.child.kill().await?; // SIGKILL, and waits for the body
                actor.state = State::Down { until };
                match (is_node, victim == self.ledger) {
                    (true, _) => report.nodes_killed += 1,
                    (_, true) => report.ledger_killed += 1,
                    _ => report.workers_killed += 1,
                }
            }
        }
        Ok(())
    }

    async fn leader(&self, client: &Client) -> Option<usize> {
        for (id, _) in (1..).zip(&self.nodes) {
            if let Ok(Status { leader: Some(leader), .. }) = client.status(id, Duration::from_millis(100)).await {
                return self.nodes.get(usize::from(leader) - 1).copied();
            }
        }
        None
    }

    /// Brings back whoever's time has come.
    fn revive(&mut self, now: Instant) -> Result<()> {
        for actor in &mut self.actors {
            match actor.state {
                State::Frozen { until } if until <= now => {
                    signal(actor.child.id().ok_or("a process without an id")?, Signal::SIGCONT)?
                }
                State::Down { until } if until <= now => {
                    actor.child = spawn(&self.home, &actor.name, &actor.args, &[])?
                }
                _ => continue,
            }
            actor.state = State::Up;
        }
        Ok(())
    }

    fn heal(&mut self) -> Result<()> {
        self.revive(Instant::now() + Duration::from_secs(3600))
    }

    /// A process that ends without our doing is a bug, whatever the audit says.
    fn look_for_the_dead(&mut self, problems: &mut Vec<String>) -> Result<()> {
        for actor in self.actors.iter_mut().filter(|a| a.state == State::Up) {
            if let Some(status) = actor.child.try_wait()? {
                let log = fs::read_to_string(self.home.log(&actor.name)).unwrap_or_default();
                let last = log.lines().last().unwrap_or("nothing in its log");
                problems.push(format!("{} ended by itself, {status}: {last}", actor.name));
            }
        }
        Ok(())
    }

    async fn end(mut self) -> Result<()> {
        for actor in &mut self.actors {
            actor.child.kill().await?;
        }
        Ok(())
    }
}

fn spawn(home: &Home, name: &str, args: &[String], extra: &[&str]) -> Result<Child> {
    let log = File::options().create(true).append(true).open(home.log(name))?;
    let mut command = Command::new(own_binary()?);
    command.arg("--home").arg(&home.0).args(args).args(extra);
    command.arg(format!("--parent={}", std::process::id()));
    command.stdin(Stdio::null()).stdout(log.try_clone()?).stderr(log).kill_on_drop(true);
    Ok(command.spawn()?)
}

/// For a process that `spawn` started: sees to it that it does not outlive the parent, not even frozen.
pub fn die_with(parent: u32) -> Result<()> {
    #[cfg(target_os = "linux")]
    nix::sys::prctl::set_pdeathsig(Signal::SIGKILL)?;
    if nix::unistd::getppid().as_raw() != i32::try_from(parent)? {
        return Err("the process that started this one is gone".into());
    }
    Ok(())
}

// ----------------------------------------------------------------------------------------------------- load

/// Submits one run after another and stays with each until it is over. Returns the finished runs, and what was
/// wrong if it had to stop.
async fn submit_and_follow(
    mut client: Client,
    n: u8,
    mut rng: Rng,
    stop: Arc<AtomicBool>,
) -> (Vec<Run>, Option<String>) {
    let mut done = Vec::new();
    for i in 0.. {
        if stop.load(Relaxed) {
            break;
        }
        match one_run(&mut client, &format!("load-{n}-{i}"), &mut rng).await {
            Ok(run) => done.push(run),
            Err(e) => return (done, Some(format!("client {n}: {e}"))),
        }
    }
    (done, None)
}

async fn one_run(client: &mut Client, key: &str, rng: &mut Rng) -> Result<Run> {
    let (agent, input) = agents::sample(rng);
    let (id, existing) = client.submit(key, agent, &input, TOKEN_BUDGET).await?;
    if existing {
        return Err(format!("{key} was there before it was submitted").into());
    }
    if rng.chance(200_000) && client.submit(key, agent, &input, TOKEN_BUDGET).await? != (id, true) {
        return Err(format!("{key} was submitted twice and became two runs").into());
    }
    let mut approved = false;
    loop {
        let run = client.run_by_key(key).await?.ok_or_else(|| format!("{key} was acknowledged and is gone"))?;
        if run.id != id {
            return Err(format!("{key} was run {id} and is now run {}", run.id).into());
        }
        if is_over(&run) {
            return Ok(run);
        }
        let asks = matches!(run.journal.last().map(|s| &s.state),
            Some(StepState::AwaitingSignal { name, .. }) if name == APPROVAL_SIGNAL);
        if asks && !approved {
            let answer = if rng.chance(800_000) { "yes" } else { "no" };
            approved = client.signal(id, APPROVAL_SIGNAL, answer).await? == Reply::Ok;
        }
        sleep(Duration::from_millis(rng.range(50, 200))).await;
    }
}

fn is_over(run: &Run) -> bool {
    matches!(run.status, RunStatus::Done(_) | RunStatus::Cancelled(_))
}

/// All nodes are at the same place in the log, in the same state, with nothing left to do.
async fn agreement(mut client: Client, cluster: &Cluster) -> Result<Stats, String> {
    let deadline = Instant::now() + RECOVERY;
    loop {
        let stats = client.stats().await.map_err(|e| e.to_string())?;
        let open = stats.ready + stats.leased + stats.waiting + stats.paused;
        let mut states = Vec::new();
        for node in &cluster.nodes {
            let status = client.fingerprint(node.id, Duration::from_secs(5)).await;
            states.push(status.map(|s| (s.node.applied, s.node.digest)).map_err(|e| e.to_string()));
        }
        if open == 0 && states[0].is_ok() && states.iter().all(|s| *s == states[0]) {
            return Ok(stats);
        }
        if Instant::now() > deadline {
            return Err(format!("the nodes did not come to rest: {open} open runs, states {states:?}"));
        }
        sleep(Duration::from_millis(100)).await;
    }
}

/// What was over stays exactly as it was. Old runs are dropped by design, changed ones are not.
async fn still_the_same(mut client: Client, runs: &[Run]) -> Result<Vec<String>> {
    let now: BTreeMap<RunId, Run> = client.runs(10_000).await?.into_iter().map(|r| (r.id, r)).collect();
    let mut problems = Vec::new();
    for run in runs {
        if now.get(&run.id).is_some_and(|n| n != run) {
            problems.push(format!("run {} changed after it was over", run.id));
        }
    }
    let strangers = now.values().filter(|r| r.parent.is_none() && runs.iter().all(|known| known.id != r.id));
    problems.extend(strangers.map(|r| format!("run {} ({}) was never submitted", r.id, r.key)));
    Ok(problems)
}

// ---------------------------------------------------------------------------------------------------- audit

#[derive(Debug, Default)]
pub struct Audit {
    pub lines: usize,
    /// Transfers and mails that have exactly one step to account for them.
    pub effects: usize,
    pub moved_cents: u64,
    pub problems: Vec<String>,
}

/// Compares the text of a ledger file with the journals of all runs that could have written to it. Every effect
/// needs a finished step that says so, and every such step needs its effects, once, with the same amounts.
pub fn audit(ledger: &[u8], runs: &[Run]) -> Audit {
    let mut audit = Audit::default();
    let mut transfers: BTreeMap<String, Vec<(Transfer, String)>> = BTreeMap::new();
    let mut mails: BTreeMap<String, Vec<(Mail, String)>> = BTreeMap::new();
    let mut opened: BTreeMap<String, u64> = BTreeMap::new();
    let mut balances: BTreeMap<String, u64> = BTreeMap::new();

    for (n, text) in (1..).zip(ledger.split_inclusive(|&b| b == b'\n')) {
        let Some(line) = read_line(text).filter(|line| line.seq == n) else {
            audit.problems.push(format!("ledger line {n} is damaged"));
            return audit;
        };
        audit.lines += 1;
        match line.event {
            Event::Opened(o) => {
                *balances.entry(o.account.clone()).or_default() += o.cents;
                if opened.insert(o.account.clone(), o.cents).is_some() {
                    audit.problems.push(format!("line {n}: account {} was opened twice", o.account));
                }
            }
            Event::Transfer { order, result: Ok(id) } => {
                let from = balances.entry(order.from.clone()).or_default();
                match from.checked_sub(order.cents) {
                    Some(rest) => *from = rest,
                    None => audit.problems.push(format!("line {n}: {} pays more than it has", order.from)),
                }
                *balances.entry(order.to.clone()).or_default() += order.cents;
                audit.moved_cents += order.cents;
                transfers.entry(order.key.clone()).or_default().push((order, id));
            }
            Event::Mailed(mail) => mails.entry(mail.key.clone()).or_default().push((mail, format!("m{n}"))),
            Event::Transfer { result: Err(_), .. } | Event::Fenced(_) => {}
        }
    }

    // What the accounts must hold if the journals tell the truth.
    let mut due: BTreeMap<String, i128> = opened.iter().map(|(a, c)| (a.clone(), i128::from(*c))).collect();
    for run in runs {
        if !is_over(run) {
            audit.problems.push(format!("run {} never ended", run.id));
        }
        for step in &run.journal {
            let StepState::Done(Ok(answer)) = &step.state else { continue };
            let Some(wanted) = wanted(run.id, step, answer) else {
                audit.problems.push(format!("run {}: step {} has a journal nobody can read", run.id, step.seq));
                continue;
            };
            for want in wanted {
                let found = match &want {
                    Want::Transfer(order, id) => {
                        *due.entry(order.from.clone()).or_default() -= i128::from(order.cents);
                        *due.entry(order.to.clone()).or_default() += i128::from(order.cents);
                        let found = transfers.remove(&order.key).unwrap_or_default();
                        let same = found.iter().all(|(o, i)| o == order && id.as_ref().is_none_or(|id| id == i));
                        (order.key.clone(), found.len(), same)
                    }
                    Want::Mail { key, to, id } => {
                        let found = mails.remove(key).unwrap_or_default();
                        let same = found.iter().all(|(m, i)| m.to == *to && i == id);
                        (key.clone(), found.len(), same)
                    }
                };
                match found {
                    (_, 1, true) => audit.effects += 1,
                    (key, 0, _) => audit.problems.push(format!("{key}: {} is done, the ledger has nothing", step.name)),
                    (key, 1, _) => audit.problems.push(format!("{key}: {} differs from the ledger", step.name)),
                    (key, n, _) => audit.problems.push(format!("{key}: {} happened {n} times", step.name)),
                }
            }
        }
    }
    for key in transfers.keys().chain(mails.keys()) {
        audit.problems.push(format!("{key}: happened, but no finished step says so"));
    }
    for (account, cents) in &balances {
        let due = due.get(account).copied().unwrap_or(0);
        if due != i128::from(*cents) {
            audit.problems.push(format!("{account} has {cents} cents and should have {due}"));
        }
        if Escrow::parse(account).is_some() && *cents != 0 {
            audit.problems.push(format!("{cents} cents were left in {account}"));
        }
    }
    let (paid_in, there) = [&opened, &balances].map(|a| a.values().map(|&c| u128::from(c)).sum::<u128>()).into();
    if paid_in != there {
        audit.problems.push(format!("{paid_in} cents were paid in and {there} are there"));
    }
    audit
}

fn read_line(text: &[u8]) -> Option<Line> {
    let text = std::str::from_utf8(text).ok()?.strip_suffix('\n')?;
    let (crc, json) = text.split_once(' ')?;
    (u32::from_str_radix(crc, 16).ok()? == crc32c(0, json.as_bytes())).then(|| serde_json::from_str(json).ok())?
}

enum Want {
    /// With the id the ledger gave it, if the journal has that.
    Transfer(Transfer, Option<String>),
    Mail {
        key: String,
        to: String,
        id: String,
    },
}

/// What a finished step must have left in the ledger. `None`: its input or answer cannot be read.
fn wanted(run: RunId, step: &StepRecord, answer: &str) -> Option<Vec<Want>> {
    fn read<T: DeserializeOwned>(text: &str) -> Option<T> {
        serde_json::from_str(text).ok()
    }
    let key = format!("r{run}/s{}", step.seq);
    let transfer = |key: String, from: &str, to: &str, cents, id: Option<String>| {
        Want::Transfer(Transfer { key, from: from.to_owned(), to: to.to_owned(), cents }, id)
    };
    let mut name = step.name.split(':');
    Some(match (name.next()?, name.next()) {
        ("bank", Some("transfer")) => {
            let t: services::Transfer = read(&step.input)?;
            vec![transfer(key, &t.from, &t.to, t.cents, Some(read::<Receipt>(answer)?.id))]
        }
        ("bank", Some("hold")) => {
            let t: services::Transfer = read(&step.input)?;
            let account = read::<Receipt>(answer)?.id;
            let hold = Escrow { key: key.clone(), to: t.to, cents: t.cents, from: t.from };
            Escrow::parse(&account).filter(|e| *e == hold)?;
            vec![transfer(key, &hold.from, &account, hold.cents, None)]
        }
        ("bank", Some("pay")) => {
            let p: Payment = read(&step.input)?;
            let id = Some(read::<Receipt>(answer)?.id);
            let mut all = vec![transfer(format!("{key}/fee"), &p.from, &p.fee_to, p.fee_cents, id)];
            for (i, name) in p.holds.iter().enumerate() {
                let hold = Escrow::parse(name)?;
                all.push(transfer(format!("{key}/{i}"), name, &hold.to, hold.cents, None));
            }
            all
        }
        ("bank", Some("release")) => {
            let name = read::<Release>(&step.input)?.hold;
            let hold = Escrow::parse(&name)?;
            vec![transfer(key, &name, &hold.from, hold.cents, Some(read::<Receipt>(answer)?.id))]
        }
        ("bank", _) => return None,
        ("mail", _) => {
            let id = read::<serde_json::Value>(answer)?["message"].as_str()?.to_owned();
            vec![Want::Mail { key, to: read::<Letter>(&step.input)?.to, id }]
        }
        _ => Vec::new(),
    })
}

// --------------------------------------------------------------------------------------------------- report

#[derive(Debug, Default)]
pub struct Report {
    pub seed: u64,
    pub took: Duration,
    pub runs: usize,
    pub runs_ok: usize,
    /// Money and mail steps that needed more than one attempt: where a runtime without a journal goes wrong.
    pub retried: usize,
    pub nodes_killed: u32,
    pub workers_killed: u32,
    pub ledger_killed: u32,
    pub frozen: u32,
    pub stats: Stats,
    pub lines: usize,
    pub effects: usize,
    pub moved_cents: u64,
    pub folder: PathBuf,
    pub kept: bool,
    /// Empty: passed.
    pub problems: Vec<String>,
}

impl Report {
    fn count(&mut self, runs: &[Run]) {
        self.runs = runs.len();
        self.runs_ok = runs.iter().filter(|r| matches!(r.status, RunStatus::Done(Ok(_)))).count();
        let risky = |s: &&StepRecord| s.attempts > 1 && (s.name.starts_with("bank:") || s.name.starts_with("mail:"));
        self.retried = runs.iter().flat_map(|r| &r.journal).filter(risky).count();
    }

    pub fn passed(&self) -> bool {
        self.problems.is_empty()
    }
}

impl Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        const SHOWN: usize = 20;
        let Stats { takeovers, fenced, deduped, .. } = self.stats;
        let failed = self.runs - self.runs_ok;
        writeln!(f, "seed {}, {} s", self.seed, self.took.as_secs())?;
        writeln!(f, "load     {} runs, {} ended well, {failed} ended with an error", self.runs, self.runs_ok)?;
        writeln!(
            f,
            "faults   kill -9: {} nodes, {} workers, {} times the ledger; frozen: {}",
            self.nodes_killed, self.workers_killed, self.ledger_killed, self.frozen
        )?;
        writeln!(f, "engine   {takeovers} takeovers, {fenced} stale requests refused, {deduped} repeats recognised")?;
        writeln!(f, "at risk  {} money and mail steps needed more than one attempt", self.retried)?;
        writeln!(
            f,
            "ledger   {} lines read, {} effects matched one to one, {} moved",
            self.lines,
            self.effects,
            services::money(self.moved_cents)
        )?;
        for problem in self.problems.iter().take(SHOWN) {
            writeln!(f, "WRONG    {problem}")?;
        }
        if self.problems.len() > SHOWN {
            writeln!(f, "WRONG    and {} more", self.problems.len() - SHOWN)?;
        }
        if self.kept {
            writeln!(f, "files    {}", self.folder.display())?;
        }
        if self.problems.is_empty() {
            write!(f, "PASS     nothing lost, nothing twice, no money made or missing\n         ")?;
            write!(f, "not covered: power cuts and split networks, which only the simulator can stage")
        } else {
            write!(f, "FAIL")
        }
    }
}
