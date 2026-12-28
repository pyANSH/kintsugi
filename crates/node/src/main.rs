//! `kin`: every process of a Kintsugi cluster, and the commands to use one.
#![forbid(unsafe_code)]
use clap::{Args, Parser, Subcommand};
use futures_util::future::join_all;
use kintsugi_core::engine::{self, Reply, Run, RunStatus, StepState};
use kintsugi_core::mutants::{Mutant, Mutants};
use kintsugi_core::raft::NodeId;
use kintsugi_core::rng::Rng;
use kintsugi_node::client::{self, Client};
use kintsugi_node::cluster::{self, check_free, vitality, Cluster, Crew, Home, PidFile};
use kintsugi_node::ledger::{self, Ledger};
use kintsugi_node::local::{self, random, Local};
use kintsugi_node::mcp::store::Place;
use kintsugi_node::storage::{self, Storage};
use kintsugi_node::worker::{self, Provider};
// For what is not over with its output. None of them minds a lost reader.
use kintsugi_node::{count, hook, lab, mcp, run, server, torture, Error, Result};
use kintsugi_node::{eprint, eprintln, println as tell};
use kintsugi_sim::agents::{self, TOKEN_BUDGET};
use kintsugi_sim::hunt;
use kintsugi_sim::op::Scenario;
use nix::sys::stat::{umask, Mode};
use std::collections::BTreeMap;
use std::fmt::Arguments;
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ExitCode};
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio::time::sleep;

/// As everywhere, except that a reader who has seen enough, as in `kin runs | head`, is no reason to panic.
macro_rules! println {
    ($($text:tt)*) => { say(format_args!($($text)*)) };
}

fn say(text: Arguments) {
    match writeln!(std::io::stdout(), "{text}") {
        // What the shell says of a program that ended for this reason. Success would be a claim about work not done.
        Err(e) if e.kind() == ErrorKind::BrokenPipe => std::process::exit(141),
        done => done.expect("the output takes text"),
    }
}

/// How long a command waits for the cluster, which may be choosing a leader.
const PATIENCE: Duration = Duration::from_secs(5);

/// A runtime for AI agents that heals.
#[derive(Parser)]
#[command(name = "kin", version)]
struct Cli {
    /// Folder of the cluster: cluster.json, token, data. Default: $KIN_HOME, or `cluster` in the data folder
    #[arg(long, global = true)]
    home: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Start a cluster on this machine, or whatever is missing from it
    Up(Up),
    /// Stop what `up` started
    Down,
    /// Show nodes, processes and totals
    Status,
    /// Start a run: refund, research, trip or reader
    Submit(Submit),
    /// List runs, newest first
    Runs {
        #[arg(long, default_value_t = 20)]
        limit: u32,
    },
    /// Show one run with its journal
    Show {
        /// Id or key
        run: String,
        /// It is a key, even if it looks like an id
        #[arg(long)]
        key: bool,
        #[arg(long)]
        json: bool,
    },
    /// Send a signal to a run, such as `approve yes` or `budget 5000`
    Signal(Signal),
    /// Give Claude Code a durable journal: claude mcp add kintsugi -- kin mcp
    Mcp(mcp::Args),
    /// Journal what a session of Claude Code does: a hook, see docs/CLAUDE-CODE.md
    Hook(hook::Args),
    /// Drive Claude Code to the end of a job, through crashes and restarts
    Run(run::Args),
    /// Kill real processes at random for a while, then audit the ledger
    Torture(Torture),
    /// Play random universes full of faults in the simulator until a rule breaks, then shrink that history
    Hunt(Hunt),
    /// Play a scenario from `hunt` or the lab again and tell what happens
    Replay { file: PathBuf },
    /// Serve the lab page with a live view of this cluster, at an address with a key that is new each time
    Lab {
        #[arg(long, default_value = "web/dist/kintsugi.html")]
        page: PathBuf,
        #[arg(long, default_value_t = 7399)]
        port: u16,
    },
    /// Run one node in the foreground
    Node(Node),
    /// Run one worker in the foreground
    Worker(Worker),
    /// Run the bank and mail office in the foreground
    Ledger(LedgerArgs),
}

#[derive(Args)]
struct Up {
    /// 1, 3, 5 or 7. Fixed once the cluster exists [default: 5]
    #[arg(long)]
    nodes: Option<u8>,
    /// [default: as many as the last time, 3 at first]
    #[arg(long)]
    workers: Option<u8>,
    /// First of 2 * nodes + 1 ports in a row. Fixed once the cluster exists [default: 7400]
    #[arg(long)]
    port: Option<u16>,
    /// Who answers the model steps [default: as the last time, `scripted` at first]
    #[arg(long, value_enum)]
    provider: Option<Provider>,
    /// Name of the model, for ollama and claude [default: as the last time with this provider]
    #[arg(long)]
    model: Option<String>,
}

#[derive(Args)]
struct Model {
    /// Who answers the model steps
    #[arg(long, value_enum, default_value = "scripted")]
    provider: Provider,
    /// Name of the model, for ollama and claude
    #[arg(long)]
    model: Option<String>,
}

#[derive(Args)]
struct Submit {
    agent: String,
    /// JSON for the agent. Without it, a made-up case
    input: Option<String>,
    /// The same key always names the same run. Default: a random one
    #[arg(long)]
    key: Option<String>,
    #[arg(long, default_value_t = TOKEN_BUDGET)]
    budget: u64,
    /// Stay until the run is over and print its result
    #[arg(long)]
    wait: bool,
}

#[derive(Args)]
struct Signal {
    run: u64,
    name: String,
    #[arg(default_value = "")]
    payload: String,
    /// Folder of a local store, for the jobs of `kin mcp` and `kin run`
    #[arg(long)]
    data: Option<PathBuf>,
}

#[derive(Args)]
struct Torture {
    #[arg(long, default_value_t = 1.0)]
    minutes: f64,
    /// For the load and the plan of the faults. Default: random
    #[arg(long)]
    seed: Option<u64>,
    #[arg(long, default_value_t = 5)]
    nodes: u8,
    #[arg(long, default_value_t = 8)]
    workers: u8,
    /// Runs in progress at the same time
    #[arg(long, default_value_t = 16)]
    clients: u8,
    /// Keep the folder with all logs
    #[arg(long)]
    keep: bool,
    /// Break the ledger on purpose, to see the audit fail
    #[arg(long, hide = true)]
    forget_keys: bool,
}

#[derive(Args)]
struct Hunt {
    /// Universes to look at [default: 10000, or without end if `minutes` is given]
    #[arg(long)]
    seeds: Option<u64>,
    /// Stop after this long
    #[arg(long)]
    minutes: Option<f64>,
    /// The first seed. Each one is a universe of its own, always the same
    #[arg(long, default_value_t = 1)]
    from: u64,
    /// Plant this bug, to see it caught
    #[arg(long, value_parser = mutant)]
    mutant: Option<Mutant>,
    #[arg(long, default_value_t = 8, value_parser = clap::value_parser!(u8).range(1..=64))]
    threads: u8,
    /// Where to write the shrunk scenario. The lab can open it
    #[arg(long, default_value = "found.json")]
    out: PathBuf,
}

#[derive(Args)]
struct Node {
    id: NodeId,
    /// Allow an empty data folder. For the very first start only: a node that lost its disk must not vote again
    #[arg(long)]
    init: bool,
    /// Listen for the other nodes on an address that other machines can reach. Nothing there is encrypted,
    /// and whoever can change what is on the network can write into the log: only for a network where nobody else is
    #[arg(long)]
    trusted_network: bool,
    /// Log entries between two snapshots
    #[arg(long, default_value_t = 10_000)]
    snapshot_every: u64,
    #[command(flatten)]
    hidden: Hidden,
}

#[derive(Args)]
struct Worker {
    /// Unique among the workers of a cluster
    id: u64,
    #[command(flatten)]
    model: Model,
    /// How long the cluster waits for a sign of life before it gives the run to somebody else
    #[arg(long, default_value_t = 10_000)]
    lease_ms: u64,
    #[command(flatten)]
    hidden: Hidden,
}

#[derive(Args)]
struct LedgerArgs {
    /// Answer up to this much later than the effect
    #[arg(long, default_value_t = 0)]
    slow_ms: u64,
    /// For the torture test: do not deduplicate transfers
    #[arg(long, hide = true)]
    forget_keys: bool,
    #[command(flatten)]
    hidden: Hidden,
}

/// How `kin up` and `kin torture` keep track of the processes they start.
#[derive(Args)]
struct Hidden {
    #[arg(long, hide = true)]
    pid_file: Option<PathBuf>,
    /// End together with the process that has this id and started us
    #[arg(long, hide = true)]
    parent: Option<u32>,
}

impl Hidden {
    fn obey(self) -> Result<()> {
        self.parent.map(torture::die_with).transpose()?;
        if let Some(path) = self.pid_file {
            // Never let go of. Other threads may still write when `main` is through, and whoever finds the file free
            // starts a successor. The system frees it when the last thread has ended.
            std::mem::forget(PidFile::claim(&path)?);
        }
        Ok(())
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    let is_node = matches!(cli.command, Command::Node(_));
    let ended = execute(cli).await.inspect_err(|e| eprintln!("kin: {e}"));
    if is_node {
        // It may be writing a snapshot, or making an answer or a digest. Returning would wait for that, and nobody
        // needs it any more. The next start deletes what there is of the snapshot.
        std::process::exit(ended.is_err().into());
    }
    ended.unwrap_or(ExitCode::FAILURE)
}

async fn execute(cli: Cli) -> Result<ExitCode> {
    let named = cli.home.or_else(|| std::env::var_os("KIN_HOME").map(PathBuf::from));
    let is_named = named.is_some();
    let home = Home(std::path::absolute(named.unwrap_or_else(|| local::default_dir().join("cluster")))?);
    if let Command::Up(_) | Command::Node(_) | Command::Ledger(_) | Command::Lab { .. } | Command::Torture(_) =
        cli.command
    {
        // What they write is for the owner only: the token of the cluster, and all that its runs say.
        umask(Mode::from_bits_truncate(0o077));
    }
    match cli.command {
        Command::Up(args) => up(&home, args).await?,
        Command::Down => down(&home)?,
        Command::Status => return status(&home).await,
        Command::Submit(args) => return submit(&home, args).await,
        Command::Runs { limit } => {
            for run in client(&home)?.runs(limit).await? {
                println!("{:>6}  {:<9}  {}", run.id, state(&run), agents::title(&run.agent, &run.input));
            }
        }
        Command::Show { run, key, json } => show(&home, &run, key, json).await?,
        Command::Signal(args) => signal(&home, is_named, args).await?,
        Command::Mcp(args) => mcp::run(args, is_named.then_some(&home)).await?,
        Command::Hook(args) => return Ok(hook::run(args, is_named.then_some(&home)).await),
        Command::Run(args) => return Ok(run::run(args, is_named.then_some(&home)).await),
        Command::Torture(args) => {
            let Torture { minutes, seed, nodes, workers, clients, keep, forget_keys } = args;
            let seed = seed.map_or_else(|| random().map(|r| r % 1_000_000), Ok)?;
            tell!("{nodes} nodes, {workers} workers, {clients} clients, seed {seed}, {minutes} min of faults");
            let opts = torture::Options { minutes, seed, nodes, workers, clients, keep, forget_keys };
            let report = tokio::select! {
                report = torture::main(opts) => report?,
                () = server::asked_to_stop() => return Err("interrupted, no verdict".into()),
            };
            tell!("{report}");
            return Ok(if report.passed() { ExitCode::SUCCESS } else { ExitCode::FAILURE });
        }
        Command::Hunt(args) => return hunt(args),
        Command::Replay { file } => return replay(&file),
        Command::Lab { page, port } => lab::main(&home, page, port).await?,
        Command::Node(Node { id, init, trusted_network, snapshot_every, hidden }) => {
            hidden.obey()?;
            let (cluster, token) = access(&home)?;
            let dir = home.node(id);
            server::main(server::Options { cluster, id, dir, token, init, trusted_network, snapshot_every }).await?;
        }
        Command::Worker(Worker { id, model: Model { provider, model }, lease_ms, hidden }) => {
            hidden.obey()?;
            let (cluster, token) = access(&home)?;
            let lease = Duration::from_millis(lease_ms);
            tokio::select! {
                ended = worker::main(worker::Options { id, cluster, token, provider, model, lease }) => ended?,
                () = server::asked_to_stop() => {}
            }
        }
        Command::Ledger(args) => serve_ledger(&home, args).await?,
    }
    Ok(ExitCode::SUCCESS)
}

fn mutant(name: &str) -> Result<Mutant, String> {
    let names = || Mutant::ALL.map(|m| format!("{m:?}")).join(", ");
    Mutant::ALL.into_iter().find(|m| format!("{m:?}") == name).ok_or_else(|| format!("one of {}", names()))
}

/// A `kin` for real work is built without the bugs that can be planted.
fn plantable(mutants: impl IntoIterator<Item = Mutant>) -> Result<()> {
    match mutants.into_iter().find(|&m| !Mutants::NONE.with(m).has(m)) {
        Some(m) => Err(format!("{m:?} is not in this build. Build kin with `--features mutants`").into()),
        None => Ok(()),
    }
}

/// Success means that all is as it should be: the correct build survived, or the planted bug was caught.
fn hunt(Hunt { seeds, minutes, from, mutant, threads, out }: Hunt) -> Result<ExitCode> {
    plantable(mutant)?;
    let seeds = seeds.unwrap_or(if minutes.is_some() { u64::MAX } else { 10_000 });
    let limit = minutes.map(|m| Duration::try_from_secs_f64(m * 60.0)).transpose()?;
    let quarry = hunt::Quarry { mutant, from, seeds };
    let report = hunt::on_threads(quarry, threads.into(), limit, |seen| eprint!("\r{seen} universes "));
    eprintln!();
    tell!("{report}");
    let good = if mutant.is_some() { report.find.is_some() } else { report.is_clean() };
    if let Some(find) = report.find {
        let shrunk = hunt::shrink(find);
        tell!("shrunk: {shrunk}");
        fs::write(&out, serde_json::to_string_pretty(&shrunk.scenario)?)?;
        // The installed kin has no planted bugs, so it cannot play this history again.
        let kin = match mutant {
            Some(_) => "cargo run --release -p kintsugi-node --features mutants --",
            None => "kin",
        };
        tell!("see it: {kin} replay {}", out.display());
    }
    Ok(if good { ExitCode::SUCCESS } else { ExitCode::FAILURE })
}

/// Success means that no rule was broken.
fn replay(file: &Path) -> Result<ExitCode> {
    let scenario: Scenario = fs::read(file)
        .map_err(Error::from)
        .and_then(|text| Ok(serde_json::from_slice(&text)?))
        .map_err(|e| format!("{}: {e}", file.display()))?;
    plantable(scenario.mutants.iter().copied())?;
    let world = hunt::replay(scenario);
    for event in world.events() {
        println!("{:>9.3} s  {}", event.at as f64 / 1e6, event.text);
    }
    let good = world.violations().is_empty();
    if let Some(left) = world.left().filter(|_| good) {
        println!("The work was not done at the end: {left}.");
    }
    println!("{}", if good { "No rule was broken." } else { "A rule was broken." });
    Ok(if good { ExitCode::SUCCESS } else { ExitCode::FAILURE })
}

fn access(home: &Home) -> Result<(Cluster, String)> {
    Ok((home.load()?, cluster::token(&home.token())?))
}

fn client(home: &Home) -> Result<Client> {
    let (cluster, token) = access(home)?;
    Ok(Client::new(&cluster, &token).patience(PATIENCE))
}

async fn serve_ledger(home: &Home, args: LedgerArgs) -> Result<()> {
    args.hidden.obey()?;
    let (Cluster { ledger: address, .. }, token) = access(home)?;
    let open = if args.forget_keys { Ledger::open_forgetful } else { Ledger::open };
    let ledger = open(home.ledger()).map_err(|e| format!("{}: {e}", home.ledger().display()))?;
    let listener = TcpListener::bind(&address).await.map_err(|e| format!("{address}: {e}"))?;
    tell!("ledger: {address}");
    tokio::select! {
        failed = ledger::serve(listener, ledger, &token, args.slow_ms) => Err(failed.into()),
        () = server::asked_to_stop() => Ok(()),
    }
}

/// The cluster of this folder, or a new one if none has ever run here.
///
/// A new one gets all its data folders before the first node starts, and the file `complete` says that it has them.
/// From then on an empty data folder is a lost disk, and its node must not vote again.
fn found(home: &Home, args: &Up) -> Result<Cluster> {
    let known = if home.config().exists() { Some(home.load()?) } else { None };
    let exists = home.is_complete() || (1..=7).any(|id| server::vitals(&home.node(id)).is_some());
    let as_wanted = |c: &Cluster| {
        args.nodes.is_none_or(|n| usize::from(n) == c.nodes.len())
            && args.port.is_none_or(|port| c.ledger.ends_with(&format!(":{port}")))
    };
    match known {
        None if exists => Err(format!(
            "{} is gone, but the data of its cluster is still there. Put the file back, or use another --home",
            home.config().display()
        )
        .into()),
        Some(cluster) if exists && as_wanted(&cluster) => Ok(cluster),
        Some(cluster) if exists => Err(format!(
            "the cluster in {} has {}, and its first port is that of {}. This is fixed: leave out --nodes and --port, \
             or use another --home",
            home.0.display(),
            count(cluster.nodes.len(), "node", "nodes"),
            cluster.ledger
        )
        .into()),
        known => {
            let mut cluster = Cluster::local(args.nodes.unwrap_or(5), args.port.unwrap_or(7400))?;
            if let Some(known) = known {
                // Data folders may have been made for it already.
                cluster = if as_wanted(&known) { known } else { Cluster { id: known.id, ..cluster } };
            }
            let addresses: Vec<_> = cluster.nodes.iter().flat_map(|n| [n.http.as_str(), &n.peer]).collect();
            check_free(&[&[cluster.ledger.as_str()], &addresses[..]].concat())
                .map_err(|e| format!("{e}. --port chooses others"))?;
            home.save(&cluster)?;
            for node in &cluster.nodes {
                let options = storage::Options { init: true, ..storage::Options::new(cluster.id, node.id) };
                Storage::open(home.node(node.id), options)?;
            }
            home.set_complete()?;
            Ok(cluster)
        }
    }
}

/// What this `kin up` wants of the workers: what it was told, and for the rest what the last one wanted.
fn crew(last: Option<&Crew>, args: &Up) -> Crew {
    let first = Crew { workers: 3, provider: Provider::Scripted, model: None };
    let last = last.unwrap_or(&first);
    let provider = args.provider.unwrap_or(last.provider);
    // A model belongs to its provider.
    let known = last.model.as_ref().filter(|_| provider == last.provider);
    Crew { workers: args.workers.unwrap_or(last.workers), provider, model: args.model.as_ref().or(known).cloned() }
}

async fn up(home: &Home, args: Up) -> Result<()> {
    fs::create_dir_all(&home.0).map_err(|e| format!("{}: {e}", home.0.display()))?;
    let locked = home.lock()?;
    let cluster = found(home, &args)?;
    let token = cluster::token(&home.token())?;

    let last = home.crew()?;
    let crew = crew(last.as_ref(), &args);
    // All that run now were started as `last` says. This stays true if we are killed on the way.
    let same = last.as_ref().is_some_and(|last| (last.provider, &last.model) == (crew.provider, &crew.model));
    let mut stopped = 0;
    for (name, _) in home.processes()? {
        let id: Option<u64> = name.strip_prefix("worker").and_then(|id| id.parse().ok());
        if id.is_some_and(|id| !same || id > crew.workers.into()) {
            stopped += usize::from(locked.stop(&name)?);
        }
    }
    home.save_crew(&crew)?;

    let mut wanted = vec![("ledger".to_owned(), vec!["ledger".to_owned()])];
    for node in &cluster.nodes {
        wanted.push((format!("node{}", node.id), vec!["node".to_owned(), node.id.to_string()]));
    }
    let provider = clap::ValueEnum::to_possible_value(&crew.provider).expect("no provider is hidden");
    for id in 1..=crew.workers {
        let mut own = vec!["worker".to_owned(), id.to_string(), format!("--provider={}", provider.get_name())];
        own.extend(crew.model.iter().map(|m| format!("--model={m}")));
        wanted.push((format!("worker{id}"), own));
    }

    let probe = Client::new(&cluster, &token);
    let mut started: BTreeMap<&str, Child> = BTreeMap::new();
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        // Every time, because a process that was killed a moment ago may still have looked alive the last time.
        let running: Vec<_> = home.processes()?.into_iter().filter(|(_, pid)| pid.is_some()).collect();
        let dead: Vec<_> = wanted.iter().filter(|(name, _)| running.iter().all(|(n, _)| n != name)).collect();
        for (name, _) in &dead {
            if started.contains_key(name.as_str()) {
                return Err(gave_up(home, name));
            }
            // Before anything starts: half a cluster is no use to anybody.
            check_free(&cluster.addresses(name)).map_err(|e| format!("{name} cannot start: {e}"))?;
        }
        for (name, args) in dead {
            started.insert(name, locked.launch(name, args)?);
        }
        let second = Duration::from_secs(1);
        let statuses = join_all(cluster.nodes.iter().map(|n| probe.status(n.id, second)));
        let (statuses, books) = tokio::join!(statuses, ledger::answers(&cluster.ledger, &token, second));
        let nodes = cluster.nodes.iter().zip(statuses);
        // It will not think again, so there is nothing to wait for.
        if let Some((node, Err(e))) = nodes.clone().find(|(_, s)| matches!(s, Err(client::Error::Refused(_)))) {
            let name = format!("node{}", node.id);
            let why = format!("{name} runs, but {e}. After an update of kin, run `kin down` and then `kin up`");
            return Err(why.into());
        }
        let mut silent = nodes.filter(|(_, s)| !s.as_ref().is_ok_and(|s| s.leader.is_some()));
        let silent = silent.next().map(|(node, _)| format!("node{}", node.id));
        let silent = silent.or_else(|| (!books).then(|| "ledger".to_owned()));
        // Nor will one that somebody has stopped. A worker may sleep, since nobody waits for its answer here.
        let frozen = running.iter().filter(|(name, _)| !name.starts_with("worker")).find_map(|(name, pid)| {
            let pid = pid.filter(|pid| vitality(*pid).is_some_and(|v| v.frozen))?;
            Some(format!("{name} is frozen, so it cannot answer. `kill -CONT {pid}` wakes it"))
        });
        if let (Some(why), Some(_)) = (frozen, &silent) {
            return Err(why.into());
        }
        let ended = started.iter_mut().find_map(|(name, child)| child.try_wait().ok().flatten().map(|_| *name));
        match (ended, silent) {
            (Some(name), _) => return Err(gave_up(home, name)),
            (None, None) => break,
            (None, Some(name)) if Instant::now() > deadline => return Err(gave_up(home, &name)),
            _ => sleep(Duration::from_millis(100)).await,
        }
    }
    let stopped = match stopped {
        0 => String::new(),
        n => format!(", stopped {}", count(n, "worker", "workers")),
    };
    let model = crew.model.map(|m| format!(" {m}")).unwrap_or_default();
    println!(
        "started {}{stopped}, {}, {} with the model provider {}{model}, files in {}",
        count(started.len(), "process", "processes"),
        count(cluster.nodes.len(), "node answers", "nodes answer"),
        count(crew.workers.into(), "worker", "workers"),
        provider.get_name(),
        home.0.display()
    );
    Ok(())
}

fn gave_up(home: &Home, name: &str) -> Error {
    format!("{name} does not come up: {} ({})", home.last_words(name), home.log(name).display()).into()
}

fn down(home: &Home) -> Result<()> {
    if !home.config().exists() {
        println!("nothing to stop: there is no cluster in {}, not even its cluster.json", home.0.display());
        return Ok(());
    }
    let locked = home.lock()?;
    let mut names = home.processes()?;
    // Workers first, so that they can still hand in what they are doing.
    names.sort_by_key(|(name, _)| !name.starts_with("worker"));
    let mut stopped = 0;
    for (name, _) in &names {
        stopped += usize::from(locked.stop(name)?);
    }
    println!("stopped {}", count(stopped, "process", "processes"));
    Ok(())
}

async fn status(home: &Home) -> Result<ExitCode> {
    let (cluster, token) = access(home)?;
    let mut client = Client::new(&cluster, &token).patience(PATIENCE);
    match home.processes() {
        Ok(processes) => {
            for (name, pid) in processes {
                println!("{name:<8}  {}", pid.map_or("dead".to_owned(), |pid| format!("pid {pid}")));
            }
        }
        // They may answer all the same.
        Err(e) => println!("{e}"),
    }
    println!("\nnode  role           term  commit  applied  log from  crashes");
    let statuses = join_all(cluster.nodes.iter().map(|n| client.status(n.id, Duration::from_secs(1)))).await;
    for (node, status) in cluster.nodes.iter().zip(statuses) {
        match status {
            Ok(s) => {
                let n = s.node;
                let (role, term, commit, applied) = (n.role, n.term, n.commit, n.applied);
                println!(
                    "{:<4}  {role:<13}  {term:>4}  {commit:>6}  {applied:>7}  {:>8}  {:>7}",
                    n.id, n.first_index, n.crashes
                );
            }
            // Silent is this node, not the cluster.
            Err(client::Error::Unavailable(why)) => println!("{:<4}  does not answer: {why}", node.id),
            Err(e) => println!("{:<4}  {e}", node.id),
        }
    }
    match client.stats().await {
        Ok(s) => {
            let open = s.ready + s.leased + s.waiting + s.paused;
            println!(
                "\nruns: {open} open, {} done, {} failed, {} cancelled; {} tokens, {} takeovers",
                s.done, s.failed, s.cancelled, s.tokens_used, s.takeovers
            );
            Ok(ExitCode::SUCCESS)
        }
        Err(e) => {
            println!("\n{e}");
            Ok(ExitCode::FAILURE)
        }
    }
}

async fn submit(home: &Home, args: Submit) -> Result<ExitCode> {
    if agents::agent(&args.agent).is_none() {
        let known: Vec<_> = agents::names().collect();
        return Err(format!("there is no agent {}, only {}", args.agent, known.join(", ")).into());
    }
    let input = match args.input {
        Some(input) => input,
        None => agents::payable_input(&args.agent, &mut Rng::new(random()?)).ok_or("this agent needs an input")?,
    };
    let key = args.key.map_or_else(|| random().map(|r| format!("cli-{r:016x}")), Ok)?;
    let mut client = client(home)?;
    let (id, existing) = client.submit(&key, &args.agent, &input, args.budget).await.map_err(|e| match e {
        client::Error::Unavailable(_) => format!(
            "{e}. Nobody knows whether the run was accepted. `kin show --key {key}` will say; and to submit it again without \
             a second run, add `--key {key}`"
        ),
        refused => refused.to_string(),
    })?;
    let mut note = "";
    if existing {
        note = ", which was there already";
        // It may be over and dropped, and then nobody knows any more what it was.
        if let Some(run) = client.run(id).await?.filter(|run| (&run.agent, &run.input) != (&args.agent, &input)) {
            let title = agents::title(&run.agent, &run.input);
            return Err(format!("{key} is the key of run {id}, another job: {title}. Nothing was submitted").into());
        }
    }
    eprintln!("run {id}{note}: {}", agents::title(&args.agent, &input));
    if !args.wait {
        println!("{id}");
        return Ok(ExitCode::SUCCESS);
    }
    let (mut told, mut silent) = (None, false);
    loop {
        let run = match client.run(id).await {
            Ok(run) => run.ok_or("the run is gone")?,
            Err(e @ client::Error::Unavailable(_)) => {
                if !std::mem::replace(&mut silent, true) {
                    eprintln!("{e}. Run {id} was accepted, and nothing of it is lost. Still waiting");
                }
                continue;
            }
            Err(refused) => return Err(refused.into()),
        };
        if std::mem::take(&mut silent) {
            eprintln!("the cluster answers again");
        }
        let wish = wish(home, &run);
        if wish != told {
            wish.iter().for_each(|wish| eprintln!("{wish}"));
            told = wish;
        }
        match run.status {
            RunStatus::Done(Ok(result)) => {
                println!("{result}");
                return Ok(ExitCode::SUCCESS);
            }
            RunStatus::Done(Err(why)) | RunStatus::Cancelled(why) => {
                eprintln!("{why}");
                return Ok(ExitCode::FAILURE);
            }
            _ => sleep(Duration::from_millis(200)).await,
        }
    }
}

/// What an open run needs from a person before it goes on.
fn wish(home: &Home, run: &Run) -> Option<String> {
    let place = Place::Cluster(home.clone());
    match (&run.status, run.journal.last().map(|s| &s.state)) {
        (RunStatus::Paused, _) => Some(format!(
            "it is paused, since its budget of {} tokens is used up: kin signal {} {} budget {TOKEN_BUDGET} adds more",
            run.token_budget,
            place.in_a_shell(),
            run.id
        )),
        (RunStatus::Waiting, Some(StepState::AwaitingSignal { name, .. })) => {
            Some(format!("it waits for a person. To approve: {}", place.signal_command(run.id, name)))
        }
        _ => None,
    }
}

/// Run numbers of the cluster and of a local store overlap, so an approval must never go to the wrong one.
async fn signal(home: &Home, home_is_named: bool, args: Signal) -> Result<()> {
    let Signal { run, name, payload, data } = args;
    let local = match data {
        Some(dir) => Some(dir),
        None if home_is_named => None,
        None => match (home.config().exists(), local::default_dir()) {
            (true, dir) if dir.join("store").exists() => {
                let (dir, home) = (dir.display(), home.0.display());
                return Err(format!(
                    "which run {run}? Add `--data '{dir}'` for a job of `kin mcp` or `kin run`, or \
                    `--home '{home}'` for a run of the cluster"
                )
                .into());
            }
            (true, _) => None,
            (false, dir) => Some(dir),
        },
    };
    let reply = match local {
        Some(dir) => Local::new(dir)?.apply(engine::Command::Signal { run, name, payload }).await?,
        None => client(home)?.signal(run, &name, &payload).await?,
    };
    match reply {
        Reply::Ok => println!("delivered"),
        Reply::Fenced { .. } => return Err("the run is over".into()),
        _ => return Err("nobody waits for this: no such run, or no such step in doubt".into()),
    }
    Ok(())
}

fn state(run: &Run) -> &'static str {
    match &run.status {
        RunStatus::Ready => "ready",
        RunStatus::Leased { .. } => "running",
        RunStatus::Waiting => "waiting",
        RunStatus::Paused => "paused",
        RunStatus::Done(Ok(_)) => "done",
        RunStatus::Done(Err(_)) => "failed",
        RunStatus::Cancelled(_) => "cancelled",
    }
}

async fn show(home: &Home, which: &str, is_key: bool, json: bool) -> Result<()> {
    let mut client = client(home)?;
    let by_id = match which.parse() {
        Ok(id) if !is_key => client.run(id).await?,
        _ => None,
    };
    if let Some(run) = &by_id {
        if let Some(other) = client.run_by_key(which).await?.filter(|other| other.id != run.id) {
            eprintln!("this is run {which}. Run {} has {which} as its key: kin show --key {which}", other.id);
        }
    }
    let run = match by_id {
        Some(run) => run,
        None => client.run_by_key(which).await?.ok_or_else(|| format!("there is no run {which}"))?,
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&run)?);
        return Ok(());
    }
    println!("run {} ({}), {}, epoch {}", run.id, run.key, state(&run), run.epoch);
    println!("{}", agents::title(&run.agent, &run.input));
    // Nobody counts those of Claude Code.
    if run.token_budget != u64::MAX {
        println!("{} of {} tokens", run.tokens_used, run.token_budget);
    }
    for step in &run.journal {
        let (mark, text) = match &step.state {
            StepState::Done(Ok(text)) => ("ok", text.clone()),
            StepState::Done(Err(why)) => ("error", why.clone()),
            open => ("open", format!("{open:?}")),
        };
        println!("{:>3}  {:<5}  {:<20}  x{}  {text}", step.seq, mark, step.name, step.attempts);
    }
    match &run.status {
        RunStatus::Done(Ok(text)) | RunStatus::Done(Err(text)) | RunStatus::Cancelled(text) => println!("{text}"),
        _ => wish(home, &run).iter().for_each(|wish| println!("{wish}")),
    }
    Ok(())
}
