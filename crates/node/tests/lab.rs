//! `kin lab` next to a real cluster: what the page may do, what it does to the processes, and what nobody else may.
use kintsugi_core::engine::{Run, RunStatus};
use kintsugi_node::client::Client;
use kintsugi_node::cluster::{self, free_ports, vitality, Home};
use kintsugi_node::torture::audit;
use kintsugi_sim::services::opening_balance;
use reqwest::{RequestBuilder, StatusCode};
use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command as Process, Output, Stdio};
use std::time::{Duration, Instant};
use tokio::time::sleep;

const KIN: &str = env!("CARGO_BIN_EXE_kin");
const PAGE: &str = "<!DOCTYPE html><html><head><title>lab</title></head><body></body></html>";

fn kin(home: &Path, args: &[&str]) -> Output {
    let output = Process::new(KIN).arg("--home").arg(home).args(args).output().unwrap();
    assert!(output.status.success(), "{args:?}: {}", String::from_utf8_lossy(&output.stderr));
    output
}

/// A cluster started by `kin up`, and `kin lab` next to it. Both end with the test.
struct Lab {
    home: Home,
    port: u16,
    process: Child,
    http: reqwest::Client,
    /// What it printed at the end of its address, and nobody else knows.
    key: String,
}

impl Drop for Lab {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
        let _ = Process::new(KIN).arg("--home").arg(&self.home.0).arg("down").output();
    }
}

impl Lab {
    async fn start(name: &str, nodes: u8, workers: u8) -> Lab {
        Lab::served_by(KIN.as_ref(), name, nodes, workers).await
    }

    async fn served_by(program: &Path, name: &str, nodes: u8, workers: u8) -> Lab {
        let folder: PathBuf = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
        if folder.exists() {
            let _ = Process::new(KIN).arg("--home").arg(&folder).arg("down").output();
            fs::remove_dir_all(&folder).unwrap();
        }
        fs::create_dir_all(&folder).unwrap();
        let base = free_ports(2 * u16::from(nodes) + 2).unwrap();
        let (nodes, workers, first) = (nodes.to_string(), workers.to_string(), (base + 1).to_string());
        kin(&folder, &["up", "--nodes", &nodes, "--workers", &workers, "--port", &first]);
        let page = folder.join("page.html");
        fs::write(&page, PAGE).unwrap();
        let mut command = Process::new(program);
        command.arg("--home").arg(&folder).args(["lab", "--port", &base.to_string(), "--page"]).arg(&page);
        let (process, key) = Lab::serve(&mut command, base);
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let lab = Lab { home: Home(folder), port: base, process, http, key };
        let shown = lab.http.get(lab.url(&format!("/?key={}", lab.key))).send().await.unwrap();
        assert_eq!(shown.headers()["x-frame-options"], "DENY");
        assert_eq!(shown.headers()["referrer-policy"], "no-referrer");
        let text = shown.text().await.unwrap();
        assert!(text.contains(&format!("<meta name=\"kin-lab\" content=\"{}\">", lab.key)), "{text}");
        lab
    }

    /// Starts `kin lab` and reads the key in the address that it prints.
    fn serve(command: &mut Process, port: u16) -> (Child, String) {
        let mut process = command.stdout(Stdio::piped()).spawn().unwrap();
        let mut lines = BufReader::new(process.stdout.take().unwrap()).lines().map(Result::unwrap);
        let address = lines.find(|line| line.starts_with("http://")).unwrap();
        let key = address.strip_prefix(&format!("http://127.0.0.1:{port}/?key=")).expect(&address).to_owned();
        assert_eq!(key.len(), 32);
        (process, key)
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    async fn until<'a, T, F>(&'a self, what: &str, test: impl Fn(&'a Lab) -> F) -> T
    where
        F: std::future::Future<Output = Option<T>>,
    {
        let deadline = Instant::now() + Duration::from_secs(25);
        loop {
            if let Some(found) = test(self).await {
                return found;
            }
            assert!(Instant::now() < deadline, "waited in vain for {what}");
            sleep(Duration::from_millis(30)).await;
        }
    }

    /// As a browser sends it for a page at `origin`.
    fn request(&self, key: &str, origin: &str, op: &Value) -> RequestBuilder {
        self.http.post(self.url("/v1/act")).header("x-kintsugi-key", key).header("origin", origin).json(op)
    }

    async fn act(&self, op: Value) -> Result<(), String> {
        let origin = self.url("");
        let answer = self.request(&self.key, &origin, &op).send().await.unwrap();
        if answer.status().is_success() {
            return Ok(());
        }
        Err(answer.json::<Value>().await.unwrap()["error"].as_str().unwrap().to_owned())
    }

    /// The next view that was made after this call.
    async fn view(&self) -> Value {
        let mut stream = self.http.get(self.url(&format!("/v1/live?key={}", self.key))).send().await.unwrap();
        let mut text = String::new();
        loop {
            text += std::str::from_utf8(&stream.chunk().await.unwrap().unwrap()).unwrap();
            let events: Vec<_> = text.split_inclusive("\n\n").filter(|e| e.ends_with("\n\n")).collect();
            // The first may be from before.
            if let [_, event, ..] = events.as_slice() {
                return serde_json::from_str(event.trim_start_matches("data:")).unwrap();
            }
        }
    }

    async fn sees(&self, what: &str, test: impl Fn(&Value) -> bool) -> Value {
        self.until(what, |lab| async { Some(lab.view().await).filter(&test) }).await
    }

    /// `None`: no process.
    fn pid(&self, name: &str) -> Option<u32> {
        self.home.processes().unwrap().into_iter().find(|(n, _)| n == name).unwrap().1
    }

    fn client(&self) -> Client {
        Client::new(&self.home.load().unwrap(), &cluster::token(&self.home.token()).unwrap())
    }
}

/// Index of the node that leads, as the page counts.
fn leader(view: &Value) -> Option<u64> {
    let nodes = view["nodes"].as_array().unwrap().iter();
    nodes.filter(|n| n["up"] == true && n["role"] == "leader").max_by_key(|n| n["term"].as_u64())?["id"].as_u64()
}

fn says(view: &Value, text: &str) -> bool {
    view["events"].as_array().unwrap().iter().any(|e| e["text"].as_str().unwrap().contains(text))
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_page_itself_can_act() {
    let lab = Lab::start("lab-guard", 1, 1).await;
    let (op, home) = (json!({ "op": "crash_node", "node": 0, "torn": false }), lab.url(""));
    let near = format!("{}{}", &lab.key[..31], if lab.key.ends_with('0') { '1' } else { '0' });
    let localhost = format!("http://localhost:{}", lab.port);
    let strangers = [
        ("no key", lab.request("", &home, &op)),
        ("a wrong key", lab.request(&near, &home, &op)),
        ("no origin", lab.http.post(lab.url("/v1/act")).header("x-kintsugi-key", &lab.key).json(&op)),
        ("a sandboxed frame", lab.request(&lab.key, "null", &op)),
        ("another port", lab.request(&lab.key, "http://127.0.0.1:1", &op)),
        ("another name for the same place", lab.request(&lab.key, &localhost, &op)),
        ("a foreign name", lab.request(&lab.key, "http://lab.example.com", &op).header("host", "lab.example.com")),
    ];
    for (who, request) in strangers {
        assert_eq!(request.send().await.unwrap().status(), StatusCode::FORBIDDEN, "{who}");
    }
    // What a browser asks before it lets another page send our header. It hears no yes.
    let ask = lab.http.request(reqwest::Method::OPTIONS, lab.url("/v1/act")).header("origin", "http://example.com");
    let answer = ask.header("access-control-request-method", "POST").send().await.unwrap();
    assert!(!answer.status().is_success() && !answer.headers().contains_key("access-control-allow-origin"));
    assert!(lab.pid("node1").is_some());

    for op in
        [json!({ "op": "skew_clock", "node": 0, "ms": 9 }), json!({ "op": "crash_node", "node": 0, "torn": true })]
    {
        assert_eq!(lab.act(op).await.unwrap_err(), "only the simulation can do that");
    }
    lab.act(op).await.unwrap();
    assert!(lab.pid("node1").is_none());
}

/// Any user of the machine can reach the port.
#[tokio::test(flavor = "multi_thread")]
async fn without_the_key_nobody_sees_or_does_anything() {
    let mut lab = Lab::start("lab-key", 1, 0).await;
    let get = |path: String| lab.http.get(lab.url(&path)).send();
    let wrong = format!("/?key={}", "0".repeat(32));
    for path in ["/", "/?key=", &wrong, "/v1/live", "/v1/live?key=x"] {
        let answer = get(path.into()).await.unwrap();
        assert_eq!(answer.status(), StatusCode::FORBIDDEN, "{path}");
        let text = answer.text().await.unwrap();
        assert!(text.contains("Open the address that") && !text.contains(&lab.key), "{path}: {text}");
    }
    // A cookie would go to every port of the machine.
    let page = get(format!("/?skip&key={}", lab.key)).await.unwrap();
    assert!(page.status().is_success() && !page.headers().contains_key("set-cookie"));

    // The next `kin lab` has another key, and a page of this one hears that at its next question.
    let old = lab.key.clone();
    lab.process.kill().unwrap();
    lab.process.wait().unwrap();
    let mut command = Process::new(KIN);
    command.arg("--home").arg(&lab.home.0).args(["lab", "--port", &lab.port.to_string(), "--page"]);
    (lab.process, lab.key) = Lab::serve(command.arg(lab.home.0.join("page.html")), lab.port);
    for path in ["/", "/v1/live"] {
        let answer = lab.http.get(lab.url(&format!("{path}?key={old}"))).send().await.unwrap();
        assert_eq!(answer.status(), StatusCode::FORBIDDEN, "{path}");
    }
    lab.view().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn only_what_kin_up_started_is_touched() {
    let lab = Lab::start("lab-ours", 3, 1).await;
    // A pid file whose process is long gone, with a number that belongs to somebody else now.
    let mut stranger = Process::new("sleep").arg("60").spawn().unwrap();
    let first = lab.pid("worker1").unwrap();
    fs::write(lab.home.pid("worker7"), stranger.id().to_string()).unwrap();
    assert_eq!(lab.act(json!({ "op": "pause_worker", "worker": 7, "us": 1 })).await.unwrap_err(), "worker 7 is gone");
    let unknown = lab.act(json!({ "op": "pause_worker", "worker": 8, "us": 1 })).await.unwrap_err();
    assert!(unknown.contains("did not start worker8"), "{unknown}");
    let far = lab.act(json!({ "op": "crash_node", "node": 6, "torn": false })).await.unwrap_err();
    assert!(far.contains("did not start node7"), "{far}");
    assert!(lab.act(json!({ "op": "restart_node", "node": 6 })).await.unwrap_err().contains("not in the cluster"));
    assert!(!vitality(stranger.id()).unwrap().frozen && !vitality(first).unwrap().frozen);
    stranger.kill().unwrap();
    stranger.wait().unwrap();

    // A node that lost its disk must not come back as if nothing had happened, and the page gets to know why.
    lab.act(json!({ "op": "crash_node", "node": 1, "torn": false })).await.unwrap();
    fs::remove_dir_all(lab.home.node(2)).unwrap();
    let lost = lab.act(json!({ "op": "restart_node", "node": 1 })).await.unwrap_err();
    assert!(lost.contains("node2 does not come up") && lost.contains("disk was lost"), "{lost}");

    // One node is left, and it cannot promise anything. Its log may hold the wish all the same, so nobody says no.
    lab.act(json!({ "op": "crash_node", "node": 2, "torn": false })).await.unwrap();
    let wish = json!({ "op": "submit", "agent": "trip", "input": "" });
    let answer = lab.request(&lab.key, &lab.url(""), &wish).send().await.unwrap();
    assert_eq!(answer.status(), StatusCode::GATEWAY_TIMEOUT);
    let why = answer.json::<Value>().await.unwrap()["error"].as_str().unwrap().to_owned();
    assert!(why.starts_with("the cluster does not answer: ") && !why.contains('{'), "{why}");

    // Stopped is not broken.
    assert_eq!(lab.view().await["workers"][0]["id"], 1);
    kin(&lab.home.0, &["down"]);
    let view = lab.sees("an end", |v| v["headline"]["title"] == "No bowl answers.").await;
    assert_eq!((&view["nodes"][0]["role"], &view["nodes"][0]["crashes"]), (&json!("stopped"), &json!(0)));
    assert_eq!(view["workers"][0]["state"], "down");
}

/// Somebody who broke a bowl and then sends an agent has to see from its end that the cluster works.
#[tokio::test(flavor = "multi_thread")]
async fn a_trip_from_the_page_can_be_paid() {
    let lab = Lab::start("lab-paid", 1, 1).await;
    lab.sees("a leader", |v| leader(v).is_some()).await;
    for _ in 0..25 {
        lab.act(json!({ "op": "submit", "agent": "trip", "input": "" })).await.unwrap();
    }
    for run in lab.client().runs(100).await.unwrap() {
        let trip: Value = serde_json::from_str(&run.input).unwrap();
        let price = trip["flight"]["cents"].as_u64().unwrap() + trip["hotel"]["cents"].as_u64().unwrap();
        let money = opening_balance(&format!("trip:{}", trip["booking"].as_str().unwrap()));
        assert!(price + price / 20 <= money, "{trip} with {money}");
    }
}

/// An upgrade puts a new file in the place of the program while it runs.
#[tokio::test(flavor = "multi_thread")]
async fn a_lab_whose_program_was_replaced_can_still_mend() {
    let program = Path::new(env!("CARGO_TARGET_TMPDIR")).join("kin-to-replace");
    let copy = |to: &Path| fs::copy(KIN, to).unwrap();
    copy(&program);
    let lab = Lab::served_by(&program, "lab-upgrade", 1, 0).await;
    lab.act(json!({ "op": "crash_node", "node": 0, "torn": false })).await.unwrap();
    let new = program.with_extension("new");
    copy(&new);
    fs::rename(new, &program).unwrap();
    lab.act(json!({ "op": "restart_node", "node": 0 })).await.unwrap();
    assert!(lab.pid("node1").is_some());
    fs::remove_file(program).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_real_cluster_through_the_hands_of_a_visitor() {
    let lab = Lab::start("lab-hands", 5, 2).await;
    let view = lab.sees("a leader", |v| leader(v).is_some()).await;
    assert_eq!((view["nodes"].as_array().unwrap().len(), view["workers"].as_array().unwrap().len()), (5, 2));

    // Break the leader: its process is gone, and the others choose another one.
    let old = leader(&view).unwrap();
    let name = format!("node{}", old + 1);
    lab.act(json!({ "op": "crash_node", "node": old, "torn": false })).await.unwrap();
    assert_eq!(lab.pid(&name), None);
    lab.act(json!({ "op": "crash_node", "node": old, "torn": false })).await.unwrap();
    let view = lab.sees("another leader", |v| leader(v).is_some_and(|l| l != old)).await;
    let broken = &view["nodes"][old as usize];
    assert_eq!((&broken["up"], &broken["crashes"]), (&json!(false), &json!(1)));
    assert!(says(&view, &format!("Bowl {} broke.", old + 1)));

    // Cut the network with the leader on the small side. Mended meanwhile, the broken one stays on the big side.
    let lone = leader(&view).unwrap();
    let rest: Vec<u64> = (0..5).filter(|id| *id != lone).collect();
    lab.act(json!({ "op": "partition", "groups": [[lone], rest] })).await.unwrap();
    let there = move |v: &Value| leader(v).is_some_and(|l| l != lone);
    lab.sees("a leader on the big side", there).await;
    lab.act(json!({ "op": "restart_node", "node": old })).await.unwrap();
    assert!(lab.pid(&name).is_some());
    let view = lab.sees("a mended bowl", |v| v["nodes"][old as usize]["up"] == true).await;
    assert_eq!(view["nodes"][old as usize]["crashes"], 1);
    assert!(says(&view, &format!("Bowl {} is mended", old + 1)));
    assert_eq!(view["cuts"].as_array().unwrap().len(), 8, "one against four, both ways: {}", view["cuts"]);
    assert_eq!(view["headline"]["title"], "The network is cut.");
    lab.act(json!({ "op": "restart_node", "node": old })).await.unwrap();

    // Work goes on. A model may turn down a claim, but hardly all of them, and what it grants a person has to allow.
    let claim =
        json!({ "order": "KZ-7", "customer": "Ada", "email": "a@example.com", "reason": "cracked", "cents": 90_000 });
    for _ in 0..4 {
        lab.act(json!({ "op": "submit", "agent": "refund", "input": claim.to_string() })).await.unwrap();
    }
    lab.act(json!({ "op": "submit", "agent": "trip", "input": "" })).await.unwrap();
    assert!(lab.act(json!({ "op": "submit", "agent": "spy", "input": "" })).await.is_err());
    let asks = |v: &Value| v["runs"].as_array().unwrap().iter().find(|r| r["needs_approval"] == true).cloned();
    let yes = |run: &Value| json!({ "op": "signal", "run": run, "name": "approve", "payload": "yes" });
    let run = asks(&lab.sees("a question", |v| asks(v).is_some()).await).unwrap()["id"].clone();
    lab.act(yes(&run)).await.unwrap();

    lab.act(json!({ "op": "heal" })).await.unwrap();
    let whole = |v: &Value| v["cuts"].as_array().unwrap().is_empty() && says(v, "whole again");
    lab.sees("one network", whole).await;

    // Freeze a worker. The one that is left does all the work.
    lab.act(json!({ "op": "pause_worker", "worker": 1, "us": 0 })).await.unwrap();
    lab.sees("a frozen worker", |v| v["workers"][0]["state"] == "paused").await;
    assert!(vitality(lab.pid("worker1").unwrap()).unwrap().frozen);
    lab.act(json!({ "op": "restart_worker", "worker": 1 })).await.unwrap();
    lab.sees("a worker that is awake", |v| says(v, "Worker 1 wakes up") && v["workers"][0]["state"] != "paused").await;

    // The books have to agree with the journals, line by line.
    let mut client = lab.client();
    let deadline = Instant::now() + Duration::from_secs(40);
    let runs: Vec<Run> = loop {
        let runs = client.runs(100).await.unwrap();
        if runs.iter().all(|r| matches!(r.status, RunStatus::Done(_))) {
            break runs;
        }
        if let Some(asks) = asks(&lab.view().await) {
            // It may have been answered since that look.
            let _ = lab.act(yes(&asks["id"])).await;
        }
        assert!(Instant::now() < deadline, "never done: {runs:?}");
        sleep(Duration::from_millis(100)).await;
    };
    assert_eq!(runs.len(), 5);
    assert_eq!(lab.act(yes(&run)).await.unwrap_err(), format!("run {run} is over"));
    let audit = audit(&fs::read(lab.home.ledger()).unwrap(), &runs);
    assert!(audit.effects >= 2, "a transfer and a mail at least");
    assert_eq!(audit.problems, Vec::<String>::new());
    let view = lab.view().await;
    assert_eq!(view["violations"], json!([]));
}
