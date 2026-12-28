//! The real binary: processes, sockets, files, `kill -9`.
use kintsugi_core::engine::{
    Command, Envelope, Query, QueryReply, Reply, Run, RunStatus, StepKind, StepRecord, StepState,
};
use kintsugi_core::raft::{Entry, HardState, Msg, NodeId, Payload, Writes};
use kintsugi_node::client::{Client, Error};
use kintsugi_node::cluster::{self, free_ports, Cluster, Home};
use kintsugi_node::crc::crc32c;
use kintsugi_node::ledger::{self, Event, Line, Mail, Opening, Transfer, TransferReply};
use kintsugi_node::server::Call;
use kintsugi_node::storage::{Options, Storage};
use kintsugi_node::torture::audit;
use kintsugi_node::wire::{read_frame, write_frame, Hello, VERSION};
use kintsugi_sim::agents::TOKEN_BUDGET;
use reqwest::{redirect::Policy, StatusCode};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::future::Future;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::process::{Child, Command as Process, Output, Stdio};
use std::time::{Duration, Instant, SystemTime};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{sleep, timeout};

const KIN: &str = env!("CARGO_BIN_EXE_kin");

fn folder(name: &str) -> PathBuf {
    let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(&path).unwrap();
    path
}

fn kin(home: &Path, args: &[&str]) -> Output {
    Process::new(KIN).arg("--home").arg(home).args(args).output().unwrap()
}

fn text(output: &Output) -> String {
    [&output.stdout[..], &output.stderr[..]].map(String::from_utf8_lossy).concat()
}

/// Nodes started one by one, killed when the test ends.
struct Nodes {
    home: Home,
    cluster: Cluster,
    token: String,
    running: BTreeMap<NodeId, Child>,
}

impl Drop for Nodes {
    fn drop(&mut self) {
        for child in self.running.values_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Nodes {
    fn start(name: &str, nodes: u8) -> Nodes {
        let home = Home(folder(name));
        let cluster = Cluster::local(nodes, free_ports(2 * u16::from(nodes) + 1).unwrap()).unwrap();
        home.save(&cluster).unwrap();
        let token = cluster::token(&home.token()).unwrap();
        let mut all = Nodes { home, cluster, token, running: BTreeMap::new() };
        for id in 1..=nodes {
            all.run(id, &["--init", "--snapshot-every=20"]);
        }
        all
    }

    /// One node that does not run yet and has as many runs in its log, of 1 MB each.
    fn with_much_state(name: &str, runs: u64) -> Nodes {
        let home = Home(folder(name));
        let cluster = Cluster::local(1, free_ports(3).unwrap()).unwrap();
        home.save(&cluster).unwrap();
        let token = cluster::token(&home.token()).unwrap();
        let options = Options { init: true, ..Options::new(cluster.id, 1) };
        let (mut storage, _) = Storage::open(home.node(1), options).unwrap();
        let input = "x".repeat(1_000_000);
        let submit =
            |n: u64| Command::Submit { key: n.to_string(), agent: "a".into(), input: input.clone(), token_budget: 1 };
        let entry = |n| {
            let envelope = Envelope { client: 0, seq: 0, now: 1, cmd: submit(n) };
            Entry { term: 1, index: n, payload: Payload::Cmd(envelope) }
        };
        let hard_state = Some(HardState { term: 1, voted_for: Some(1) });
        storage.save(&Writes { hard_state, entries: (1..=runs).map(entry).collect(), ..Writes::default() }).unwrap();
        Nodes { home, cluster, token, running: BTreeMap::new() }
    }

    /// One node with a run. An earlier leader was an hour ahead of its clock.
    async fn with_a_late_clock(name: &str) -> Nodes {
        let mut nodes = Nodes::start(name, 1);
        nodes.client().submit("job", "refund", "{}", 5).await.unwrap();
        nodes.kill(1);
        let (mut storage, durable) = Storage::open(nodes.home.node(1), Options::new(nodes.cluster.id, 1)).unwrap();
        let hour = SystemTime::UNIX_EPOCH.elapsed().unwrap() + Duration::from_secs(3600);
        let tick = Envelope { client: 0, seq: 0, now: hour.as_millis() as u64, cmd: Command::Tick };
        let Entry { term, index, .. } = *durable.entries.last().unwrap();
        let entry = Entry { term, index: index + 1, payload: Payload::Cmd(tick) };
        storage.save(&Writes { entries: vec![entry], ..Writes::default() }).unwrap();
        drop(storage);
        nodes.run(1, &[]);
        nodes
    }

    /// The first look of the live stream of this node.
    async fn view(&self, id: NodeId) -> Value {
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let mut stream = http.get(self.url(id, "/v1/live")).bearer_auth(&self.token).send().await.unwrap();
        assert_eq!(stream.headers()["content-type"], "text/event-stream");
        let mut text = String::new();
        loop {
            text += std::str::from_utf8(&stream.chunk().await.unwrap().unwrap()).unwrap();
            if let Some((event, _)) = text.split_once("\n\n") {
                return serde_json::from_str(event.trim_start_matches("data:")).unwrap();
            }
        }
    }

    fn run(&mut self, id: NodeId, extra: &[&str]) {
        let mut command = Process::new(KIN);
        command.arg("--home").arg(&self.home.0).args(["node", &id.to_string()]).args(extra);
        self.running.insert(id, command.stdout(Stdio::null()).spawn().unwrap());
    }

    fn kill(&mut self, id: NodeId) {
        let mut child = self.running.remove(&id).unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
    }

    fn client(&self) -> Client {
        Client::new(&self.cluster, &self.token)
    }

    async fn leader(&self) -> NodeId {
        let client = self.client();
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            for id in self.running.keys() {
                if let Ok(status) = client.status(*id, Duration::from_secs(1)).await {
                    if status.node.role == "leader" {
                        return *id;
                    }
                }
            }
            sleep(Duration::from_millis(50)).await;
        }
        panic!("nobody leads");
    }

    fn url(&self, id: NodeId, path: &str) -> String {
        format!("http://{}{path}", self.cluster.member(id).unwrap().http)
    }
}

fn submit(key: &str) -> Command {
    Command::Submit { key: key.into(), agent: "refund".into(), input: "{}".into(), token_budget: 5 }
}

#[tokio::test(flavor = "multi_thread")]
async fn up_runs_agents_and_down_stops_only_its_own() {
    let home = folder("up");
    let port = free_ports(7).unwrap().to_string();
    let up = ["up", "--nodes=3", "--workers=2", "--port", &port];
    let started = kin(&home, &up);
    assert!(started.status.success(), "{}", text(&started));
    assert!(text(&started).contains("started 6 processes"));
    assert!(text(&kin(&home, &up)).contains("started 0 processes"));

    // A mail and a transfer, end to end.
    let claim =
        json!({ "order": "KZ-1000", "customer": "Ada", "email": "a@example.com", "reason": "cracked", "cents": 9 });
    let refund = kin(&home, &["submit", "refund", &claim.to_string(), "--key=ada", "--wait"]);
    assert!(text(&refund).contains("for Ada"), "{}", text(&refund));
    let again = kin(&home, &["submit", "refund", &claim.to_string(), "--key=ada"]);
    assert!(text(&again).contains("there already"), "{}", text(&again));
    assert!(text(&kin(&home, &["show", "ada"])).contains("model:decide"));
    assert!(text(&kin(&home, &["status"])).contains("leader"));

    // A pid file whose process is long gone, with a number that belongs to somebody else now.
    let mut bystander = Process::new("sleep").arg("60").spawn().unwrap();
    fs::write(home.join("worker9.pid"), bystander.id().to_string()).unwrap();
    let stopped = kin(&home, &["down"]);
    assert!(text(&stopped).contains("stopped 6 processes"), "{}", text(&stopped));
    assert!(bystander.try_wait().unwrap().is_none(), "down killed a stranger");
    bystander.kill().unwrap();
    bystander.wait().unwrap();
    assert!(!kin(&home, &["status"]).status.success());

    // Everything is still there, and a clean stop is not counted as a crash.
    fs::remove_dir_all(home.join("node2")).unwrap();
    let port_is_kept = kin(&home, &["up", "--workers=0"]);
    let lost = text(&port_is_kept);
    assert!(lost.contains("node2") && lost.contains("disk was lost"), "a node without its disk came back: {lost}");
    let shown = text(&kin(&home, &["show", "ada", "--json"]));
    assert!(shown.contains("\"model:decide\""), "{shown}");
    let status = Client::new(&Home(home.clone()).load().unwrap(), &cluster::token(&home.join("token")).unwrap())
        .status(1, Duration::from_secs(2))
        .await
        .unwrap();
    assert_eq!(status.node.crashes, 0);
    assert!(text(&kin(&home, &["down"])).contains("stopped 3 processes"));
}

/// Run 1 exists on both sides. Only the caller can know which one is meant.
#[test]
fn a_signal_goes_to_the_store_that_was_named() {
    let data = folder("signal");
    let signal = |args: &[&str]| {
        let mut command = Process::new(KIN);
        command.env_remove("KIN_HOME").env("XDG_DATA_HOME", &data).args(["signal", "1", "approve", "yes"]);
        text(&command.args(args).output().unwrap())
    };
    let root = data.join("kintsugi");
    assert!(signal(&[]).contains("no such run"), "without a cluster it is about the local store");
    fs::create_dir_all(root.join("cluster")).unwrap();
    let cluster = Cluster::local(1, free_ports(3).unwrap()).unwrap();
    Home(root.join("cluster")).save(&cluster).unwrap();
    assert!(signal(&[]).contains("which run 1?"));
    assert!(signal(&["--data", root.to_str().unwrap()]).contains("no such run"));
    assert!(signal(&["--home", root.join("cluster").to_str().unwrap()]).contains("the cluster does not answer"));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_log_survives_every_leader_in_turn() {
    let mut nodes = Nodes::start("leaders", 3);
    let mut client = nodes.client();
    let mut runs = Vec::new();
    for round in 0..4 {
        for i in 0..15 {
            let key = format!("{round}/{i}");
            let (run, existing) = client.submit(&key, "refund", "{}", 1).await.unwrap();
            assert!(!existing);
            runs.push((key, run));
        }
        let leader = nodes.leader().await;
        nodes.kill(leader);
        // Two of three are a majority: this waits for the election and no longer.
        client.submit(&format!("without {leader}"), "refund", "{}", 1).await.unwrap();
        nodes.run(leader, &["--snapshot-every=20"]);
    }
    for (key, id) in &runs {
        assert_eq!(client.run_by_key(key).await.unwrap().unwrap().id, *id);
    }
    // The ones that were killed catch up, by log or by snapshot, and end in the same state.
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let mut states = Vec::new();
        for id in 1..=3 {
            let status = client.fingerprint(id, Duration::from_secs(1)).await;
            states.push(status.map(|s| (s.node.applied, s.node.digest, s.node.first_index > 1)).ok());
        }
        if states.iter().all(|s| s.is_some() && *s == states[0]) {
            assert_eq!(states[0].as_ref().unwrap().1.len(), 16);
            assert!(states[0].as_ref().unwrap().2, "nobody ever took a snapshot");
            break;
        }
        assert!(Instant::now() < deadline, "{states:?}");
        sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_api_keeps_strangers_out_and_sends_others_to_the_leader() {
    let nodes = Nodes::start("api", 3);
    let leader = nodes.leader().await;
    let follower = (1..=3).find(|id| *id != leader).unwrap();
    let http = reqwest::Client::builder().redirect(Policy::none()).no_proxy().build().unwrap();
    let call = Call { client: 7, seq: 1, cmd: submit("a"), wait_ms: 0 };
    let post = |node, token: &str, body: String| {
        let request = http.post(nodes.url(node, "/v1/call")).bearer_auth(token);
        request.header("content-type", "application/json").body(body).send()
    };
    let body = serde_json::to_string(&call).unwrap();

    for token in ["", "wrong", &nodes.token[1..]] {
        let stranger = post(leader, token, body.clone()).await.unwrap();
        assert_eq!(stranger.status(), StatusCode::UNAUTHORIZED);
        // Its body was not read, so nobody may send another request after it.
        assert_eq!(stranger.headers()["connection"], "close");
    }
    let live = http.get(nodes.url(leader, "/v1/live")).send().await.unwrap();
    assert_eq!(live.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(fs::metadata(nodes.home.token()).unwrap().permissions().mode() & 0o777, 0o600);

    let large = post(leader, &nodes.token, " ".repeat(2 << 20)).await;
    assert!(large.is_err() || large.unwrap().status() == StatusCode::PAYLOAD_TOO_LARGE);
    let nobody = serde_json::to_string(&Call { client: 0, ..call.clone() }).unwrap();
    assert_eq!(post(leader, &nodes.token, nobody).await.unwrap().status(), StatusCode::UNPROCESSABLE_ENTITY);

    let elsewhere = post(follower, &nodes.token, body.clone()).await.unwrap();
    assert_eq!(elsewhere.status(), StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(elsewhere.headers()["location"], nodes.url(leader, "/v1/call"));

    // The same request twice is one request, and an older one is not a new one. On a busy machine somebody else may lead
    // by now, or nobody for a moment.
    let mut answers = Vec::new();
    for node in std::iter::once(leader).chain((1..=3).cycle().take(300)) {
        let answer = post(node, &nodes.token, body.clone()).await.unwrap();
        if answer.status().is_success() {
            answers.push(answer.json::<Reply>().await.unwrap());
        } else {
            sleep(Duration::from_millis(50)).await;
        }
        if answers.len() == 2 {
            break;
        }
    }
    assert_eq!(answers, vec![Reply::Submitted { run: 1, existing: false }; 2]);
    let mut wrong = Client::new(&nodes.cluster, "wrong");
    assert!(matches!(wrong.stats().await, Err(Error::Refused(_))));
}

/// A program of somebody else on the ports of a dead node, which it holds until it is dropped.
struct Listener {
    http: TcpListener,
    peer: TcpListener,
}

impl Listener {
    async fn instead_of(nodes: &mut Nodes, id: NodeId) -> Listener {
        nodes.kill(id);
        let member = nodes.cluster.member(id).unwrap();
        cluster::check_free(&[&member.http, &member.peer]).unwrap();
        let [http, peer] = [&member.http, &member.peer].map(TcpListener::bind);
        Listener { http: http.await.unwrap(), peer: peer.await.unwrap() }
    }

    /// Takes one request and gives this answer to it. Returns the request. One that breaks off does not count.
    async fn hears(&self, status: &str, body: &str) -> String {
        let length = body.len();
        let answer = format!("HTTP/1.1 {status}\r\ncontent-length: {length}\r\nconnection: close\r\n\r\n{body}");
        loop {
            let (mut stream, _) = self.http.accept().await.unwrap();
            let Some(request) = whole_request(&mut stream).await else { continue };
            if stream.write_all(answer.as_bytes()).await.is_ok() {
                return request;
            }
        }
    }

    /// Gives this answer to every request until `done` is through. Returns the requests and what came of `done`.
    async fn hears_until<T>(&self, done: impl Future<Output = T>, status: &str, body: &str) -> (Vec<String>, T) {
        let (mut heard, mut done) = (Vec::new(), pin!(done));
        loop {
            tokio::select! {
                request = self.hears(status, body) => heard.push(request),
                came = &mut done => return (heard, came),
            }
        }
    }
}

async fn whole_request(stream: &mut TcpStream) -> Option<String> {
    let (mut text, mut piece) = (Vec::new(), [0; 4096]);
    loop {
        let read = stream.read(&mut piece).await.ok().filter(|read| *read > 0)?;
        text.extend(&piece[..read]);
        let text = String::from_utf8_lossy(&text);
        let Some((head, body)) = text.split_once("\r\n\r\n") else { continue };
        let length = head.lines().find_map(|l| l.strip_prefix("content-length: ")).map_or(0, |n| n.parse().unwrap());
        if body.len() >= length {
            return Some(text.into_owned());
        }
    }
}

/// Sends these bytes as they are, and returns the first line of the answer.
async fn send_again(address: &str, request: &str) -> String {
    let mut stream = TcpStream::connect(address).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let (mut answer, mut piece) = (Vec::new(), [0; 4096]);
    while !answer.contains(&b'\n') {
        let read = stream.read(&mut piece).await.unwrap();
        answer.extend(&piece[..read]);
    }
    String::from_utf8_lossy(&answer).lines().next().unwrap().to_owned()
}

#[tokio::test(flavor = "multi_thread")]
async fn whoever_listens_for_a_dead_node_is_not_given_the_token() {
    let mut nodes = Nodes::start("listener", 3);
    let old = nodes.leader().await;
    let mut client = nodes.client();
    let (run, _) = client.submit("before", "refund", "{}", 1).await.unwrap(); // from now on it knows who leads
    let listener = Listener::instead_of(&mut nodes, old).await;

    // It says yes to whatever comes. That does not count, and the request goes to the new leader.
    let yes = serde_json::to_string(&Reply::Submitted { run: 77, existing: false }).unwrap();
    let submit = client.submit("after", "refund", "{}", 1);
    let (mut heard, second) = listener.hears_until(submit, "200 OK", &yes).await;
    assert_eq!(second.unwrap(), (run + 1, false));

    // Mostly the call itself. If the client sees first that its connection is gone, it asks everybody who leads.
    assert!(!heard.is_empty() && heard.iter().all(|h| !h.contains(&nodes.token)), "{heard:?}");

    // What it heard was meant for the dead node, and opens no other one.
    let other = nodes.running.keys().next().unwrap();
    let other = &nodes.cluster.member(*other).unwrap().http;
    for request in &heard {
        assert_eq!(send_again(other, request).await, "HTTP/1.1 401 Unauthorized");
    }

    // Nor may it send us away: with a plain refusal, a call to the cluster would end here.
    let status = client.status(old, Duration::from_secs(5));
    let (more, status) = listener.hears_until(status, "401 Unauthorized", "{}").await;
    assert!(more.iter().all(|h| !h.contains(&nodes.token)) && matches!(status, Err(Error::Refused(_))), "{more:?}");
    client.stats().await.unwrap();

    // Once the node is back, a request that it never got still counts: as it is, and once.
    heard.clear();
    while heard.len() < 2 {
        let status = client.status(old, Duration::from_secs(5));
        heard.extend(listener.hears_until(status, "200 OK", "{}").await.0);
    }
    drop(listener);
    nodes.run(old, &["--snapshot-every=20"]);
    let deadline = Instant::now() + Duration::from_secs(20);
    while client.status(old, Duration::from_secs(1)).await.is_err() {
        assert!(Instant::now() < deadline, "the node does not come back");
        sleep(Duration::from_millis(50)).await;
    }
    let old = &nodes.cluster.member(old).unwrap().http;
    let (head, _) = heard[0].split_once("\r\n\r\n").unwrap();
    let changed = format!("{head}\r\ncontent-length: 2\r\n\r\n{{}}");
    assert_eq!(send_again(old, &changed).await, "HTTP/1.1 401 Unauthorized", "another body");
    let again = [send_again(old, &heard[1]).await, send_again(old, &heard[1]).await];
    assert_eq!(again, ["HTTP/1.1 200 OK", "HTTP/1.1 401 Unauthorized"]);
}

/// While the others are down as well, for example until the next `kin up`. A worker that is refused ends.
#[tokio::test(flavor = "multi_thread")]
async fn a_stranger_who_turns_us_away_does_not_speak_for_the_cluster() {
    let mut nodes = Nodes::start("refusal", 3);
    nodes.leader().await;
    let listener = Listener::instead_of(&mut nodes, 3).await;
    nodes.kill(1);
    nodes.kill(2);
    let mut client = nodes.client().patience(Duration::from_secs(1));
    let (_, answer) = listener.hears_until(client.stats(), "401 Unauthorized", "{}").await;
    assert!(matches!(answer, Err(Error::Unavailable(_))), "{answer:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_id_of_the_cluster_does_not_make_a_peer() {
    let mut nodes = Nodes::start("impostor", 3);
    let leader = nodes.leader().await;
    let dead = (1..=3).find(|id| *id != leader).unwrap();
    let listener = Listener::instead_of(&mut nodes, dead).await;
    let hello = |to| Hello { version: VERSION, cluster: nodes.cluster.id, from: dead, to };

    // The leader calls. Whoever knows the id of the cluster can answer, and is told nothing of what is in the log.
    let (mut called, from) = loop {
        let (mut stream, _) = listener.peer.accept().await.unwrap();
        if let Ok(Some(Hello { from, .. })) = read_frame(&mut stream, 64).await {
            break (stream, from);
        }
    };
    write_frame(&mut called, &hello(from)).await.unwrap();
    let mut told = Vec::new();
    let _ = timeout(Duration::from_secs(3), called.read_to_end(&mut told)).await;
    assert!(told.len() < 100, "it was sent {} bytes", told.len());

    // It calls a living node itself, and asks for votes in a term that would unseat every leader.
    let client = nodes.client();
    let mut stream = TcpStream::connect(&nodes.cluster.member(leader).unwrap().peer).await.unwrap();
    write_frame(&mut stream, &hello(leader)).await.unwrap();
    for _ in 0..20 {
        let _ = write_frame(&mut stream, &Msg::Vote { term: 9_999, last_index: 9_999, last_term: 9_999 }).await;
        sleep(Duration::from_millis(50)).await;
    }
    for id in nodes.running.keys() {
        let term = client.status(*id, Duration::from_secs(2)).await.unwrap().node.term;
        assert!(term < 9_999, "node {id} took a message from a stranger");
    }
}

/// The bank as well: a listener on its port that says yes would make a worker write down payments that never happened.
#[tokio::test(flavor = "multi_thread")]
async fn a_stranger_is_not_taken_for_the_ledger() {
    let nodes = Nodes::start("no-ledger", 1);
    let stranger = TcpListener::bind(&nodes.cluster.ledger).await.unwrap();
    let listener = Listener { http: stranger, peer: TcpListener::bind("127.0.0.1:0").await.unwrap() };
    let answers = ledger::answers(&nodes.cluster.ledger, &nodes.token, Duration::from_secs(5));
    let (heard, believed) = tokio::join!(listener.hears("200 OK", ""), answers);
    assert!(!believed && !heard.contains(&nodes.token), "{heard}");

    let mut worker = Process::new(KIN);
    worker.arg("--home").arg(&nodes.home.0).args(["worker", "1"]).stdout(Stdio::null());
    let mut worker = worker.spawn().unwrap();
    let mut client = nodes.client();
    let claim =
        json!({ "order": "KZ-1", "customer": "Ada", "email": "a@example.com", "reason": "cracked", "cents": 9 });
    let (run, _) = client.submit("claim", "refund", &claim.to_string(), 50_000).await.unwrap();
    let paid = serde_json::to_string(&TransferReply { result: Ok("t1".into()), replayed: false }).unwrap();
    let mut heard = Vec::new();
    while heard.len() < 3 {
        heard.push(listener.hears("200 OK", &paid).await);
    }
    let run = client.run(run).await.unwrap().unwrap();
    worker.kill().unwrap();
    worker.wait().unwrap();
    assert!(heard.iter().all(|h| !h.contains(&nodes.token)), "{heard:?}");
    let believed = |s: &StepRecord| s.name.starts_with("bank:") && matches!(s.state, StepState::Done(Ok(_)));
    assert!(!run.journal.iter().any(believed), "{:?}", run.journal);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_poll_waits_for_work_and_costs_no_log_entries() {
    let nodes = Nodes::start("poll", 1);
    let leader = nodes.leader().await;
    let (mut worker, mut client) = (nodes.client(), nodes.client());
    let before = client.status(leader, Duration::from_secs(1)).await.unwrap().node.last_index;
    let nothing = worker.poll(1, &[], 5_000, Duration::from_millis(300)).await.unwrap();
    assert_eq!(nothing, Reply::Assigned(None));
    assert_eq!(client.status(leader, Duration::from_secs(1)).await.unwrap().node.last_index, before);

    let begun = Instant::now();
    let mut other = nodes.client();
    let not_for_it = tokio::spawn(async move { other.poll(2, &["x".into()], 5_000, Duration::from_millis(900)).await });
    sleep(Duration::from_millis(100)).await;
    let waiting =
        tokio::spawn(async move { (worker.poll(1, &[], 60_000, Duration::from_secs(20)).await.unwrap(), worker) });
    sleep(Duration::from_millis(300)).await;
    let (run, _) = client.submit("job", "refund", "{}", 5).await.unwrap();
    let (reply, mut worker) = waiting.await.unwrap();
    let Reply::Assigned(Some(first)) = reply else { panic!("{reply:?}") };
    assert_eq!((first.run, first.epoch), (run, 1));
    assert!(begun.elapsed() < Duration::from_secs(5), "it slept through the submission");

    // It restarted and forgot: it gets the run back at once, long before the lease is over.
    let reply = worker.poll(1, &[], 60_000, Duration::from_secs(20)).await.unwrap();
    assert!(matches!(&reply, Reply::Assigned(Some(a)) if (a.run, a.epoch) == (run, 2)), "{reply:?}");
    assert!(begun.elapsed() < Duration::from_secs(5));

    // The one that came first cannot run it, and waited without a trace in the log.
    assert_eq!(not_for_it.await.unwrap().unwrap(), Reply::Assigned(None));
    assert_eq!(client.status(leader, Duration::from_secs(1)).await.unwrap().node.last_index, before + 3);
}

/// Requests as large as they may be: a thousand of them already fill the memory.
#[tokio::test(flavor = "multi_thread")]
async fn a_large_log_is_folded_early_and_a_large_state_holds_nobody_up() {
    let mut nodes = Nodes::start("large", 1);
    nodes.leader().await;
    nodes.kill(1);
    nodes.run(1, &[]);
    let mut client = nodes.client();
    let input = "x".repeat(1_000_000);
    for n in 0..70 {
        client.submit(&n.to_string(), "other", &input, 1).await.unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(20);
    while client.status(1, Duration::from_secs(5)).await.unwrap().node.first_index < 60 {
        assert!(Instant::now() < deadline, "all of it is still in memory");
        sleep(Duration::from_millis(50)).await;
    }
    let bytes = || -> u64 {
        let files = fs::read_dir(nodes.home.node(1)).unwrap();
        files.map(|f| f.unwrap().metadata().unwrap().len()).sum()
    };
    assert!(bytes() < 90_000_000, "{} bytes on disk", bytes());

    // To make a digest of that takes a while. Only who asks for one waits for it, and the node goes on meanwhile.
    let other = nodes.client();
    let digests = tokio::spawn(async move {
        let begun = Instant::now();
        for _ in 0..5 {
            assert_eq!(other.fingerprint(1, Duration::from_secs(60)).await.unwrap().node.digest.len(), 16);
        }
        begun.elapsed() / 5
    });
    let mut waits = Vec::new();
    while !digests.is_finished() {
        let begun = Instant::now();
        assert_eq!(client.status(1, Duration::from_secs(5)).await.unwrap().node.digest, "");
        waits.push(begun.elapsed());
    }
    let digest = digests.await.unwrap();
    // Added up, so that a moment without a processor does not count.
    let waited: Duration = waits.iter().filter(|w| **w > digest / 4).sum();
    assert!(waited < digest * 2, "five digests of {digest:?} held up others for {waited:?}");
}

/// A node that has to stop may be writing a snapshot. As long as it can write, the locks have to say that it is there,
/// or the next node opens the same folder.
#[test]
fn a_node_keeps_its_locks_for_as_long_as_it_can_write() {
    let mut nodes = Nodes::with_much_state("stopping", 150);
    let (dir, pid_file) = (nodes.home.node(1), nodes.home.pid("node1"));
    let files = || -> BTreeMap<_, _> {
        let files = fs::read_dir(&dir).unwrap().map(|f| f.unwrap());
        files.filter_map(|f| Some((f.file_name(), f.metadata().ok()?.len()))).collect()
    };
    nodes.run(1, &["--snapshot-every=1", "--pid-file", pid_file.to_str().unwrap()]);
    let deadline = Instant::now() + Duration::from_secs(60);
    while !dir.join("folding.tmp").exists() {
        assert!(Instant::now() < deadline, "it makes no snapshot");
        std::thread::sleep(Duration::from_millis(1));
    }
    let node = nodes.running.get_mut(&1).unwrap();
    cluster::signal(node.id(), nix::sys::signal::Signal::SIGTERM).unwrap();
    // What another process would find that waits for one of them.
    let found = [pid_file, dir.join("LOCK")].map(|path| {
        let lock = File::options().append(true).open(path).unwrap();
        lock.lock().unwrap();
        (lock, files())
    });
    assert!(node.wait().unwrap().success());
    for (_, files_then) in found {
        assert_eq!(files_then, files(), "it wrote after it had let go of a lock");
    }
}

/// A list of all runs can be larger than what fits between two heartbeats, and the leader is asked for several at once.
#[tokio::test(flavor = "multi_thread")]
async fn a_leader_goes_on_while_it_lists_large_runs() {
    let mut nodes = Nodes::with_much_state("listing", 100);
    nodes.run(1, &[]);
    nodes.leader().await;
    let mut client = nodes.client();
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    // Only received and not read: that would cost this process more than the node, and could hold up its own clock.
    let ask = || {
        let to = http.post(nodes.url(1, "/v1/query")).bearer_auth(&nodes.token);
        let request = to.json(&json!({ "Runs": { "limit": 2000 } }));
        tokio::spawn(async move { request.send().await.unwrap().error_for_status().unwrap().bytes().await.unwrap() })
    };
    let mut waits = Vec::new();
    for _ in 0..3 {
        let eight: Vec<_> = (0..8).map(|_| ask()).collect();
        while !eight.iter().all(|l| l.is_finished()) {
            let begun = Instant::now();
            client.status(1, Duration::from_secs(10)).await.unwrap();
            waits.push(begun.elapsed());
        }
        for page in eight {
            let bytes = page.await.unwrap().len();
            assert!(bytes < 10_000_000, "{bytes} bytes in one answer, whatever was asked for");
        }
    }
    // The machine may be busy or slow, so the measure is what it needs now to copy as much once.
    let much = vec!["x".repeat(1_000_000); 100];
    let begun = Instant::now();
    assert_eq!(std::hint::black_box(much.clone()).len(), 100);
    let copy = begun.elapsed();
    // Added up, so that a moment without a processor does not count.
    let waited: Duration = waits.iter().filter(|w| **w > copy / 2).sum();
    assert!(waited < copy * 8, "24 lists held up others for {waited:?}, and one copy takes {copy:?}");

    let ids: Vec<_> = client.runs(2000).await.unwrap().iter().map(|run| run.id).collect();
    assert!(ids.iter().copied().eq((1..=100).rev()), "newest first, and each of them once: {ids:?}");
    assert_eq!(client.runs(12).await.unwrap().last().unwrap().id, 89);
}

/// The answer to a poll got lost, and the worker asks again while the leader still has it waiting for work.
#[tokio::test(flavor = "multi_thread")]
async fn a_repeated_poll_gets_the_run_that_the_first_one_got() {
    let nodes = Nodes::start("repeated", 1);
    let mut client = nodes.client();
    client.stats().await.unwrap(); // somebody leads
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let poll = Command::Poll { worker: 1, agents: vec![], lease_ms: 60_000 };
    let call = Call { client: 7, seq: 1, cmd: poll, wait_ms: 10_000 };
    let ask = || http.post(nodes.url(1, "/v1/call")).bearer_auth(&nodes.token).json(&call).send();
    let copies = [tokio::spawn(ask()), tokio::spawn(ask())];
    sleep(Duration::from_millis(300)).await;
    client.submit("job", "refund", "{}", 5).await.unwrap();
    let begun = Instant::now();
    for copy in copies {
        let reply: Reply = copy.await.unwrap().unwrap().json().await.unwrap();
        assert!(matches!(&reply, Reply::Assigned(Some(a)) if a.epoch == 1), "{reply:?}");
    }
    assert!(begun.elapsed() < Duration::from_secs(5), "the worker had a run and did not know");
}

/// Engine time is the largest that any leader stamped. One whose clock is behind that has to go on from there, or
/// no lease would end for as long as it is behind.
#[tokio::test(flavor = "multi_thread")]
async fn a_leader_whose_clock_is_late_does_not_stop_the_leases() {
    let nodes = Nodes::with_a_late_clock("late").await;
    let mut client = nodes.client();
    let first = client.poll(1, &[], 500, Duration::ZERO).await.unwrap();
    assert!(matches!(first, Reply::Assigned(Some(a)) if a.epoch == 1));
    let next = client.poll(2, &[], 500, Duration::from_secs(5)).await.unwrap();
    assert!(matches!(next, Reply::Assigned(Some(a)) if a.epoch == 2), "the lease never ended");
}

/// Then its page would tell a person to decide within an hour, and take the question away long before.
#[tokio::test(flavor = "multi_thread")]
async fn a_deadline_is_shown_by_the_clock_that_ends_it() {
    let nodes = Nodes::with_a_late_clock("deadline").await;
    let mut client = nodes.client();
    client.poll(1, &[], 500, Duration::ZERO).await.unwrap();
    let ask = Command::AwaitSignal { run: 1, epoch: 1, seq: 0, name: "approve".into(), timeout_ms: Some(300_000) };
    assert_eq!(client.call(ask).await.unwrap(), Reply::Parked);
    sleep(Duration::from_secs(2)).await; // nothing is written meanwhile, and the time goes on
    let view = nodes.view(1).await;
    let note = view["runs"][0]["note"].as_str().unwrap();
    let left: u64 = note.strip_prefix("Decide within ").unwrap().strip_suffix(" s.").unwrap().parse().unwrap();
    assert!((240..=298).contains(&left), "{note}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_frozen_leader_cannot_answer_reads_from_the_past() {
    let nodes = Nodes::start("frozen", 3);
    let old = nodes.leader().await;
    let mut client = nodes.client();
    client.submit("first", "refund", "{}", 1).await.unwrap();
    let pid = nodes.running[&old].id();
    // The read waits at the old leader's door while the others elect a new one and move on.
    cluster::signal(pid, nix::sys::signal::Signal::SIGSTOP).unwrap();
    let http = reqwest::Client::builder().redirect(Policy::none()).no_proxy().build().unwrap();
    let query =
        http.post(nodes.url(old, "/v1/query")).bearer_auth(&nodes.token).json(&Query::RunByKey("second".into()));
    let read = tokio::spawn(query.send());
    client.submit("second", "refund", "{}", 1).await.unwrap();
    cluster::signal(pid, nix::sys::signal::Signal::SIGCONT).unwrap();
    let answer = read.await.unwrap().unwrap();
    if answer.status() == StatusCode::OK {
        let QueryReply::Run(run) = answer.json().await.unwrap() else { panic!("not a run") };
        assert!(run.is_some(), "a stale read");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_live_stream_shows_the_real_nodes() {
    let nodes = Nodes::start("live", 3);
    let leader = nodes.leader().await;
    nodes.client().submit("seen", "trip", "not json", 5).await.unwrap();
    let view = nodes.view(leader).await;
    assert_eq!(view["nodes"].as_array().unwrap().len(), 3);
    assert_eq!(view["nodes"][usize::from(leader) - 1]["role"], "leader");
    assert_eq!(view["runs"][0]["title"], "trip not json");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_lab_answers_to_its_own_name_only() {
    let home = folder("lab");
    let page = home.join("page.html");
    fs::write(&page, "<title>lab</title>").unwrap();
    let port = free_ports(1).unwrap();
    let mut lab = Process::new(KIN);
    lab.arg("--home").arg(&home).args(["lab", "--port", &port.to_string(), "--page"]).arg(&page);
    let mut lab = lab.stdout(Stdio::null()).spawn().unwrap();
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let get = |host: &'static str| http.get(format!("http://127.0.0.1:{port}/")).header("host", host).send();
    let mut answer = get("localhost").await;
    for _ in 0..200 {
        if answer.is_ok() {
            break;
        }
        sleep(Duration::from_millis(20)).await;
        answer = get("localhost").await;
    }
    let strange = get("lab.example.com").await.map(|r| r.status());
    let second = kin(&home, &["lab", "--port", &port.to_string(), "--page", page.to_str().unwrap()]);
    lab.kill().unwrap();
    lab.wait().unwrap();
    assert_eq!(answer.unwrap().text().await.unwrap(), "<title>lab</title>");
    assert_eq!(strange.unwrap(), StatusCode::FORBIDDEN);
    assert!(!second.status.success() && text(&second).contains("--port chooses another"), "{}", text(&second));
}

fn torture(extra: &[&str]) -> Output {
    let args = ["torture", "--minutes=0.3", "--seed=11"];
    Process::new(KIN).args(args).args(extra).output().unwrap()
}

/// One after the other: together they would starve each other.
#[test]
fn torture_passes_and_fails_when_the_ledger_forgets() {
    let honest = torture(&[]);
    assert!(honest.status.success(), "{}", text(&honest));
    assert!(text(&honest).contains("PASS"));

    let broken = torture(&["--forget-keys"]);
    let report = text(&broken);
    if let Some(folder) = report.lines().find_map(|l| l.strip_prefix("files    ")) {
        fs::remove_dir_all(folder).unwrap();
    }
    assert!(!broken.status.success(), "the audit did not notice: {report}");
    assert!(report.contains("happened 2 times") || report.contains("no finished step says so"), "{report}");
}

// The audit on its own: every way in which a ledger can disagree with the journals.

fn step(seq: u32, name: &str, kind: StepKind, input: Value, answer: Value) -> StepRecord {
    let (input, state) = (input.to_string(), StepState::Done(Ok(answer.to_string())));
    let kind = Some(kind);
    StepRecord { seq, name: name.into(), kind, input, attempts: 1, tokens: 0, started_at: 0, ended_at: None, state }
}

fn refunded() -> Run {
    let transfer = json!({ "from": "shop", "to": "ada", "cents": 70, "memo": "" });
    let letter = json!({ "to": "ada@example.com", "subject": "", "text": "" });
    Run {
        id: 1,
        key: "k".into(),
        agent: "refund".into(),
        input: String::new(),
        parent: None,
        status: RunStatus::Done(Ok(String::new())),
        epoch: 1,
        token_budget: TOKEN_BUDGET,
        tokens_used: 0,
        journal: vec![
            step(0, "bank:transfer", StepKind::Keyed, transfer, json!({ "id": "t2" })),
            step(1, "mail:receipt", StepKind::AtMostOnce, letter, json!({ "message": "m3" })),
        ],
        mailbox: BTreeMap::new(),
        created_at: 0,
        ended_at: Some(1),
    }
}

fn events() -> Vec<Event> {
    let order = Transfer { key: "r1/s0".into(), from: "shop".into(), to: "ada".into(), cents: 70 };
    let mail = Mail { key: "r1/s1".into(), epoch: 1, to: "ada@example.com".into(), body: String::new() };
    vec![
        Event::Opened(Opening { account: "shop".into(), cents: 100 }),
        Event::Transfer { order, result: Ok("t2".into()) },
        Event::Mailed(mail),
    ]
}

fn file(events: Vec<Event>) -> Vec<u8> {
    let print = |(seq, event)| {
        let json = serde_json::to_string(&Line { seq, event }).unwrap();
        format!("{:08x} {json}\n", crc32c(0, json.as_bytes()))
    };
    (1..).zip(events).map(print).collect::<String>().into_bytes()
}

#[test]
fn the_audit_accepts_the_truth_and_nothing_else() {
    let good = audit(&file(events()), &[refunded()]);
    assert_eq!((good.effects, good.moved_cents, good.problems), (2, 70, vec![]));

    let complains = |events: Vec<Event>, runs: &[Run], about: &str| {
        let problems = audit(&file(events), runs).problems;
        assert!(problems.iter().any(|p| p.contains(about)), "wanted {about:?}, got {problems:?}");
    };
    let mut twice = events();
    twice.push(twice[2].clone());
    complains(twice, &[refunded()], "r1/s1: mail:receipt happened 2 times");
    let mut lost = events();
    lost.pop();
    complains(lost, &[refunded()], "the ledger has nothing");
    complains(events(), &[], "no finished step says so");

    let mut other_amount = refunded();
    other_amount.journal[0].input = other_amount.journal[0].input.replace("70", "71");
    complains(events(), &[other_amount], "differs from the ledger");
    let mut other_answer = refunded();
    other_answer.journal[1].state = StepState::Done(Ok(json!({ "message": "m9" }).to_string()));
    complains(events(), &[other_answer], "differs from the ledger");
    let mut open = refunded();
    open.status = RunStatus::Ready;
    complains(events(), &[open], "never ended");

    let mut overdrawn = events();
    overdrawn[0] = Event::Opened(Opening { account: "shop".into(), cents: 69 });
    complains(overdrawn, &[refunded()], "pays more than it has");
    let mut rotten = file(events());
    let middle = rotten.len() / 2;
    rotten[middle] ^= 1;
    assert_eq!(audit(&rotten, &[refunded()]).problems, ["ledger line 2 is damaged"]);
}
