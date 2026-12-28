//! `kin up`, `kin down` and the other commands when things go wrong: taken ports, lost disks, frozen processes, two
//! commands at once.
use kintsugi_core::engine::{Command, Reply, Run, RunStatus, StepKind};
use kintsugi_node::client::Client;
use kintsugi_node::cluster::{self, free_ports, Cluster, Home, PidFile};
use kintsugi_node::crc::crc32c;
use kintsugi_node::ledger::{Event, Ledger, Line, Opening};
use kintsugi_sim::agents::TOKEN_BUDGET;
use nix::sys::signal::Signal;
use serde_json::{json, Value};
use std::fs::{self, File};
use std::io::{ErrorKind, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command as Process, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use tokio::time::sleep;

const KIN: &str = env!("CARGO_BIN_EXE_kin");

/// A folder for `kin up`. Whatever runs there ends with the test.
struct Place(Home);

impl Drop for Place {
    fn drop(&mut self) {
        self.kin(&["down"]);
    }
}

impl Place {
    fn new(name: &str) -> Place {
        let place = Place(Home(Path::new(env!("CARGO_TARGET_TMPDIR")).join(name)));
        let folder = &place.0 .0;
        if folder.exists() {
            place.kin(&["down"]);
            fs::remove_dir_all(folder).unwrap();
        }
        fs::create_dir_all(folder).unwrap();
        place
    }

    fn command(&self, args: &[&str]) -> Process {
        let mut command = Process::new(KIN);
        command.arg("--home").arg(&self.0 .0).args(args);
        command
    }

    fn kin(&self, args: &[&str]) -> (bool, String) {
        told(self.command(args).output().unwrap())
    }

    /// `kin up` with free ports.
    fn up(name: &str, nodes: u8, workers: u8) -> Place {
        let place = Place::new(name);
        let port = free_ports(2 * u16::from(nodes) + 1).unwrap().to_string();
        let (nodes, workers) = (nodes.to_string(), workers.to_string());
        let (fine, text) = place.kin(&["up", "--nodes", &nodes, "--workers", &workers, "--port", &port]);
        assert!(fine, "{text}");
        place
    }

    fn client(&self) -> Client {
        Client::new(&self.0.load().unwrap(), &cluster::token(&self.0.token()).unwrap())
    }

    fn pid(&self, name: &str) -> Option<u32> {
        self.0.processes().unwrap().into_iter().find(|(n, _)| n == name)?.1
    }

    fn signal(&self, name: &str, signal: Signal) {
        cluster::signal(self.pid(name).unwrap(), signal).unwrap();
    }

    /// All processes that were started for this folder, whether or not it still knows them.
    fn alive(&self) -> usize {
        let folder = self.0 .0.to_str().unwrap().as_bytes();
        let lines = fs::read_dir("/proc").unwrap().filter_map(|p| fs::read(p.ok()?.path().join("cmdline")).ok());
        lines.filter(|line| line.split(|b| *b == 0).any(|arg| arg == folder)).count()
    }
}

/// The command lines of the workers that run for this folder.
fn workers(place: &Place) -> Vec<String> {
    let line = |(name, pid): (String, Option<u32>)| {
        let line = fs::read(format!("/proc/{}/cmdline", pid.filter(|_| name.starts_with("worker"))?)).ok()?;
        Some(String::from_utf8(line).unwrap().replace('\0', " "))
    };
    place.0.processes().unwrap().into_iter().filter_map(line).collect()
}

/// A command that is still running, and what it has said on stderr so far.
fn follow(place: &Place, args: &[&str]) -> (Child, impl Fn() -> String) {
    let log = place.0.log("command");
    let child = place.command(args).stdout(Stdio::null()).stderr(File::create(&log).unwrap()).spawn().unwrap();
    (child, move || fs::read_to_string(&log).unwrap())
}

fn told(output: Output) -> (bool, String) {
    let text = [&output.stdout[..], &output.stderr[..]].map(String::from_utf8_lossy).concat();
    (output.status.success(), text)
}

fn until(what: &str, mut test: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !test() {
        assert!(Instant::now() < deadline, "waited in vain for {what}");
        thread::sleep(Duration::from_millis(20));
    }
}

fn trip(booking: &str) -> String {
    let (flight, hotel) = (json!({ "name": "KZ 1", "cents": 100 }), json!({ "name": "Inn", "cents": 50 }));
    let trip = json!({ "booking": booking, "traveller": "Ann", "from": "Oslo", "to": "Porto", "nights": 2,
        "flight": flight, "hotel": hotel });
    trip.to_string()
}

#[test]
fn a_taken_port_is_named_before_anything_starts_and_another_can_be_chosen() {
    let place = Place::new("taken");
    let port = free_ports(8).unwrap();
    let taken = TcpListener::bind(("127.0.0.1", port + 5)).unwrap();
    let (fine, text) = place.kin(&["up", "--nodes=3", "--workers=0", "--port", &port.to_string()]);
    assert!(!fine && text.contains(&format!("{} is in use", port + 5)), "{text}");
    assert_eq!(place.alive(), 0);

    // That cluster never ran, so nothing about it is fixed yet. Later it is.
    let (fine, text) = place.kin(&["up", "--nodes=1", "--workers=0", "--port", &port.to_string()]);
    assert!(fine, "{text}");
    drop(taken);
    for other in [["--nodes=3", "--workers=0"], ["--port=1024", "--workers=0"]] {
        let (fine, text) = place.kin(&[&["up"][..], &other].concat());
        assert!(!fine && text.contains("has 1 node,") && text.contains(&port.to_string()), "{text}");
    }
    assert!(place.kin(&["up", "--nodes=1", "--workers=0", "--port", &port.to_string()]).0);
}

/// Nobody may listen there, so the folder must not get these ports for good.
#[test]
fn ports_that_can_never_work_are_not_kept() {
    let place = Place::new("no-ports");
    let mut hopeless = vec!["0"];
    if TcpListener::bind("127.0.0.1:80").is_err_and(|e| e.kind() == ErrorKind::PermissionDenied) {
        hopeless.push("80");
    }
    for port in hopeless {
        let (fine, text) = place.kin(&["up", "--nodes=1", "--workers=0", "--port", port]);
        assert!(!fine && !text.contains("come up"), "{text}");
    }
    let port = free_ports(3).unwrap().to_string();
    let (fine, text) = place.kin(&["up", "--nodes=1", "--workers=0", "--port", &port]);
    assert!(fine, "{text}");
}

/// Canned answers in the journal of a real job would be worse than no worker.
#[test]
fn workers_come_back_as_they_were_and_change_when_told() {
    let place = Place::up("crew", 1, 2);
    let (fine, text) = place.kin(&["up", "--provider=ollama", "--model=mine"]);
    assert!(fine && text.contains("started 2 processes, stopped 2 workers"), "{text}");
    place.signal("worker1", Signal::SIGKILL);
    until("the worker to end", || place.pid("worker1").is_none());
    let (fine, text) = place.kin(&["up"]);
    assert!(fine && text.contains("started 1 process,") && text.contains("2 workers with"), "{text}");
    let all = workers(&place);
    assert!(all.len() == 2 && all.iter().all(|w| w.contains("=ollama --model=mine")), "{all:?}");

    place.kin(&["down"]);
    let (fine, text) = place.kin(&["up", "--workers=1"]);
    assert!(fine && workers(&place)[0].contains("=ollama --model=mine"), "{text}");
    let (fine, text) = place.kin(&["up", "--provider=claude", "--workers=2"]);
    let all = workers(&place);
    assert!(fine && all.len() == 2 && all.iter().all(|w| w.contains("=claude") && !w.contains("mine")), "{text}");
    let (fine, text) = place.kin(&["up", "--workers=1"]);
    assert!(fine && text.contains("started 0 processes, stopped 1 worker,"), "{text}");
    assert_eq!(place.alive(), 3);
}

/// The nodes of another version of `kin` turn us away as well, and only the end of them helps.
#[test]
fn a_cluster_that_turns_kin_up_away_is_told_apart_from_one_that_is_down() {
    let place = Place::up("turned-away", 1, 0);
    fs::write(place.0.token(), "another").unwrap();
    let began = Instant::now();
    let (fine, text) = place.kin(&["up"]);
    assert!(!fine && text.contains("node1 runs, but the cluster refuses") && text.contains("`kin down`"), "{text}");
    assert!(began.elapsed() < Duration::from_secs(10), "{:?}", began.elapsed());
    for command in ["down", "up"] {
        let (fine, text) = place.kin(&[command]);
        assert!(fine, "{text}");
    }
}

/// What it wrote last says nothing about that, and it does not wake up by itself.
#[test]
fn a_frozen_node_is_told_apart_from_one_that_does_not_come_up() {
    let place = Place::up("frozen", 3, 0);
    place.signal("node2", Signal::SIGSTOP);
    let began = Instant::now();
    let (fine, text) = place.kin(&["up"]);
    let wake = format!("kill -CONT {}", place.pid("node2").unwrap());
    assert!(!fine && text.contains("node2 is frozen") && text.contains(&wake), "{text}");
    assert!(began.elapsed() < Duration::from_secs(10), "{:?}", began.elapsed());
    place.signal("node2", Signal::SIGCONT);
    let (fine, text) = place.kin(&["up"]);
    assert!(fine, "{text}");
}

#[test]
fn a_ledger_that_refuses_its_file_is_not_called_a_success() {
    let place = Place::up("rotten", 1, 0);
    place.signal("ledger", Signal::SIGKILL);
    until("the ledger to end", || place.pid("ledger").is_none());
    // Reading it takes a moment, and in that time everything looks fine.
    let line = |seq| {
        let event = Event::Opened(Opening { account: format!("a{seq}"), cents: 0 });
        let json = serde_json::to_string(&Line { seq, event }).unwrap();
        format!("{:08x} {json}\n", crc32c(0, json.as_bytes()))
    };
    let mut lines: Vec<String> = (1..=20_000).map(line).collect();
    lines[19_998] = lines[19_998].replace("cents\":0", "cents\":1");
    fs::write(place.0.ledger(), lines.concat()).unwrap();
    let (fine, text) = place.kin(&["up"]);
    assert!(!fine && text.contains("ledger does not come up") && text.contains(":19999: damaged"), "{text}");
}

/// Whoever knows the token can do everything, and the logs hold all that the runs say.
#[test]
fn files_are_for_the_owner_only() {
    let place = Place::up("private", 1, 1);
    let mut folders = vec![place.0 .0.clone()];
    while let Some(folder) = folders.pop() {
        for file in fs::read_dir(folder).unwrap().map(|f| f.unwrap()) {
            let about = file.metadata().unwrap();
            assert_eq!(about.permissions().mode() & 0o077, 0, "{}", file.path().display());
            folders.extend(about.is_dir().then(|| file.path()));
        }
    }
}

/// Two containers that share a folder both count their processes from 1.
#[test]
fn processes_in_another_container_are_not_mistaken_for_ours() {
    let place = Place::up("container", 1, 0);
    let mut bystander = Process::new("sleep").arg("60").spawn().unwrap();
    let born = cluster::vitality(bystander.id()).unwrap().born;
    let mut file = File::create(place.0.pid("worker1")).unwrap();
    file.lock().unwrap();
    write!(file, "{}\n{born}\nother/pid:[1]\n", bystander.id()).unwrap();
    for command in ["down", "up"] {
        let (fine, text) = place.kin(&[command]);
        assert!(!fine && text.contains("worker1 runs in another container"), "{text}");
    }
    let (fine, text) = place.kin(&["status"]);
    assert!(fine && text.contains("worker1 runs in another container") && text.contains("leader"), "{text}");
    assert!(place.0.signal("worker1", Signal::SIGKILL).is_err());
    assert!(bystander.try_wait().unwrap().is_none(), "killed a stranger");
    assert_eq!(place.alive(), 2);
    drop(file);
    bystander.kill().unwrap();
    bystander.wait().unwrap();
}

/// `kin up` is killed when its nodes serve and it has not said so yet. Then one disk of three is lost.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_without_its_disk_stays_out_even_if_the_first_start_was_cut_short() {
    let place = Place::new("cut-short");
    let port = free_ports(7).unwrap().to_string();
    let mut up = place.command(&["up", "--nodes=3", "--workers=0", "--port", &port]).spawn().unwrap();
    until("node 1 to run", || place.pid("node1").is_some());
    up.kill().unwrap();
    up.wait().unwrap();
    for id in ["1", "2", "3"] {
        // Those that `up` did not get to.
        if place.pid(&format!("node{id}")).is_none() {
            let pid_file = place.0.pid(&format!("node{id}"));
            let node = place.command(&["node", id, "--pid-file"]).arg(pid_file).stdout(Stdio::null()).spawn();
            thread::spawn(|| node.unwrap().wait());
        }
    }
    let mut client = place.client();
    for key in ["a", "b", "c"] {
        client.submit(key, "reader", "{}", 1).await.unwrap();
    }
    place.kin(&["down"]);
    fs::remove_dir_all(place.0.node(1)).unwrap();
    let (fine, text) = place.kin(&["up"]);
    assert!(!fine && text.contains("node1") && text.contains("disk was lost"), "{text}");
    assert_eq!(client.runs(9).await.unwrap().len(), 3);
}

/// How a cluster looks whose first start an older `kin` did not finish.
#[test]
fn data_of_a_node_that_ran_counts_without_the_mark_of_a_finished_start() {
    let place = Place::up("no-mark", 3, 0);
    place.kin(&["down"]);
    fs::remove_file(place.0 .0.join("complete")).unwrap();
    fs::remove_dir_all(place.0.node(2)).unwrap();
    let (fine, text) = place.kin(&["up", "--workers=0"]);
    assert!(!fine && text.contains("disk was lost"), "{text}");
    place.kin(&["down"]);
    fs::remove_file(place.0.config()).unwrap();
    let (fine, text) = place.kin(&["up", "--workers=0"]);
    assert!(!fine && text.contains("Put the file back"), "{text}");
}

#[test]
fn two_starts_at_once_make_one_cluster() {
    for round in 0..8 {
        let place = Place::new("twice");
        let port = free_ports(3).unwrap().to_string();
        let up = || place.command(&["up", "--nodes=1", "--workers=1", "--port", &port]).output().unwrap();
        let both = thread::scope(|s| [s.spawn(up), s.spawn(up)].map(|t| told(t.join().unwrap())));
        assert!(both.iter().all(|(fine, _)| *fine), "round {round}: {both:?}");
        assert_eq!(place.alive(), 3, "round {round}");
    }
}

#[test]
fn a_start_during_a_stop_loses_track_of_nobody() {
    let place = Place::up("during", 1, 2);
    for round in 0..8 {
        thread::scope(|s| {
            s.spawn(|| place.kin(&["down"]));
            thread::sleep(Duration::from_millis(round * 12));
            s.spawn(|| place.kin(&["up", "--workers=2"]));
        });
        let known = place.0.processes().unwrap().iter().filter(|(_, pid)| pid.is_some()).count();
        assert_eq!(place.alive(), known, "round {round}");
    }
    place.kin(&["down"]);
    assert_eq!(place.alive(), 0);
}

/// A killed process holds its pid file until the system has cleaned up after it.
#[test]
fn a_process_that_was_dying_is_replaced() {
    let place = Place::up("dying", 1, 0);
    place.signal("node1", Signal::SIGKILL);
    until("the node to end", || place.pid("node1").is_none());
    let file = PidFile::claim(&place.0.pid("node1")).unwrap();
    thread::scope(|s| {
        let up = s.spawn(|| place.kin(&["up", "--workers=0"]));
        thread::sleep(Duration::from_millis(700));
        drop(file);
        let (fine, text) = up.join().unwrap();
        assert!(fine && text.contains("started 1 process,"), "{text}");
    });
}

#[test]
fn pid_files_of_others_are_left_alone() {
    let other = |place: &Place, name: &str, text: &str| {
        let mut file = File::create(place.0 .0.join(name)).unwrap();
        file.lock().unwrap();
        file.write_all(text.as_bytes()).unwrap();
        file
    };
    let mut bystander = Process::new("sleep").arg("60").spawn().unwrap();
    let pid = bystander.id().to_string();
    let no_cluster = Place::new("foreign");
    let _files = [other(&no_cluster, "puma.pid", &pid), other(&no_cluster, "worker1.pid", &pid)];
    let (fine, text) = no_cluster.kin(&["down"]);
    assert!(fine && text.contains("no cluster"), "{text}");

    let place = Place::up("beside", 1, 0);
    let _files = [other(&place, "puma.pid", &pid), other(&place, "worker7.pid", &format!("{pid}\n"))];
    fs::write(place.0 .0.join("worker7.txt"), "").unwrap();
    let (fine, text) = place.kin(&["down"]);
    assert!(fine && text.contains("stopped 2 processes"), "{text}");
    for file in [no_cluster.0 .0.join("puma.pid"), place.0 .0.join("puma.pid"), place.0.pid("worker7")] {
        assert!(file.exists(), "{}", file.display());
    }
    assert!(bystander.try_wait().unwrap().is_none(), "down killed a stranger");
    bystander.kill().unwrap();
    bystander.wait().unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn commands_work_while_a_minority_is_frozen() {
    let place = Place::up("minority", 5, 0);
    for node in ["node1", "node2"] {
        place.signal(node, Signal::SIGSTOP);
    }
    let client = place.client();
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let status = client.status(3, Duration::from_secs(1)).await.unwrap();
        if status.leader.is_some_and(|l| l > 2) {
            break;
        }
        assert!(Instant::now() < deadline, "nobody leads");
        sleep(Duration::from_millis(50)).await;
    }
    for args in [&["submit", "reader", "--key=k"][..], &["runs"], &["show", "k"], &["status"]] {
        let (fine, text) = place.kin(args);
        assert!(fine, "{args:?}: {text}");
        // The two nodes are silent, not the cluster.
        assert!(!text.contains("the cluster does not answer"), "{text}");
    }
}

#[test]
fn a_submission_without_an_answer_can_be_repeated_safely() {
    let place = Place::up("unanswered", 1, 0);
    place.signal("node1", Signal::SIGSTOP);
    let (fine, text) = place.kin(&["submit", "trip", &trip("b")]);
    assert!(!fine && text.contains("does not answer"), "{text}");
    place.signal("node1", Signal::SIGCONT);
    let key = text.split_once("--key ").unwrap().1.split('`').next().unwrap();
    let (fine, text) = place.kin(&["submit", "trip", &trip("b"), "--key", key]);
    assert!(fine, "{text}");
    let runs = place.kin(&["runs"]).1;
    assert_eq!(runs.lines().count(), 1, "{runs}");
}

#[test]
fn a_key_that_names_another_job_is_refused() {
    let place = Place::up("used-key", 1, 0);
    assert!(place.kin(&["submit", "trip", &trip("a"), "--key=order-7"]).0);
    let (fine, text) = place.kin(&["submit", "trip", &trip("a"), "--key=order-7"]);
    assert!(fine && text.contains("there already"), "{text}");
    let bob = trip("a").replace("Ann", "Bob");
    for args in [["submit", "trip", &bob, "--key=order-7"], ["submit", "reader", &trip("a"), "--key=order-7"]] {
        let (fine, text) = place.kin(&args);
        assert!(!fine && text.contains("the key of run 1") && text.contains("for Ann"), "{text}");
    }
}

#[test]
fn a_key_that_looks_like_an_id_is_told_apart() {
    let place = Place::up("number", 1, 0);
    for key in ["k1", "k2", "2"] {
        assert!(place.kin(&["submit", "reader", "--key", key]).0);
    }
    let (_, text) = place.kin(&["show", "2"]);
    assert!(text.contains("run 2 (k2)") && text.contains("Run 3 has 2 as its key"), "{text}");
    let (_, text) = place.kin(&["show", "--key", "2"]);
    assert!(text.contains("run 3 (2)") && !text.contains("k2"), "{text}");
}

/// `kin runs | head`
#[test]
fn a_reader_who_has_seen_enough_is_no_reason_to_panic() {
    let place = Place::up("head", 1, 0);
    for command in ["runs", "status"] {
        place.kin(&["submit", "reader"]);
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let output = place.command(&[command]).stdout(writer).output().unwrap();
        assert_eq!((output.status.code(), String::from_utf8_lossy(&output.stderr).as_ref()), (Some(141), ""));
    }
}

/// Processes that are not in the books of the folder.
struct Strays(Vec<Child>);

impl Drop for Strays {
    fn drop(&mut self) {
        for child in &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[test]
fn a_reader_who_is_gone_does_not_end_what_runs_long() {
    let place = Place::up("unread", 1, 0);
    let page = place.0 .0.join("page.html");
    fs::write(&page, "").unwrap();
    let port = free_ports(1).unwrap().to_string();
    for name in ["ledger", "node1"] {
        place.signal(name, Signal::SIGKILL);
        until("its end", || place.pid(name).is_none());
    }
    let mut running = Strays(Vec::new());
    let lab = ["lab", "--port", &port, "--page", page.to_str().unwrap()];
    for command in [&["ledger"][..], &["node", "1"], &["worker", "1"], &lab] {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let mut command = place.command(command);
        running.0.push(command.stdout(writer.try_clone().unwrap()).stderr(writer).spawn().unwrap());
    }
    until("the page", || TcpStream::connect(format!("127.0.0.1:{port}")).is_ok());
    let (fine, text) = place.kin(&["submit", "trip", &trip("unread"), "--wait"]);
    assert!(fine, "{text}");
    assert!(running.0.iter_mut().all(|child| child.try_wait().unwrap().is_none()));
}

/// `kin worker --provider claude`, with a stand-in for `claude` that notes its environment and its folder. Its login is
/// in the file `login`. Without that it does not know the question.
fn worker_with_claude(place: &Place) -> Strays {
    let bin = place.0 .0.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let script = r#"#!/bin/sh
        case "$*" in *'auth status')
            login=$(cat "$NOTES/login") || { echo "error: unknown command 'auth'"; exit 1; }
            echo "{\"authMethod\":\"$login\",\"apiProvider\":\"firstParty\"}"; exit;; esac
        cat > "$NOTES/prompt"; env > "$NOTES/env"; stat -c '%a %n' "$PWD" > "$NOTES/folder"
        echo "$*" > "$NOTES/args"
        echo '{"is_error":false,"structured_output":{"text":"t","topics":["a","b","c"]},"usage":{}}'"#;
    fs::write(bin.join("claude"), script).unwrap();
    fs::set_permissions(bin.join("claude"), fs::Permissions::from_mode(0o755)).unwrap();
    let mut worker = place.command(&["worker", "1", "--provider=claude"]);
    worker.env("PATH", format!("{}:/usr/bin:/bin", bin.display())).env("NOTES", &place.0 .0);
    worker.env("TMPDIR", &place.0 .0).env_remove("XDG_RUNTIME_DIR");
    worker.env("ANTHROPIC_API_KEY", "k").env("ANTHROPIC_BASE_URL", "http://gateway");
    worker.env("CLAUDE_CODE_USE_BEDROCK", "1").env("ANTHROPIC_DEFAULT_HAIKU_MODEL", "mine");
    Strays(vec![worker.stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap()])
}

#[test]
fn a_worker_with_claude_uses_the_subscription_or_nothing() {
    let place = Place::up("subscription", 1, 0);
    let note = |name: &str| fs::read_to_string(place.0 .0.join(name)).unwrap_or_default();
    let log_in = |with: &str| fs::write(place.0 .0.join("login"), with).unwrap();
    log_in("claude.ai");
    let _worker = worker_with_claude(&place);
    let (fine, text) = place.kin(&["submit", "research", "--wait"]);
    assert!(fine, "{text}");
    let env = note("env");
    assert!(env.contains("ANTHROPIC_DEFAULT_HAIKU_MODEL=mine"), "{env}");
    for name in ["ANTHROPIC_API_KEY", "ANTHROPIC_BASE_URL", "CLAUDE_CODE_USE_BEDROCK"] {
        assert!(!env.contains(name), "{name}");
    }
    // Claude Code takes settings from the folder it is in, and those can send the login to somebody else.
    let folder = note("folder");
    assert!(folder.starts_with("700 ") && folder.contains("/kintsugi-"), "{folder}");
    // Those of the user can do that too, and no hook looks for it here.
    assert!(note("args").contains("--setting-sources project "), "{}", note("args"));

    // Somebody logs in with something else while the worker runs.
    fs::remove_file(place.0 .0.join("prompt")).unwrap();
    log_in("api_key");
    let (fine, text) = place.kin(&["submit", "research", "--key=refused"]);
    assert!(fine, "{text}");
    until("the reason", || place.kin(&["show", "--key", "refused"]).1.contains("would bill an API key"));
    assert_eq!(note("prompt"), "");

    // Unlike a session of `kin run`, the answer to a single question does not tell who paid for it.
    fs::remove_file(place.0 .0.join("login")).unwrap();
    let (fine, text) = place.kin(&["submit", "research", "--key=unsure"]);
    assert!(fine, "{text}");
    until("the reason", || {
        assert_eq!(note("prompt"), "", "it asked without knowing who pays");
        place.kin(&["show", "--key", "unsure"]).1.contains("did not say which login")
    });
}

#[test]
fn a_submission_that_waits_says_what_for_and_outlasts_an_outage() {
    let place = Place::up("waits", 1, 1);
    let (mut paused, said) = follow(&place, &["submit", "research", "--budget=1", "--wait"]);
    until("a word about the budget", || said().contains("budget of 1 tokens is used up"));
    let text = said();
    // A default cluster has a run of that number too, so the command names this one.
    let here = format!("kin signal --home '{}' ", place.0 .0.display());
    let command: Vec<_> = text.split_once(&here).expect(&text).1.split_whitespace().take(3).collect();
    assert!(place.kin(&["show", command[0]]).1.contains(&here));
    place.signal("node1", Signal::SIGSTOP);
    until("a word about the silence", || said().contains("was accepted"));
    assert!(paused.try_wait().unwrap().is_none(), "{}", said());
    place.signal("node1", Signal::SIGCONT);
    until("the end of the silence", || said().contains("answers again"));
    let (fine, text) = place.kin(&[&["signal"][..], &command].concat());
    assert!(fine, "{text}");
    assert!(paused.wait().unwrap().success(), "{}", said());
}

/// Frozen, it does not even hang up on the workers that wait at its door.
#[tokio::test(flavor = "multi_thread")]
async fn idle_workers_soon_leave_a_leader_that_is_frozen() {
    let place = Place::up("idle", 3, 2);
    let mut client = place.client();
    let leader = async || {
        let client = place.client();
        loop {
            for id in 1..=3 {
                let status = client.status(id, Duration::from_millis(200)).await;
                if let Some(status) = status.ok().filter(|s| s.node.role == "leader" && s.workers.len() == 2) {
                    return status.node.id;
                }
            }
        }
    };
    let old = leader().await;
    place.signal(&format!("node{old}"), Signal::SIGSTOP);
    let begun = Instant::now();
    let (run, _) = client.submit("job", "reader", "{}", TOKEN_BUDGET).await.unwrap();
    while client.run(run).await.unwrap().unwrap().epoch == 0 {
        assert!(begun.elapsed() < Duration::from_secs(14), "nobody took it");
        sleep(Duration::from_millis(50)).await;
    }
}

/// Two clusters that were given the same ports, as with the default.
#[test]
fn a_cluster_does_not_move_into_the_ports_of_another() {
    let (a, b) = (Place::up("ports-a", 1, 1), Place::new("ports-b"));
    b.0.save(&Cluster { id: 5, ..a.0.load().unwrap() }).unwrap();
    a.signal("ledger", Signal::SIGKILL);
    let (fine, text) = b.kin(&["up", "--workers=1"]);
    assert!(!fine && text.contains("in use"), "{text}");
    assert_eq!(b.alive(), 0, "it left something in the way of the other");
    let (fine, text) = a.kin(&["up", "--workers=1"]);
    assert!(fine && text.contains("started 1 process,"), "{text}");
}

#[test]
fn a_ledger_that_cannot_write_ends_and_the_next_start_replaces_it() {
    let place = Place::up("full", 1, 1);
    place.signal("ledger", Signal::SIGKILL);
    until("the ledger to end", || place.pid("ledger").is_none());
    // Every file of this process may have 4 KB, as if its disk were full.
    let script = "trap '' XFSZ; ulimit -f 4; exec \"$0\" --home \"$1\" ledger --pid-file \"$2\"";
    let mut full = Process::new("bash");
    full.args(["-c", script, KIN]).arg(&place.0 .0).arg(place.0.pid("ledger"));
    let mut full: Child =
        full.stdout(Stdio::null()).stderr(File::create(place.0.log("full")).unwrap()).spawn().unwrap();
    for n in 0..12 {
        place.kin(&["submit", "trip", &trip(&format!("b{n}"))]);
    }
    until("the ledger to give up", || full.try_wait().unwrap().is_some());
    let said = fs::read_to_string(place.0.log("full")).unwrap();
    assert!(said.contains("could not write"), "{said}");
    let (fine, text) = place.kin(&["up", "--workers=1"]);
    assert!(fine && text.contains("started 1 process,"), "{text}");
    until("all trips", || place.kin(&["runs"]).1.matches("done").count() == 12);
}

/// Somebody who tries a cluster has to see from the end of a trip that the cluster works.
#[tokio::test(flavor = "multi_thread")]
async fn a_trip_without_an_input_can_be_paid() {
    let place = Place::up("paid", 1, 3);
    for _ in 0..25 {
        let (fine, text) = place.kin(&["submit", "trip"]);
        assert!(fine, "{text}");
    }
    let over = |runs: String| runs.matches("done").count() + runs.matches("failed").count();
    until("all trips", || over(place.kin(&["runs", "--limit", "100"]).1) == 25);
    let runs = place.client().runs(100).await.unwrap();
    let booking = |run: &Run| serde_json::from_str::<Value>(&run.input).unwrap()["booking"].clone();
    for run in &runs {
        // By a rare chance two trips get the same number, and then they share the money of one.
        let alone = runs.iter().filter(|other| booking(other) == booking(run)).count() == 1;
        assert!(!alone || matches!(&run.status, RunStatus::Done(Ok(_))), "{:?}", run.status);
    }
}

/// Every step of such a run is refused, again and again, unless the worker ends it.
#[tokio::test(flavor = "multi_thread")]
async fn what_is_too_large_for_the_journal_fails_and_the_money_comes_back() {
    let place = Place::up("large", 1, 1);
    let mut client = place.client();
    let booking = "\"".repeat(100_000);
    let question = json!({ "question": "x".repeat(400_000) }).to_string();
    let (trip, _) = client.submit("trip", "trip", &trip(&booking), TOKEN_BUDGET).await.unwrap();
    let (research, _) = client.submit("research", "research", &question, TOKEN_BUDGET).await.unwrap();
    let mut ended = Vec::new();
    for id in [trip, research] {
        let deadline = Instant::now() + Duration::from_secs(20);
        ended.push(loop {
            let run = client.run(id).await.unwrap().unwrap();
            if let Run { status: RunStatus::Done(result), .. } = &run {
                assert!(result.as_ref().is_err_and(|why| why.contains("too many bytes")), "{result:?}");
                break run;
            }
            assert!(Instant::now() < deadline, "epoch {}, {} steps", run.epoch, run.journal.len());
            sleep(Duration::from_millis(50)).await;
        });
    }
    let steps: Vec<_> = ended[0].journal.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(steps, ["bank:hold:flight", "bank:hold:hotel", "bank:pay", "bank:release:hotel", "bank:release:flight"]);
    let [step] = ended[1].journal.as_slice() else { panic!("{} steps", ended[1].journal.len()) };
    // The scripted model is overloaded in 3 of 100 calls, and then it is right to ask it again.
    assert!(step.attempts <= 3, "the model was asked again for what is too large");
    place.kin(&["down"]);
    let audit = Ledger::open(place.0.ledger()).unwrap().audit().unwrap();
    assert_eq!(audit.lines.iter().filter(|l| matches!(l.event, Event::Transfer { .. })).count(), 4);
    assert!(audit.balances.iter().all(|(account, cents)| *cents == 0 || !account.starts_with("hold|")));
}

/// A run that goes from hand to hand after a step was too large: the next worker reads the note in the journal.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_with_a_note_in_its_journal_can_be_taken_over() {
    let place = Place::up("note", 1, 1);
    let mut client = place.client();
    let (run, _) = client.submit("t", "trip", &trip(&"x".repeat(400_000)), TOKEN_BUDGET).await.unwrap();
    // Kills the worker over and over until the run is over, so some takeover comes after the note.
    let deadline = Instant::now() + Duration::from_secs(40);
    let mut kills = 0;
    let ended = loop {
        let seen = client.run(run).await.unwrap().unwrap();
        if seen.ended_at.is_some() {
            break seen;
        }
        if seen.journal.len() > 2 + kills {
            place.signal("worker1", Signal::SIGKILL);
            until("the worker to end", || place.pid("worker1").is_none());
            assert!(place.kin(&["up", "--workers=1"]).0);
            kills += 1;
        }
        assert!(Instant::now() < deadline, "{} steps", seen.journal.len());
    };
    assert_eq!((ended.journal.len(), &ended.journal[4].name[..]), (5, "bank:release:flight"), "{:?}", ended.status);
}

/// The node hangs up in the middle of a request that is too large, so its answer could get lost.
#[tokio::test(flavor = "multi_thread")]
async fn a_request_over_the_limit_never_leaves_the_client() {
    let place = Place::up("limit", 1, 0);
    let mut client = place.client();
    let refused = client.submit("a", "reader", &"x".repeat(1 << 20), 1).await.unwrap_err();
    assert!(refused.to_string().contains("are allowed"), "{refused}");
    client.submit("b", "reader", "{}", 1).await.unwrap();
    let Reply::Assigned(Some(a)) = client.poll(1, &[], 60_000, Duration::ZERO).await.unwrap() else { panic!() };
    let input = "x".repeat(1 << 20);
    let begin =
        Command::StepBegin { run: a.run, epoch: a.epoch, seq: 0, name: "a".into(), kind: StepKind::Keyed, input };
    assert!(client.call(begin).await.is_err());
    // The connection is as good as before.
    client.stats().await.unwrap();
}

/// Connections on which nobody ever says anything, more than the process may have files.
#[tokio::test(flavor = "multi_thread")]
async fn silent_connections_do_not_shut_everybody_else_out() {
    let place = Place::up("silent", 1, 0);
    place.signal("node1", Signal::SIGKILL);
    until("the node to end", || place.pid("node1").is_none());
    let mut node = Process::new("bash");
    let script = "ulimit -n 64; exec \"$0\" --home \"$1\" node 1 --snapshot-every 5 --pid-file \"$2\"";
    node.args(["-c", script, KIN]).arg(&place.0 .0).arg(place.0.pid("node1")).stdout(Stdio::null());
    let mut node = node.spawn().unwrap();
    let mut client = place.client();
    client.stats().await.unwrap();
    let address = &place.0.load().unwrap().nodes[0].http;
    let silent: Vec<_> = (0..80).map(|_| TcpStream::connect(address).unwrap()).collect();
    for n in 0..20 {
        client.submit(&n.to_string(), "reader", "{}", 1).await.unwrap();
    }
    assert!(node.try_wait().unwrap().is_none(), "the node gave up");
    drop(silent);
    place.kin(&["down"]);
    node.wait().unwrap();
}

/// Clients that were frozen in the middle of a request, more of them than the node has places.
#[tokio::test(flavor = "multi_thread")]
async fn half_a_request_does_not_keep_its_place() {
    let place = Place::up("half", 1, 0);
    place.signal("node1", Signal::SIGKILL);
    until("the node to end", || place.pid("node1").is_none());
    let mut node = Process::new("bash");
    let script = "ulimit -n 64; exec \"$0\" --home \"$1\" node 1 --pid-file \"$2\"";
    node.args(["-c", script, KIN]).arg(&place.0 .0).arg(place.0.pid("node1")).stdout(Stdio::null());
    let mut node = node.spawn().unwrap();
    let mut client = place.client();
    client.stats().await.unwrap();
    let (address, token) = (&place.0.load().unwrap().nodes[0].http, cluster::token(&place.0.token()).unwrap());
    let half = format!(
        "POST /v1/call HTTP/1.1\r\nhost: x\r\nauthorization: Bearer {token}\r\ncontent-type: application/json\r\n\
         content-length: 1000\r\n\r\n{{"
    );
    let ask = |_| {
        let mut stream = TcpStream::connect(address).unwrap();
        stream.write_all(half.as_bytes()).unwrap();
        stream
    };
    let halves: Vec<_> = (0..40).map(ask).collect();
    let mut other = place.client().patience(Duration::from_secs(25));
    other.stats().await.unwrap();
    // This one kept its connection all the time.
    client.stats().await.unwrap();
    drop(halves);
    place.kin(&["down"]);
    node.wait().unwrap();
}

#[test]
fn a_peer_port_that_others_can_reach_has_to_be_asked_for() {
    let place = Place::new("open");
    let mut cluster = Cluster::local(1, free_ports(3).unwrap()).unwrap();
    cluster.nodes[0].peer = cluster.nodes[0].peer.replace("127.0.0.1", "0.0.0.0");
    place.0.save(&cluster).unwrap();
    let (fine, text) = place.kin(&["node", "1", "--init"]);
    assert!(!fine && text.contains("--trusted-network"), "{text}");
    let mut node = place.command(&["node", "1", "--init", "--trusted-network"]).stdout(Stdio::null()).spawn().unwrap();
    until("the node to answer", || TcpStream::connect(&cluster.nodes[0].http).is_ok());
    node.kill().unwrap();
    node.wait().unwrap();
}

/// The system says only that there is no way, not which one.
#[test]
fn a_folder_that_cannot_be_made_is_named() {
    let file = Place::new("no-folder").0 .0.join("file");
    File::create(&file).unwrap();
    let inside = file.join("inside").display().to_string();
    for args in [&["up", "--home", &inside][..], &["run", "--data", &inside, "--key", "k", "--", "goal"]] {
        let (fine, text) = told(Process::new(KIN).args(args).output().unwrap());
        assert!(!fine && text.contains(&format!("{inside}: ")), "{args:?}: {text}");
    }
}

/// Whoever ends the torture with `kill -9` does not want its processes to stay, frozen ones included.
#[cfg(target_os = "linux")]
#[test]
fn torture_takes_its_processes_along() {
    let temporary: PathBuf = Place::new("tortured").0 .0.clone();
    let mut torture = Process::new(KIN);
    torture.args(["torture", "--minutes=1", "--seed=3"]).env("TMPDIR", &temporary);
    // Nor does a reader who is gone end it.
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let mut torture = torture.stdout(writer).spawn().unwrap();
    let children = || {
        let mut found = Vec::new();
        for process in fs::read_dir("/proc").unwrap().filter_map(|p| p.ok()) {
            let line = fs::read(process.path().join("cmdline")).unwrap_or_default();
            if String::from_utf8_lossy(&line).contains(temporary.to_str().unwrap()) {
                found.push(process.file_name().to_string_lossy().parse::<u32>().unwrap());
            }
        }
        found
    };
    until("all processes", || children().len() == 14);
    thread::sleep(Duration::from_secs(1));
    cluster::signal(children()[0], Signal::SIGSTOP).unwrap();
    torture.kill().unwrap();
    torture.wait().unwrap();
    until("the end of its processes", || children().is_empty());
}
