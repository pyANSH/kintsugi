//! `kin mcp` and `kin run` as processes, spoken to the way Claude Code does, and killed the way crashes do.
use kintsugi_core::engine::{Command as Cmd, Reply, RunStatus};
use kintsugi_node::local::Local;
use serde_json::{json, Value};
use std::ffi::OsStr;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
use std::time::{Duration, Instant};

const KIN: &str = env!("CARGO_BIN_EXE_kin");

struct Folder(PathBuf);

impl Folder {
    fn new() -> Folder {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let name = format!("kin-mcp-{}-{}", std::process::id(), NEXT.fetch_add(1, Relaxed));
        let dir = std::env::temp_dir().join(name);
        fs::create_dir_all(&dir).unwrap();
        Folder(dir)
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// One session of a client.
struct Session {
    kin: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    last_id: u64,
}

impl Session {
    fn start(dir: &Path) -> Session {
        Session::with(dir, &[])
    }

    fn with(dir: &Path, args: &[&str]) -> Session {
        Session::at("--data", dir, args)
    }

    fn at(place: &str, dir: &Path, args: &[&str]) -> Session {
        let mut command = Command::new(KIN);
        command.arg("mcp").arg(place).arg(dir).args(args).stdin(Stdio::piped()).stdout(Stdio::piped());
        let mut kin = command.spawn().unwrap();
        let (stdin, stdout) = (kin.stdin.take().unwrap(), BufReader::new(kin.stdout.take().unwrap()));
        Session { kin, stdin, stdout, last_id: 0 }
    }

    fn write(&mut self, bytes: &[u8]) {
        self.stdin.write_all(bytes).unwrap();
        self.stdin.write_all(b"\n").unwrap();
    }

    fn read(&mut self) -> Value {
        let mut line = String::new();
        self.stdout.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("{e}: {line:?}"))
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.last_id += 1;
        let request = json!({ "jsonrpc": "2.0", "id": self.last_id, "method": method, "params": params });
        self.write(request.to_string().as_bytes());
        let answer = self.read();
        assert_eq!(answer["id"], self.last_id);
        answer
    }

    /// The text of the result; `Err` if the tool refused.
    fn call(&mut self, tool: &str, arguments: Value) -> Result<String, String> {
        let answer = self.request("tools/call", json!({ "name": tool, "arguments": arguments }));
        let text = answer["result"]["content"][0]["text"].as_str().unwrap_or_else(|| panic!("{answer}")).to_owned();
        if answer["result"]["isError"] == true {
            Err(text)
        } else {
            Ok(text)
        }
    }

    /// Says that it is other work if it is asked because of another open job.
    fn open(&mut self, key: &str) -> String {
        let said = self.call("job_open", json!({ "key": key, "goal": "the goal" })).unwrap();
        if said.starts_with("Not started yet") {
            self.open(key)
        } else {
            said
        }
    }

    /// Without a goal, which means the job that is there.
    fn resume(&mut self, key: &str) -> String {
        self.call("job_open", json!({ "key": key })).unwrap()
    }

    fn begin(&mut self, job: &str, name: &str, kind: &str) -> String {
        let step = json!({ "job": job, "name": name, "kind": kind, "input": format!("do {name}") });
        self.call("step_begin", step).unwrap_or_else(|e| e)
    }

    fn end(&mut self, job: &str, step: u32, result: &str) -> String {
        let end = json!({ "job": job, "step": step, "ok": true, "result": result });
        self.call("step_end", end).unwrap_or_else(|e| e)
    }

    fn kill(mut self) {
        self.kin.kill().unwrap();
        self.kin.wait().unwrap();
    }
}

#[track_caller]
fn has(text: impl AsRef<str>, parts: &[&str]) {
    for part in parts {
        assert!(text.as_ref().contains(part), "no `{part}` in: {}", text.as_ref());
    }
}

#[test]
fn both_generations_of_the_protocol_are_spoken() {
    let dir = Folder::new();
    let mut s = Session::start(&dir.0);
    let versioned = |v: &str| json!({ "_meta": { "io.modelcontextprotocol/protocolVersion": v } });

    let found = s.request("server/discover", versioned("2026-07-28"));
    assert_eq!(found["result"]["resultType"], "complete");
    assert_eq!(found["result"]["supportedVersions"][0], "2026-07-28");
    let refused = s.request("tools/list", versioned("1900-01-01"));
    assert_eq!(
        (&refused["error"]["code"], &refused["error"]["data"]["requested"]),
        (&json!(-32022), &json!("1900-01-01"))
    );

    for (wanted, given) in [("2025-06-18", "2025-06-18"), ("2030-01-01", "2025-11-25")] {
        let hello = s.request("initialize", json!({ "protocolVersion": wanted, "capabilities": {} }));
        assert_eq!(hello["result"]["protocolVersion"], given);
    }
    s.write(br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
    let tools = s.request("tools/list", Value::Null)["result"]["tools"].clone();
    let names: Vec<&str> = tools.as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["job_open", "step_begin", "step_end", "step_resolve", "job_wait", "job_close", "jobs"]);
    // They sit in the context of the model.
    assert!(tools.to_string().len() < 5000, "{}", tools.to_string().len());

    // Nothing touched the disk so far, and hanging up ends the server.
    assert!(fs::read_dir(&dir.0).unwrap().next().is_none());
    drop(s.stdin);
    assert!(s.kin.wait().unwrap().success());
}

#[test]
fn hostile_input_is_refused_and_survived() {
    let dir = Folder::new();
    let mut s = Session::start(&dir.0);
    let deep = "[".repeat(100_000);
    let long = "x".repeat(5 << 20);
    let garbage: [(&[u8], i32); 8] = [
        (b"nonsense", -32700),
        (b"\xff\xfe\x00", -32700),
        (deep.as_bytes(), -32700),
        (long.as_bytes(), -32600),
        (b"[]", -32600),
        (b"3", -32600),
        (br#"{"id":{},"method":"ping"}"#, -32600),
        (br#"{"id":1,"method":7}"#, -32600),
    ];
    for (line, code) in garbage {
        s.write(line);
        assert_eq!(s.read()["error"]["code"], code, "{:.40}", String::from_utf8_lossy(line));
    }
    // These get no answer at all.
    s.write(b"");
    s.write(br#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":[1]}}"#);
    s.write(br#"{"jsonrpc":"2.0","id":5,"result":{}}"#);
    assert_eq!(s.request("no/such", Value::Null)["error"]["code"], -32601);
    assert_eq!(s.request("tools/call", json!({ "name": "rm" }))["error"]["code"], -32602);
    assert_eq!(s.request("tools/call", json!(["job_open"]))["error"]["code"], -32602);

    let big = "x".repeat(9000);
    for (tool, arguments) in [
        ("job_open", Value::Null),
        ("job_open", json!([])),
        ("job_open", json!({ "key": "" , "goal": "g" })),
        ("job_open", json!({ "key": "two\nlines", "goal": "g" })),
        ("job_open", json!({ "key": big, "goal": "g" })),
        ("job_open", json!({ "key": "k", "goal": big })),
        ("job_open", json!({ "key": "k", "goal": "g", "steps": vec!["s"; 201] })),
        ("job_open", json!({ "key": "unknown and no goal" })),
        ("step_begin", json!({ "job": "1", "name": "n" })),
        ("step_begin", json!({ "job": "1.1", "name": "n" })),
        ("step_begin", json!({ "job": "-1.1", "name": "n" })),
        ("step_begin", json!({ "job": "18446744073709551615.18446744073709551615", "name": "n" })),
        ("step_end", json!({ "job": "1.1", "step": -1, "ok": true })),
        ("step_end", json!({ "job": "1.1", "step": 1e300, "ok": true })),
        ("job_wait", json!({ "job": "1.1", "for": "ever" })),
        ("job_close", json!({ "job": {}, "result": "" })),
    ] {
        assert!(s.call(tool, arguments.clone()).is_err(), "{tool} {arguments:.60}");
    }
    has(s.call("jobs", json!({})).unwrap(), &["No open jobs"]);
}

#[test]
fn a_job_from_start_to_end() {
    let dir = Folder::new();
    let mut s = Session::start(&dir.0);
    let new = json!({ "key": "release", "goal": "ship it", "steps": ["build", "pay", "announce"] });
    has(s.call("job_open", new).unwrap(), &["Job 1.1 started", "Next: build (3 left)"]);
    let job = "1.1";

    assert_eq!(s.begin(job, "build", "repeatable"), "Go: step 0.");
    has(s.begin(job, "pay", "keyed"), &["Step 0 `build` is still open"]);
    has(s.end(job, 0, "v2.4"), &["Recorded. Next: pay (2 left)"]);
    has(s.end(job, 0, "v2.4"), &["Recorded."]);
    has(s.end(job, 0, "other"), &["it stays: v2.4"]);
    has(s.begin(job, "build", "repeatable"), &["Already done, step 0", "Result: v2.4"]);

    // Trying again after a failure is the same request to the service.
    let go = s.begin(job, "pay", "keyed");
    let key = go.split_once("Idempotency key: ").unwrap().1.to_owned();
    let failed = json!({ "job": job, "step": 1, "ok": false, "result": "card refused" });
    has(s.call("step_end", failed).unwrap(), &["Recorded as failed"]);
    has(s.begin(job, "pay", "keyed"), &["Go: step 2", &key]);

    // Large results stay out of the context.
    let large = "é".repeat(3000);
    has(s.end(job, 2, &large), &["Left: announce"]);
    let again = s.begin(job, "pay", "keyed");
    assert!(again.len() < 1000);
    let path = again.split_once("all 6000 bytes: ").unwrap().1.split_once(", crc32c").unwrap().0;
    assert_eq!(fs::read_to_string(path).unwrap(), large);

    has(s.call("job_close", json!({ "job": job, "result": "x" })).unwrap_err(), &["not done: announce"]);
    has(s.call("jobs", json!({})).unwrap(), &["`release`: open in this session, 2 steps done, 1 planned left"]);
    assert_eq!(s.call("job_close", json!({ "job": job, "result": "shipped", "skip": true })).unwrap(), "Job closed.");
    has(s.begin(job, "more", "once"), &["is closed. Result: shipped"]);
    has(s.open("release"), &["is closed", "shipped", "use another key"]);
}

#[test]
fn the_end_of_a_step_begins_the_next() {
    let dir = Folder::new();
    let mut s = Session::start(&dir.0);
    s.open("k");
    s.begin("1.1", "a", "once");
    let mut end = |step: u32, ok: bool, next: Value| {
        s.call("step_end", json!({ "job": "1.1", "step": step, "ok": ok, "result": "r", "next": next }))
    };
    assert_eq!(
        end(0, true, json!({ "name": "b", "input": "x" })).unwrap(),
        "Recorded. `b`: Go: step 1. It is begun, so no step_begin."
    );
    let retry = json!({ "name": "b", "kind": "once", "input": "x" });
    assert_eq!(end(1, false, retry).unwrap(), "Recorded as failed. `b`: Go: step 2. It is begun, so no step_begin.");
    has(
        end(2, true, json!({ "name": "a", "input": "" })).unwrap(),
        &["Recorded. `a`: Already done, step 0", "Result: r"],
    );
    // Whatever is wrong with the next step, the end of this one counts.
    has(end(2, true, json!({ "name": "" })).unwrap(), &["Recorded. But ``", "was not begun", "one line"]);
    // And without an end there is no beginning.
    has(end(7, true, json!({ "name": "c", "input": "" })).unwrap_err(), &["no step 7"]);
    has(s.call("jobs", json!({})).unwrap(), &["2 steps done"]);
    assert_eq!(s.begin("1.1", "c", "once"), "Go: step 3.");
}

/// A model that makes up a key of its own must not do the work of an open job again.
#[test]
fn a_new_job_names_the_open_ones() {
    let dir = Folder::new();
    let mut s = Session::start(&dir.0);
    let mut open = |key: &str| s.call("job_open", json!({ "key": key, "goal": format!("goal of {key}") })).unwrap();
    assert_eq!(open("billing-move"), "Job 1.1 started.");
    has(
        open("move-billing"),
        &[
            "Job 2.1 started.",
            "also open",
            "`billing-move`: open in this session, 0 steps done, 0 planned left. goal of billing-move",
            "ok: false",
        ],
    );
    assert!(!open("move-billing").contains("also open"));
}

/// The same after a crash. A real session began such a job from the start, although it was told of the other one.
#[test]
fn a_session_is_asked_before_it_starts_a_second_job_in_a_folder() {
    let dir = Folder::new();
    let mut first = Session::start(&dir.0);
    let plan = json!({ "key": "billing-move", "goal": "Move the bills", "steps": ["export", "import"] });
    first.call("job_open", plan).unwrap();
    first.begin("1.1", "export", "once");
    first.end("1.1", 0, "9 bills");
    first.kill();

    let mut second = Session::start(&dir.0);
    let new = |key: &str| json!({ "key": key, "goal": "Move all bills" });
    has(
        second.call("job_open", new("move-billing")).unwrap(),
        &[
            "Not started yet",
            "`billing-move`: in use less than a minute ago, 1 step done, 1 planned left. Move the bills",
            "job_open with that key",
        ],
    );
    assert!(!second.call("jobs", json!({})).unwrap().contains("move-billing"));
    // It says that this is other work, and that is all that it is asked.
    assert_eq!(second.call("job_open", new("move-billing")).unwrap(), "Job 2.1 started.");
    has(second.call("job_open", new("third")).unwrap(), &["Not started yet", "`billing-move`"]);
    has(second.open("billing-move"), &["Job 1.2 resumed", "export: 9 bills"]);
    // Now all that is open is its own.
    has(second.call("job_open", new("third")).unwrap(), &["Job 3.1 started.", "also open", "open in this session"]);
}

#[test]
fn a_new_session_takes_over_and_the_old_one_is_fenced() {
    let dir = Folder::new();
    let (mut old, mut new) = (Session::start(&dir.0), Session::start(&dir.0));
    old.open("k");
    old.begin("1.1", "a", "once");
    old.end("1.1", 0, "did a");
    old.begin("1.1", "b", "once");

    let recap = new.open("k");
    has(&recap, &["Job 1.2 resumed", "can no longer write", "the goal", "0 a: did a", "IN DOUBT: step 1 `b`", "do b"]);
    has(old.end("1.1", 1, "did b"), &["Another session has taken this job over"]);
    // Nor can it go round the question by any other way.
    has(new.begin("1.2", "b", "once"), &["IN DOUBT"]);
    has(new.begin("1.2", "c", "once"), &["IN DOUBT"]);
    has(new.end("1.2", 1, "did b"), &["IN DOUBT"]);
    has(new.call("job_close", json!({ "job": "1.2", "result": "" })).unwrap_err(), &["IN DOUBT"]);
    let settle = |happened| json!({ "job": "1.2", "step": 1, "happened": happened });
    has(new.call("step_resolve", settle(false)).unwrap(), &["did not happen", "step_begin `b`"]);
    assert_eq!(new.begin("1.2", "b", "once"), "Go: step 1.");

    // A session that forgot asks once more: it cannot know what became of the first time.
    has(new.begin("1.2", "b", "once"), &["IN DOUBT"]);
    has(new.call("step_resolve", settle(true)).unwrap(), &["Recorded as done"]);
    has(new.begin("1.2", "b", "once"), &["Already done"]);

    // The same process after `/clear` is another session too.
    has(new.open("k"), &["Job 1.4 resumed"]);
    has(new.begin("1.2", "c", "once"), &["Another session"]);
}

#[test]
fn kill_the_session_or_only_the_server() {
    let dir = Folder::new();
    let mut s = Session::start(&dir.0);
    s.open("k");
    s.begin("1.1", "build", "repeatable");
    s.kill();

    // Claude Code lives and starts the server again: the handle in its context still counts.
    let mut s = Session::start(&dir.0);
    has(s.end("1.1", 0, "built"), &["Recorded."]);
    s.begin("1.1", "test", "repeatable");
    s.kill();

    let mut s = Session::start(&dir.0);
    has(s.call("jobs", json!({})).unwrap(), &["the work that you were given", "`k`: in use less than a minute ago"]);
    has(s.open("k"), &["Job 1.2 resumed", "0 build: built", "step 1 `test`", "that is safe"]);
    let other = json!({ "job": "1.2", "name": "test", "kind": "once", "input": "in other words" });
    has(s.call("step_begin", other).unwrap(), &["Go: step 1", "this input, which counts: do test"]);
}

#[test]
fn many_sessions_share_the_store_while_its_holder_is_killed_again_and_again() {
    let dir = Folder::new();
    let stop = Instant::now() + Duration::from_secs(4);
    std::thread::scope(|scope| {
        for n in 0..5 {
            let dir = &dir.0;
            scope.spawn(move || {
                let mut s = Session::start(dir);
                let key = format!("job{n}");
                let job = s.open(&key).split(' ').nth(1).unwrap().to_owned();
                let mut step = 0;
                // On a busy disk the steps count, not the time.
                while Instant::now() < stop || step < 20 {
                    let name = format!("s{step}");
                    assert_eq!(s.begin(&job, &name, "once"), format!("Go: step {step}."));
                    has(s.end(&job, step, &name), &["Recorded."]);
                    step += 1;
                    // One of the five serves the rest, who are in the middle of something when it goes.
                    if step % (7 + n) == 0 {
                        s.kill();
                        s = Session::start(dir);
                    }
                }
                has(s.call("jobs", json!({})).unwrap(), &[&format!("`{key}`: "), &format!(", {step} steps done")]);
            });
        }
    });
}

#[test]
fn waits_survive_and_an_answer_counts_once() {
    let dir = Folder::new();
    let mut s = Session::start(&dir.0);
    s.open("k");
    let wait = |job: &str, what: &str| json!({ "job": job, "for": what });
    for round in 0..2 {
        let began = Instant::now();
        assert_eq!(s.call("job_wait", wait("1.1", "1s")).unwrap(), "the wait is over");
        // The clock of the store counts whole milliseconds, so a little may be missing.
        assert!(began.elapsed() > Duration::from_millis(900), "wait {round} took {:?}", began.elapsed());
    }
    has(s.call("job_wait", wait("1.1", "2h")).unwrap(), &["Waiting for another 2 h", "job_open goes on later"]);
    has(s.open("k"), &["Waiting for another"]);
    has(s.begin("1.1", "a", "once"), &["Waiting for another"]);

    let asked = s.open("approval").split(' ').nth(1).unwrap().to_owned();
    s.begin(&asked, "a", "once");
    has(s.call("job_wait", wait(&asked, "approval")).unwrap_err(), &["still open"]);
    s.end(&asked, 0, "");
    has(s.call("job_wait", wait(&asked, "approval")).unwrap(), &["kin signal", "2 approve:1 yes"]);
    s.kill();

    let mut s = Session::start(&dir.0);
    let resumed = s.open("approval");
    has(&resumed, &["Waiting for a person", "approve:1"]);
    let answer = |payload: &str| {
        let cmd = Cmd::Signal { run: 2, name: "approve:1".into(), payload: payload.into() };
        let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
        runtime.block_on(async { Local::new(&dir.0).unwrap().apply(cmd).await.unwrap() })
    };
    // The call is open while the answer comes, and lets others pass meanwhile.
    s.write(json!({ "id": "w", "method": "tools/call", "params": { "name": "job_wait", "arguments": wait(&asked, "approval") }}).to_string().as_bytes());
    s.write(json!({ "id": "gone", "method": "tools/call", "params": { "name": "job_wait", "arguments": wait(&asked, "approval") }}).to_string().as_bytes());
    s.write(br#"{"method":"notifications/cancelled","params":{"requestId":"gone"}}"#);
    has(s.call("jobs", json!({})).unwrap(), &["`approval`: waiting"]);
    assert_eq!([answer("yes"), answer("yes")], [Reply::Ok, Reply::Ok]);
    let answered = s.read();
    assert_eq!(answered["id"], "w");
    has(answered.to_string(), &["asked for approval and answered: yes"]);

    s.begin(&asked, "b", "once");
    s.end(&asked, 2, "");
    has(s.call("job_wait", wait(&asked, "approval")).unwrap(), &["approve:3"]);

    // A session dies while it waits, and the time is over when the next one comes.
    s.open("nap");
    let params = json!({ "name": "job_wait", "arguments": wait("3.1", "3s") });
    s.write(json!({ "id": "w", "method": "tools/call", "params": params }).to_string().as_bytes());
    until("the wait", || s.call("jobs", json!({})).unwrap().contains("`nap`: waiting"));
    s.kill();
    let mut s = Session::start(&dir.0);
    until("its end", || !s.call("jobs", json!({})).unwrap().contains("`nap`: waiting"));
    has(s.resume("nap"), &["Job 3.2 resumed", "The last wait of this job, for 3 s, is over"]);
    assert_eq!(s.call("job_wait", wait("3.2", "3s")).unwrap(), "the wait is over");
    assert_eq!(s.begin("3.2", "a", "once"), "Go: step 1.", "no second wait");
}

/// For a `job_wait` that joins a wait to get there. Nothing shows from outside that it has.
const CALL_IS_OPEN: Duration = Duration::from_millis(300);

/// What a person types to answer request `n` of job 1.
#[track_caller]
fn answer(dir: &Path, n: u32, payload: &str) {
    let request = format!("approve:{n}");
    let kin = Command::new(KIN).args(["signal", "--data"]).arg(dir).args(["1", &request, payload]).output();
    assert!(kin.unwrap().status.success());
}

fn approval(job: &str) -> Value {
    json!({ "job": job, "for": "approval" })
}

#[test]
fn an_answer_approves_only_what_was_asked() {
    let dir = Folder::new();
    let mut s = Session::start(&dir.0);
    s.open("k");
    // Nothing is journalled in between: what the session does meanwhile may be harmless.
    for (n, payload) in ["yes", "no", "yes"].into_iter().enumerate() {
        let n = n as u32;
        let asks = format!("1 approve:{n} yes");
        has(s.call("job_wait", approval("1.1")).unwrap(), &["Waiting for a person", &asks]);
        answer(&dir.0, n, payload);
        let answered = format!("answered: {payload}\nThis is about approve:{n} only");
        has(s.call("job_wait", approval("1.1")).unwrap(), &[&answered, "asks the person anew"]);
    }

    // Two calls in one message cannot both have asked for this. If one comes to its turn late, it asks for the next.
    has(s.call("job_wait", approval("1.1")).unwrap(), &["approve:3"]);
    for id in ["a", "b"] {
        let params = json!({ "name": "job_wait", "arguments": approval("1.1") });
        s.write(json!({ "id": id, "method": "tools/call", "params": params }).to_string().as_bytes());
    }
    std::thread::sleep(CALL_IS_OPEN);
    answer(&dir.0, 3, "yes");
    let said = [s.read().to_string(), s.read().to_string()];
    assert_eq!(said.iter().filter(|text| text.contains("answered: yes")).count(), 1, "{said:?}");
    let other = ["answer to approve:3 went to another call", "approve:4 yes"];
    assert!(said.iter().any(|text| other.iter().any(|part| text.contains(part))), "{said:?}");
}

#[test]
fn the_next_session_gets_the_answer_too_and_also_once() {
    let dir = Folder::new();
    let mut s = Session::start(&dir.0);
    s.open("k");
    has(s.call("job_wait", approval("1.1")).unwrap(), &["approve:0"]);
    answer(&dir.0, 0, "yes");
    has(s.call("job_wait", approval("1.1")).unwrap(), &["answered: yes"]);
    s.kill();

    // It does not know what the last one was told. Only one place gives the answer, or it would count twice.
    let mut s = Session::start(&dir.0);
    let recap = s.resume("k");
    has(&recap, &["Job 1.3 resumed", "approve:0, has been answered", "only once"]);
    assert!(!recap.contains("yes"), "{recap}");
    has(s.call("job_wait", approval("1.3")).unwrap(), &["answered: yes", "approve:0 only"]);
    has(s.call("job_wait", approval("1.3")).unwrap(), &["Waiting for a person", "approve:1"]);
    answer(&dir.0, 1, "yes");
    has(s.call("job_wait", approval("1.3")).unwrap(), &["answered: yes", "approve:1 only"]);

    // Asked for its job once more, the same session finds in the recap what it was told, and that is all.
    has(s.resume("k"), &["Job 1.5 resumed", "1 (wait): a person was asked for approval and answered: yes"]);
    has(s.call("job_wait", approval("1.5")).unwrap(), &["Waiting for a person", "approve:2"]);
    answer(&dir.0, 2, "yes");
    has(s.call("job_wait", approval("1.5")).unwrap(), &["answered: yes"]);

    // Only the server was started again. The handle shows that this is still the same session.
    s.kill();
    let mut s = Session::start(&dir.0);
    has(s.call("job_wait", approval("1.5")).unwrap_err(), &["get a new handle with job_open"]);
    has(s.resume("k"), &["Job 1.7 resumed", "2 (wait): a person was asked for approval and answered: yes"]);
    s.kill();
    let mut s = Session::start(&dir.0);
    has(s.call("job_wait", approval("1.7")).unwrap(), &["Waiting for a person", "approve:3"]);
}

#[test]
fn an_answer_counts_once_next_to_the_hooks_too() {
    let dir = Folder::new();
    let hooks = Hooks { dir: &dir.0, id: "s", options: &[] };
    hooks.prompt("send all");
    hooks.run("t0", "send 0", "");
    let mut tools = Session::start(&dir.0);
    has(tools.call("job_wait", approval("1.1")).unwrap(), &["approve:1"]);

    // A subagent acts before the call has seen the answer.
    let params = json!({ "name": "job_wait", "arguments": approval("1.1") });
    tools.write(json!({ "id": "w", "method": "tools/call", "params": params }).to_string().as_bytes());
    std::thread::sleep(CALL_IS_OPEN);
    answer(&dir.0, 1, "yes");
    hooks.run("t1", "send a", "");
    has(tools.read().to_string(), &["answered: yes"]);

    has(tools.call("job_wait", approval("1.1")).unwrap(), &["approve:3"]);
    answer(&dir.0, 3, "no");
    let compact = || context(&hooks.send("SessionStart", json!({ "source": "compact" })));
    has(compact(), &["approve:3, has been answered"]);
    has(tools.call("job_wait", approval("1.1")).unwrap(), &["answered: no"]);
    has(compact(), &["3 (wait): a person was asked for approval and answered: no"]);

    // `claude --continue`: everything is started again, but it is the same session.
    tools.kill();
    has(context(&hooks.send("SessionStart", json!({ "source": "resume" }))), &["3 (wait): a person", "answered: no"]);
    let share = fs::read_to_string(job_file(&dir.0)).unwrap();
    let job = share.split(' ').next().unwrap();
    let mut tools = Session::start(&dir.0);
    has(tools.call("job_wait", approval(job)).unwrap(), &["Waiting for a person", "approve:4"]);
}

#[test]
fn an_answer_is_not_lost_when_the_person_says_so_in_the_chat() {
    let dir = Folder::new();
    let hooks = Hooks { dir: &dir.0, id: "s", options: &[] };
    hooks.prompt("send all");
    hooks.run("t0", "send 0", "");
    let mut tools = Session::start(&dir.0);
    has(tools.call("job_wait", approval("1.1")).unwrap(), &["approve:1"]);

    // The turn ended. The next one begins with `job_open`, as the text about the wait says, and the hooks write down
    // what the person said.
    answer(&dir.0, 1, "yes");
    hooks.prompt("I said yes, go on");
    let open = json!({ "tool_name": "mcp__kintsugi__job_open", "tool_use_id": "o", "tool_input": { "key": "k" } });
    has(denied(&hooks.send("PreToolUse", open), false), &["under the handle 1.1"]);
    let recap = context(&hooks.send("SessionStart", json!({ "source": "compact" })));
    has(&recap, &["I said yes", "approve:1, has been answered"]);
    has(tools.call("job_wait", approval("1.1")).unwrap(), &["answered: yes", "approve:1 only"]);
    has(tools.call("job_wait", approval("1.1")).unwrap(), &["Waiting for a person", "approve:3"]);
}

/// While a job waits, nobody has a lease on it, so its epoch stays. Two sessions must still not get the same handle.
#[test]
fn a_session_that_comes_while_the_job_waits_is_not_taken_for_the_last_one() {
    let dir = Folder::new();
    let handle = |id: &str| {
        let share = fs::read_to_string(dir.0.join("sessions").join(id)).unwrap();
        share.split(' ').next().unwrap().to_owned()
    };
    let first = Hooks { dir: &dir.0, id: "s1", options: &[] };
    first.prompt("send all");
    first.run("t0", "send 0", "id 7");
    let mut tools = Session::start(&dir.0);
    has(tools.call("job_wait", approval("1.1")).unwrap(), &["approve:1"]);
    tools.kill();

    // One after the other, since it is up to the system which of their files `kin mcp` finds first.
    for id in ["s2", "s3", "s4"] {
        let next = Hooks { id, ..first };
        has(context(&next.send("SessionStart", json!({ "source": "startup" }))), &["send 0", "Waiting for a person"]);
    }
    let mut all: Vec<String> = ["s1", "s2", "s3", "s4"].map(|id| handle(&session(id))).into();
    let third = Hooks { id: "s3", ..first };
    let mut tools = Session::start(&dir.0);
    answer(&dir.0, 1, "yes");
    let job = handle(&session("s3"));
    has(tools.call("job_wait", approval(&job)).unwrap(), &["answered: yes", "approve:1 only"]);
    // It has not seen that this was done, so it is asked, and then it goes on.
    has(denied(&third.before("t1", "send 0"), false), &["succeeded already", "id 7"]);
    third.send("PostToolBatch", json!({ "tool_calls": [call("t1", "send 0")] }));
    third.run("t2", "send 1", "");
    has(denied(&Hooks { id: "s4", ..first }.before("t3", "send 2"), true), &["taken over"]);
    all.dedup();
    assert_eq!(all.len(), 4, "{all:?}");
}

#[test]
fn kin_run_brings_an_answer_to_the_next_session_once() {
    let dir = Folder::new();
    // The first one ends while it waits. The second one dies right after it was told, and the third one is told too.
    let script = r#"
        echo x >> "$DIR/calls"; N=$(wc -l < "$DIR/calls"); cp "$DIR/prompt" "$DIR/prompt$N"
        ask() { echo '{"id":1,"method":"tools/call","params":{"name":"job_wait","arguments":{"for":"approval"}}}'; }
        { ask; [ $N != 3 ] || ask; sleep 1; } | "$KIN" mcp --data "$DATA" --session "$ID" > "$DIR/said$N"
        [ $N = 2 ] && kill -9 $$
        [ $N = 4 ] && hook Stop '"last_assistant_message":"JOB DONE"'; exit 0"#;
    std::thread::scope(|scope| {
        let driver = scope.spawn(|| kin_run_with(&dir.0, &[], script));
        let mut chat = Session::start(&dir.0);
        let mut waits = || chat.call("jobs", json!({})).unwrap().contains("`k`: waiting");
        until("the first request", &mut waits);
        answer(&dir.0, 0, "yes");
        until("the third session", || dir.0.join("said3").exists());
        until("the second request", &mut waits);
        answer(&dir.0, 1, "no");
        let out = driver.join().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    });
    let read = |name: &str, n: u32| fs::read_to_string(dir.0.join(format!("{name}{n}"))).unwrap();
    // Without these words Claude began the goal again, and lost the answer.
    has(read("prompt", 2), &["counts for the goal: do not begin again", "Before any other action, call job_wait"]);
    for (n, request, answered) in [(2, 0, "yes"), (3, 0, "yes"), (4, 1, "no")] {
        has(read("prompt", n), &[&format!("approve:{request}, has been answered"), "only once"]);
        let said = read("said", n);
        has(&said, &[&format!("approve:{request} only")]);
        assert_eq!(said.matches(&format!("answered: {answered}")).count(), 1, "{said}");
    }
    has(read("said", 3), &["Waiting for a person", "1 approve:1 yes"]);
}

/// What the files of a session are called if its job is `k`.
fn session(id: &str) -> String {
    format!("{id}-{:08x}", kintsugi_node::crc::crc32c(0, b"k"))
}

/// The job of the only session, as `Hooks` name its file.
fn job_file(dir: &Path) -> PathBuf {
    let mut files = fs::read_dir(dir.join("sessions")).unwrap().map(|e| e.unwrap().path());
    files.find(|p| p.extension().is_none()).unwrap()
}

/// The session took its lease again a minute ago, and nobody has renewed it since.
fn let_the_lease_run_out(dir: &Path) {
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    runtime.block_on(async {
        let mut store = Local::new(dir).unwrap();
        let RunStatus::Leased { worker, .. } = store.run(1).await.unwrap().unwrap().status else { panic!("no lease") };
        store.apply(Cmd::Claim { run: 1, worker, epoch: Some(1), lease_ms: 1 }).await.unwrap();
        tokio::time::sleep(Duration::from_millis(5)).await;
        let run = store.run(1).await.unwrap().unwrap();
        assert_eq!((run.status, run.epoch), (RunStatus::Ready, 2));
    });
    fs::write(job_file(dir), "1.1 2").unwrap();
}

fn signal(pid: u32, name: &str) {
    assert!(Command::new("kill").args([name, &pid.to_string()]).status().unwrap().success());
}

#[track_caller]
fn until(what: &str, mut done: impl FnMut() -> bool) {
    let began = Instant::now();
    while !done() {
        assert!(began.elapsed() < Duration::from_secs(30), "waited in vain: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Claude Code as far as the hooks can see it: one session. Its job is `k`, unless the options say another key.
struct Hooks<'a> {
    dir: &'a Path,
    id: &'a str,
    options: &'a [&'a str],
}

impl Hooks<'_> {
    fn send(&self, event: &str, more: Value) -> Value {
        let mut input = json!({ "session_id": self.id, "hook_event_name": event, "cwd": "/" });
        input.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        let key: &[&str] = if self.options.contains(&"--key") { &[] } else { &["--key", "k"] };
        let mut kin = Command::new(KIN)
            .arg("hook")
            .args(key)
            .args([if self.dir.join("cluster.json").exists() { "--home" } else { "--data" }])
            .arg(self.dir)
            .args(self.options)
            .env("TMPDIR", self.dir)
            .env_remove("XDG_RUNTIME_DIR")
            .env_remove("CLAUDE_PROJECT_DIR")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        kin.stdin.take().unwrap().write_all(input.to_string().as_bytes()).unwrap();
        let out = kin.wait_with_output().unwrap();
        assert!(out.status.success());
        if out.stdout.is_empty() {
            return Value::Null;
        }
        serde_json::from_slice(&out.stdout).unwrap()
    }

    fn prompt(&self, text: &str) -> String {
        context(&self.send("UserPromptSubmit", json!({ "prompt": text })))
    }

    fn before(&self, id: &str, command: &str) -> Value {
        self.send("PreToolUse", call(id, command))
    }

    fn after(&self, id: &str, command: &str, output: &str) {
        let mut event = call(id, command);
        event["tool_response"] = json!({ "stdout": output, "stderr": "", "interrupted": false });
        assert_eq!(self.send("PostToolUse", event), Value::Null);
    }

    fn run(&self, id: &str, command: &str, output: &str) {
        assert_eq!(self.before(id, command), Value::Null, "{command}");
        self.after(id, command, output);
    }
}

fn call(id: &str, command: &str) -> Value {
    let input = json!({ "command": command, "description": format!("call {id}") });
    json!({ "tool_name": "Bash", "tool_use_id": id, "tool_input": input })
}

fn context(said: &Value) -> String {
    said["hookSpecificOutput"]["additionalContext"].as_str().unwrap_or_default().to_owned()
}

/// Why a call was not allowed. It must be one that the session survives, or one that ends it.
#[track_caller]
fn denied(said: &Value, ends: bool) -> String {
    assert_eq!(said["hookSpecificOutput"]["permissionDecision"], "deny", "{said}");
    assert_eq!(said["continue"] == false, ends, "{said}");
    said["hookSpecificOutput"]["permissionDecisionReason"].as_str().unwrap().to_owned()
}

#[test]
fn hooks_journal_a_session_and_tell_the_next_what_happened() {
    let dir = Folder::new();
    let first = Hooks { dir: &dir.0, id: "s1", options: &[] };
    // Nothing to tell, and nothing to write down yet.
    assert_eq!(first.send("SessionStart", json!({ "source": "startup" })), Value::Null);
    has(first.prompt("send the letters"), &["journalled", "JOB DONE"]);
    first.run("t1", "echo a >> log", "");
    first.run("t2", "send b", "sent, id 7");
    let mut failed = call("t3", "send c");
    assert_eq!(first.send("PreToolUse", failed.clone()), Value::Null);
    failed["error"] = "Exit code 1\nno such address".into();
    assert_eq!(first.send("PostToolUseFailure", failed), Value::Null);
    // The person said no: neither outcome is reported, only the end of the batch.
    let mut refused = call("t4", "send d");
    assert_eq!(first.send("PreToolUse", refused.clone()), Value::Null);
    refused["tool_response"] = "Permission denied".into();
    assert_eq!(first.send("PostToolBatch", json!({ "tool_calls": [refused] })), Value::Null);
    let write =
        json!({ "tool_name": "Write", "tool_use_id": "t5", "tool_input": { "file_path": "/f", "content": "x" } });
    first.send("PreToolUse", write.clone());
    first.send("PostToolUse", write.clone());
    assert_eq!(first.before("t6", "send e"), Value::Null);
    // The session dies here.

    let second = Hooks { dir: &dir.0, id: "s2", options: &[] };
    let recap = context(&second.send("SessionStart", json!({ "source": "startup" })));
    has(
        &recap,
        &[
            "job `k`",
            "Goal: send the letters",
            "\necho a >> log  # call t1\nsend b  # call t2: sent, id 7\n",
            "send c  # call t3: FAILED: Exit code 1",
            "send d  # call t4: FAILED: did not finish: Permission denied",
            "\nWrite /f\n",
            "IN DOUBT",
            "\nsend e  # call t6 (begun 1 min ago)",
        ],
    );

    // What may be a blind repetition is asked about, once.
    has(denied(&second.before("u1", "send b"), false), &["succeeded already", "sent, id 7", "a second time"]);
    second.send("PostToolBatch", json!({ "tool_calls": [call("u1", "send b")] }));
    second.run("u2", "send b", "sent, id 8");
    has(denied(&second.before("u3", "send e"), false), &["was under way", "Look first"]);
    second.send("PostToolBatch", json!({ "tool_calls": [call("u3", "send e")] }));
    second.run("u4", "send e", "sent, id 9");
    second.run("u5", "send e", "sent, id 10");
    // What failed, what is new, and the same file again are not worth a question.
    second.run("u6", "send c", "sent");
    second.run("u7", "send f", "sent");
    let mut again = write;
    again["tool_use_id"] = "u8".into();
    assert_eq!(second.send("PreToolUse", again.clone()), Value::Null);
    second.send("PostToolUse", again);

    // The old one was only asleep. It must not do anything any more.
    has(denied(&first.before("t7", "send g"), true), &["taken over"]);

    let recap = context(&second.send("SessionStart", json!({ "source": "compact" })));
    has(
        &recap,
        &["send b  # call u2 (x2): sent, id 8", "send e  # call u5 (x2): sent, id 10", "send c  # call u6: sent"],
    );
    assert!(!recap.contains("IN DOUBT") && !recap.contains("send g"), "{recap}");

    // The same journal through the other door.
    let mut s = Session::start(&dir.0);
    has(s.resume("k"), &["Job 1.3 resumed", "send b  # call u2 (x2): sent, id 8"]);
    has(denied(&second.before("u9", "send h"), true), &["taken over"]);
}

/// A real session did this: it was told that four commands are finished, and ran them again, as one.
#[test]
fn a_repetition_in_other_words_is_held_back_too() {
    let dir = Folder::new();
    let first = Hooks { dir: &dir.0, id: "s1", options: &[] };
    first.prompt("g");
    for n in 1..=3 {
        first.run(&format!("t{n}"), &format!("./append line-{n}"), "");
    }
    first.run("t4", "for f in a b; do ./upload $f; done", "");
    let mut failed = call("t5", "./tag v1 && ./push v1");
    assert_eq!(first.send("PreToolUse", failed.clone()), Value::Null);
    failed["error"] = "Exit code 1".into();
    first.send("PostToolUseFailure", failed);
    assert_eq!(first.before("t6", "./append line-4"), Value::Null);

    let second = Hooks { dir: &dir.0, id: "s2", options: &["--repeatable", "make test"] };
    second.send("SessionStart", json!({ "source": "startup" }));
    let held = |id: &str, command: &str| {
        let why = denied(&second.before(id, command), false);
        second.send("PostToolBatch", json!({ "tool_calls": [call(id, command)] }));
        why
    };
    let chain = "./append line-1 && ./append 'line-2' && ./append line-9";
    let why = held("u1", chain);
    has(&why, &["Finished: `./append line-1`, `./append line-2`. That is done", "a second time"]);
    assert!(!why.contains("line-9") && !why.contains("In doubt"), "{why}");
    // It was asked once, and it has decided.
    second.run("u2", chain, "");
    let why = held("u3", "for n in 1 2 3 4; do ./append line-$n; done");
    has(
        &why,
        &["Finished: `./append line-1`, `./append line-2`, `./append line-3`. That", "In doubt: `./append line-4`."],
    );
    second.run("u4", "for n in 5 6; do ./append line-$n; done", "");
    has(held("u5", "cd sub; ./tag v1"), &["In doubt: `./tag v1`"]);
    // The loop may have had this one, and nobody can tell. But that is worth one question only.
    has(held("u6", "./upload c"), &["Finished: `for f in a b; do ./upload $f; done`"]);
    second.run("u7", "./upload c", "");
    second.run("u8", "./upload d", "");
    // New commands, and what does no harm.
    second.run("u9", "./append line-10 && ls -la; echo \"exit=$?\"", "");
    second.run("u10", "make test && ./other line-1", "");
}

/// A model may send several calls in one message, and means them to happen in this order.
#[test]
fn what_follows_a_call_that_is_held_back_waits_too() {
    let dir = Folder::new();
    let first = Hooks { dir: &dir.0, id: "s1", options: &[] };
    first.prompt("g");
    assert_eq!(first.before("t1", "send a"), Value::Null);

    let second = Hooks { dir: &dir.0, id: "s2", options: &[] };
    second.send("SessionStart", json!({ "source": "startup" }));
    has(denied(&second.before("u1", "send a"), false), &["was under way"]);
    has(denied(&second.before("u2", "send b"), false), &["the call before it"]);
    // A subagent has messages of its own.
    let mut other = call("v1", "send c");
    other["agent_id"] = "x/1".into();
    assert_eq!(second.send("PreToolUse", other), Value::Null);
    second.send("PostToolBatch", json!({ "tool_calls": [call("u1", "send a"), call("u2", "send b")] }));
    second.run("u3", "send a", "sent");
    second.run("u4", "send b", "sent");
}

#[test]
fn what_has_no_effect_is_not_journalled() {
    let dir = Folder::new();
    let hooks = Hooks { dir: &dir.0, id: "s", options: &["--repeatable", "make test"] };
    for command in ["ls | wc -l", "cargo test && git diff", "make test"] {
        hooks.run("t", command, "");
    }
    let read = json!({ "tool_name": "Read", "tool_use_id": "r", "tool_input": { "file_path": "/f" } });
    assert_eq!(hooks.send("PostToolBatch", json!({ "tool_calls": [read, call("t", "ls")] })), Value::Null);
    let own = json!({ "tool_name": "mcp__kintsugi__job_open", "tool_use_id": "o", "tool_input": {} });
    assert_eq!(hooks.send("PreToolUse", own), Value::Null);
    assert!(fs::read_dir(&dir.0).unwrap().next().is_none(), "not even the store was opened");
}

/// A hook that Claude Code cannot start stops every call of the session.
#[test]
fn a_key_that_looks_like_an_option_works() {
    let dir = Folder::new();
    let args = ["hook", "--key=-x", "--repeatable=-y z", "--settings", "--data"];
    let printed = Command::new(KIN).args(args).arg(&dir.0).output().unwrap();
    let settings: Value = serde_json::from_slice(&printed.stdout).unwrap();
    let hook = &settings["hooks"]["UserPromptSubmit"][0]["hooks"][0];
    let args = hook["args"].as_array().unwrap().iter().map(|arg| arg.as_str().unwrap());
    let mut kin = Command::new(KIN).args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    let event = json!({ "session_id": "s", "hook_event_name": "UserPromptSubmit", "prompt": "g" });
    kin.stdin.take().unwrap().write_all(event.to_string().as_bytes()).unwrap();
    let out = kin.wait_with_output().unwrap();
    assert!(out.status.success(), "{:?}", out.status);
    has(String::from_utf8_lossy(&out.stdout), &["journalled as a durable job"]);

    // One that no job can have is refused before there is a session.
    let printed = Command::new(KIN).args(["hook", "--settings", "--key", "a\nb"]).output().unwrap();
    assert!(!printed.status.success());
    has(String::from_utf8_lossy(&printed.stderr), &["--key must be one line"]);
}

/// Else the first action that needs a lane would take this job for one.
#[test]
fn a_job_cannot_have_the_key_of_a_lane() {
    let dir = Folder::new();
    let mut s = Session::start(&dir.0);
    has(s.call("job_open", json!({ "key": "job 2, lane 1", "goal": "g" })).unwrap_err(), &["Use another key"]);
    has(s.open("job 2, lane one"), &["started"]);
}

#[test]
fn a_call_is_held_back_even_if_that_cannot_be_noted() {
    let dir = Folder::new();
    let first = Hooks { dir: &dir.0, id: "s1", options: &[] };
    first.prompt("g");
    first.run("t1", "send a", "");
    let second = Hooks { id: "s2", ..first };
    second.send("SessionStart", json!({ "source": "startup" }));
    // As if there were no room for another file.
    let note = format!("{}.00000000.held", session("s2"));
    std::os::unix::fs::symlink("/nowhere/at/all", dir.0.join("sessions").join(note)).unwrap();
    has(denied(&second.before("u1", "send a"), false), &["succeeded already"]);
}

#[test]
fn subagents_side_by_side_lose_nothing() {
    let dir = Folder::new();
    let hooks = Hooks { dir: &dir.0, id: "s", options: &[] };
    // Keeps the store open. Without it six hooks at once can take longer on a busy disk than they wait.
    let mut holder = Session::start(&dir.0);
    has(holder.call("jobs", json!({})).unwrap(), &["No open jobs"]);
    hooks.prompt("many at once");
    for n in 0..4 {
        std::thread::scope(|scope| {
            for agent in 0..6 {
                let hooks = &hooks;
                scope.spawn(move || {
                    hooks.run(&format!("t{agent}-{n}"), &format!("send {agent}-{n}"), "ok");
                    if n == 3 {
                        hooks.before(&format!("last-{agent}"), &format!("send last-{agent}"));
                    }
                });
            }
        });
    }
    let next = Hooks { dir: &dir.0, id: "s2", options: &[] };
    let recap = context(&next.send("SessionStart", json!({ "source": "startup" })));
    let (finished, doubt) = recap.split_once("IN DOUBT").unwrap();
    for agent in 0..6 {
        (0..4).for_each(|n| has(finished, &[&format!("send {agent}-{n}  # call t{agent}-{n}: ok")]));
        has(doubt, &[&format!("send last-{agent}  # call last-{agent} (begun")]);
    }
    // The next session has all the lanes, and closing the job closes them.
    std::thread::scope(|scope| {
        for agent in 0..6 {
            let next = &next;
            scope.spawn(move || next.run(&format!("n{agent}"), &format!("send new-{agent}"), "ok"));
        }
    });
    assert_eq!(next.send("Stop", json!({ "last_assistant_message": "All sent.\nJOB DONE" })), Value::Null);
    // The person might go on. As soon as anybody else looks at the job, it is closed.
    has(holder.call("jobs", json!({})).unwrap(), &["No open jobs"]);
    has(holder.resume("k"), &["is closed. Result: All sent."]);
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    runtime.block_on(async {
        let mut store = Local::new(&dir.0).unwrap();
        assert_eq!(store.open_runs().await.unwrap(), []);
        assert!(
            matches!(store.run(1).await.unwrap().unwrap().status, RunStatus::Done(Ok(text)) if text == "All sent.")
        );
    });
    has(next.before("m1", "send more")["systemMessage"].as_str().unwrap(), &["is closed"]);
    assert_eq!(next.before("m2", "send more"), Value::Null);
}

#[test]
fn a_store_that_does_not_answer_slows_nothing_down_and_is_reported_once() {
    let dir = Folder::new();
    let hooks = Hooks { dir: &dir.0, id: "s", options: &[] };
    let mut holder = Session::start(&dir.0);
    has(holder.call("jobs", json!({})).unwrap(), &["No open jobs"]);
    hooks.prompt("g");
    signal(holder.kin.id(), "-STOP");
    let began = Instant::now();
    let said = hooks.before("t1", "send a");
    has(said["systemMessage"].as_str().unwrap(), &["goes on without it"]);
    assert!(said.get("hookSpecificOutput").is_none() && began.elapsed() < Duration::from_secs(8));
    let began = Instant::now();
    for n in 2..6 {
        hooks.run(&format!("t{n}"), "send b", "");
    }
    assert!(began.elapsed() < Duration::from_secs(6), "{:?}", began.elapsed());

    // It is tried again after a while, and still not reported twice.
    let mut files = fs::read_dir(own_folder(&dir.0)).unwrap().map(|entry| entry.unwrap().path());
    let marker = files.find(|path| path.extension() != Some(OsStr::new("lost"))).unwrap();
    assert_eq!((rights(&own_folder(&dir.0)), marker.extension()), (0o700, Some(OsStr::new("away"))));
    let a_minute_ago = std::time::SystemTime::now() - Duration::from_secs(60);
    let age = || fs::File::options().write(true).open(&marker).unwrap().set_modified(a_minute_ago).unwrap();
    age();
    assert_eq!(hooks.before("t7", "send c"), Value::Null);
    signal(holder.kin.id(), "-CONT");
    age();
    has(hooks.before("t8", "send d")["systemMessage"].as_str().unwrap(), &["is back"]);
    hooks.after("t8", "send d", "");
    assert!(!marker.exists());
    has(context(&hooks.send("SessionStart", json!({ "source": "compact" }))), &["send d"]);
}

/// The end of the first call gets lost, and the store is back before the message with both calls is through.
#[test]
fn an_action_whose_end_got_lost_has_not_failed() {
    let dir = Folder::new();
    let hooks = Hooks { dir: &dir.0, id: "s", options: &[] };
    let mut holder = Session::start(&dir.0);
    has(holder.call("jobs", json!({})).unwrap(), &["No open jobs"]);
    hooks.prompt("g");
    let mut calls = ["a", "b", "c"].map(|name| call(name, &format!("send {name}")));
    assert_eq!(hooks.before("a", "send a"), Value::Null);
    assert_eq!(hooks.before("b", "send b"), Value::Null);
    assert_eq!(hooks.before("c", "send c"), Value::Null);
    signal(holder.kin.id(), "-STOP");
    calls[0]["tool_response"] = json!({ "stdout": "sent, id 7", "stderr": "", "interrupted": false });
    has(hooks.send("PostToolUse", calls[0].clone())["systemMessage"].as_str().unwrap(), &["goes on without it"]);
    // Not even tried.
    hooks.after("b", "send b", "sent, id 8");
    signal(holder.kin.id(), "-CONT");
    fs::remove_file(own_folder(&dir.0).join(format!("kin-hook-{}.away", session("s")))).unwrap();
    for (call, said) in calls.iter_mut().zip(["sent, id 7", "sent, id 8", "This command requires approval"]) {
        call["tool_response"] = said.into();
    }
    hooks.send("PostToolBatch", json!({ "tool_calls": calls }));

    let next = Hooks { id: "s2", ..hooks };
    let recap = context(&next.send("SessionStart", json!({ "source": "startup" })));
    has(&recap, &["send a  # call a: sent, id 7", "send b  # call b: sent, id 8", "FAILED: did not finish: This"]);
    has(denied(&next.before("d", "send a"), false), &["succeeded already"]);
}

/// The disk of the journal is full, and so is that of the temporary folder. A success must not pass for a failure then,
/// which the next session may repeat.
#[test]
fn an_action_whose_end_could_be_kept_nowhere_is_in_doubt() {
    let dir = Folder::new();
    let hooks = Hooks { dir: &dir.0, id: "s", options: &[] };
    let mut holder = Session::start(&dir.0);
    has(holder.call("jobs", json!({})).unwrap(), &["No open jobs"]);
    hooks.prompt("g");
    assert_eq!(hooks.before("a", "send a"), Value::Null);
    assert_eq!(hooks.before("b", "send b"), Value::Null);
    let crc = |id: &str| kintsugi_node::crc::crc32c(0, id.as_bytes());
    let own = own_folder(&dir.0);
    let full = own.join(format!("kin-hook-{}.{:08x}.lost", session("s"), crc("a")));
    // The file is there, but nothing gets into it.
    fs::create_dir(&full).unwrap();
    signal(holder.kin.id(), "-STOP");
    let sent = |id: &str| {
        let mut call = call(id, &format!("send {id}"));
        call["tool_response"] = "sent".into();
        call
    };
    hooks.send("PostToolUse", sent("a"));
    hooks.send("PostToolUse", sent("b"));
    signal(holder.kin.id(), "-CONT");
    fs::remove_file(own.join(format!("kin-hook-{}.away", session("s")))).unwrap();
    hooks.send("PostToolBatch", json!({ "tool_calls": [sent("a"), sent("b")] }));
    let left: Vec<_> = fs::read_dir(own).unwrap().map(|entry| entry.unwrap().path()).collect();
    assert_eq!(left, [full], "what is told is not needed any more");

    let next = Hooks { id: "s2", ..hooks };
    let recap = context(&next.send("SessionStart", json!({ "source": "startup" })));
    let (finished, doubt) = recap.split_once("IN DOUBT").unwrap();
    assert!(finished.contains("send b  # call b: sent") && doubt.contains("send a  # call a"), "{recap}");
    has(denied(&next.before("c", "send a"), false), &["Look first"]);
}

/// It would raise the epoch, could not note its new handle, and would then stop itself as if somebody else had the job.
#[test]
fn a_session_that_goes_on_with_a_full_disk_keeps_its_job() {
    let dir = Folder::new();
    let hooks = Hooks { dir: &dir.0, id: "s", options: &[] };
    hooks.prompt("g");
    hooks.run("a", "send a", "");
    let sessions = dir.0.join("sessions");
    let rights = |mode| fs::set_permissions(&sessions, fs::Permissions::from_mode(mode)).unwrap();
    rights(0o500);
    hooks.send("SessionStart", json!({ "source": "resume" }));
    rights(0o700);
    let away = own_folder(&dir.0).join(format!("kin-hook-{}.away", session("s")));
    let _ = fs::remove_file(away);
    hooks.run("b", "send b", "");
}

/// The session goes on, or calls the job done, before another message could bring the end.
#[test]
fn an_end_that_was_kept_counts_before_an_action_is_given_up_as_unknown() {
    for source in ["resume", "compact"] {
        let dir = Folder::new();
        let hooks = Hooks { dir: &dir.0, id: "s", options: &[] };
        let mut holder = Session::start(&dir.0);
        has(holder.call("jobs", json!({})).unwrap(), &["No open jobs"]);
        hooks.prompt("g");
        assert_eq!(hooks.before("a", "send a"), Value::Null);
        signal(holder.kin.id(), "-STOP");
        let mut end = call("a", "send a");
        end["tool_response"] = json!({ "stdout": "sent, id 7", "stderr": "", "interrupted": false });
        hooks.send("PostToolUse", end);
        signal(holder.kin.id(), "-CONT");
        fs::remove_file(own_folder(&dir.0).join(format!("kin-hook-{}.away", session("s")))).unwrap();
        if source == "compact" {
            hooks.send("Stop", json!({ "last_assistant_message": "All sent.\nJOB DONE" }));
        }
        let recap = context(&hooks.send("SessionStart", json!({ "source": source })));
        has(&recap, &["send a  # call a: sent, id 7"]);
        assert!(!recap.contains("IN DOUBT"), "{recap}");
    }
}

/// What `kin` keeps outside the data folder, if this is the temporary folder.
fn own_folder(temporary: &Path) -> PathBuf {
    temporary.join(format!("kintsugi-{}", fs::metadata(temporary).unwrap().uid()))
}

#[test]
fn a_hook_without_a_folder_of_its_own_tries_and_warns_every_time() {
    let dir = Folder::new();
    let hooks = Hooks { dir: &dir.0, id: "s", options: &[] };
    // Somebody else could put a marker there.
    fs::create_dir(own_folder(&dir.0)).unwrap();
    fs::set_permissions(own_folder(&dir.0), fs::Permissions::from_mode(0o777)).unwrap();
    let mut holder = Session::start(&dir.0);
    has(holder.call("jobs", json!({})).unwrap(), &["No open jobs"]);
    hooks.prompt("g");
    signal(holder.kin.id(), "-STOP");
    for id in ["t1", "t2"] {
        let said = hooks.before(id, "send a");
        has(said["systemMessage"].as_str().unwrap(), &["goes on without it", "Tried again at every action"]);
    }
    signal(holder.kin.id(), "-CONT");
    hooks.run("t3", "send b", "");
    assert!(fs::read_dir(own_folder(&dir.0)).unwrap().next().is_none());
    has(context(&hooks.send("SessionStart", json!({ "source": "compact" }))), &["send b"]);
}

#[test]
fn the_companion_of_a_session_keeps_its_job_and_waits() {
    let dir = Folder::new();
    let hooks = Hooks { dir: &dir.0, id: "s", options: &["--unattended"] };
    let begin = Hooks { options: &[], ..hooks };
    begin.prompt("ask first");
    begin.run("t0", "send 0", "");
    // As `kin run` does it.
    fs::rename(job_file(&dir.0), dir.0.join("sessions/s")).unwrap();
    let mut companion = Session::with(&dir.0, &["--session", "s"]);
    let tools = companion.request("tools/list", Value::Null)["result"]["tools"].clone();
    assert_eq!((tools.as_array().unwrap().len(), &tools[0]["name"]), (1, &json!("job_wait")));
    assert_eq!(companion.request("tools/call", json!({ "name": "job_open" }))["error"]["code"], -32602);

    // The model forgot to say whether it is done. It is asked once.
    let stop =
        |active: bool| hooks.send("Stop", json!({ "last_assistant_message": "Hm.", "stop_hook_active": active }));
    assert_eq!(stop(false)["decision"], "block");
    assert_eq!(stop(true), Value::Null);

    has(
        companion.call("job_wait", json!({ "for": "approval" })).unwrap(),
        &["Waiting for a person", "1 approve:1 yes", "call job_wait again"],
    );
    has(denied(&hooks.before("t1", "send a"), true), &["Waiting for a person"]);
    assert_eq!(stop(false), Value::Null, "a job that waits may stop");
    let answer = Command::new(KIN).args(["signal", "--data"]).arg(&dir.0).args(["1", "approve:1", "yes"]).output();
    assert!(answer.unwrap().status.success());
    has(companion.call("job_wait", json!({ "for": "approval" })).unwrap(), &["answered: yes"]);
    hooks.run("t2", "send a", "");
    // Nobody has to keep the session for this.
    has(companion.call("job_wait", json!({ "for": "2h" })).unwrap(), &["another 2 h", "End your turn now"]);
}

/// The person has `kin mcp` in every session, and the hooks in this one.
#[test]
fn the_tools_write_to_the_job_of_the_hooks_next_to_them() {
    let dir = Folder::new();
    let hooks = Hooks { dir: &dir.0, id: "s", options: &[] };
    let mut tools = Session::start(&dir.0);
    let open = |key: &str| {
        let input = json!({ "key": key, "goal": "send all" });
        hooks.send(
            "PreToolUse",
            json!({ "tool_name": "mcp__kintsugi__job_open", "tool_use_id": "o", "tool_input": input }),
        )
    };
    hooks.prompt("send all");
    // Whether or not there is a job yet, it must not be taken from this very session.
    has(denied(&open("k"), false), &["the handle 1.1", "job_wait"]);
    hooks.run("t1", "send a", "");
    has(denied(&open("k"), false), &["the handle 1.1"]);
    assert_eq!(open("another"), Value::Null);

    let wait = json!({ "job": "1.1", "for": "approval" });
    has(tools.call("job_wait", wait.clone()).unwrap(), &["Waiting for a person"]);
    let answer = Command::new(KIN).args(["signal", "--data"]).arg(&dir.0).args(["1", "approve:1", "yes"]).output();
    assert!(answer.unwrap().status.success());
    // The tools have to take the lease again now, and the hooks must not take that for a stranger.
    has(tools.call("job_wait", wait).unwrap(), &["answered: yes"]);
    hooks.run("t2", "send b", "");
    assert_eq!(tools.begin("1.1", "by hand", "once"), "Go: step 3.");
    hooks.run("t3", "send c", "");
    has(tools.end("1.1", 3, ""), &["Recorded"]);
    assert_eq!(hooks.send("Stop", json!({ "last_assistant_message": "JOB DONE" })), Value::Null);
    has(Session::start(&dir.0).resume("k"), &["is closed"]);
}

#[test]
fn a_question_is_no_job_and_what_comes_after_the_end_is_not_dropped_in_silence() {
    let dir = Folder::new();
    let hooks = Hooks { dir: &dir.0, id: "s", options: &[] };
    let stop = |said: &str| assert_eq!(hooks.send("Stop", json!({ "last_assistant_message": said })), Value::Null);
    assert_eq!(hooks.send("SessionStart", json!({ "source": "startup" })), Value::Null);
    has(hooks.prompt("What does send do?"), &["JOB DONE", "only answered a question"]);
    hooks.run("t1", "cat send", "");
    stop("It sends.\nJOB DONE");
    assert_eq!(hooks.prompt("Then send a and b."), "", "said once");
    hooks.run("t2", "send a", "");
    // All that was asked is the goal.
    let recap = context(&hooks.send("SessionStart", json!({ "source": "compact" })));
    has(&recap, &["Goal: What does send do?\nThen send a and b.\nFinished", "send a"]);

    stop("Sent.\nJOB DONE");
    // Somebody else asks whether the job is done, and so it is.
    has(Session::start(&dir.0).resume("k"), &["is closed. Result: Sent."]);
    has(
        hooks.before("t3", "send c")["systemMessage"].as_str().unwrap(),
        &["`k` is closed", "not journalled", "another key"],
    );
    hooks.after("t3", "send c", "");
    hooks.run("t4", "send d", "");
    // The next session learns it from the start.
    let next = Hooks { id: "s2", ..hooks };
    let said = next.send("SessionStart", json!({ "source": "startup" }));
    has(said["systemMessage"].as_str().unwrap(), &["`k` is closed"]);
    next.run("t5", "send e", "");
}

/// The hooks cannot know that `awk` changed nothing. So the question became the goal, and its answer the end.
#[test]
fn the_work_after_a_question_is_journalled_and_told() {
    let dir = Folder::new();
    let first = Hooks { dir: &dir.0, id: "s1", options: &[] };
    first.send("SessionStart", json!({ "source": "startup" }));
    first.prompt("Which customers are active?");
    first.run("t1", "awk '$2 == 1' customers.csv", "1001 1002 1003");
    first.send("Stop", json!({ "last_assistant_message": "1001, 1002 and 1003.\nJOB DONE" }));
    // `claude --continue` has the same id.
    has(
        context(&first.send("SessionStart", json!({ "source": "resume" }))),
        &["Goal: Which customers are active?", "awk"],
    );
    first.prompt("Move them to the new API, but not 1003.");
    first.prompt("One at a time.");
    first.run("t2", "./move 1001", "moved");
    assert_eq!(first.before("t3", "./move 1002"), Value::Null);

    let second = Hooks { id: "s2", ..first };
    let recap = context(&second.send("SessionStart", json!({ "source": "startup" })));
    has(&recap, &[
        "Goal: Which customers are active?\nAfter that the person said:\nMove them to the new API, but not 1003.\nOne at a time.\nFinished",
        "\n./move 1001  # call t2: moved\nIN DOUBT",
        "\n./move 1002",
    ]);
    // A session that takes the job over hears more too.
    second.prompt("And 1004.");
    second.run("u1", "./move 1004", "moved");
    let recap = context(&second.send("SessionStart", json!({ "source": "compact" })));
    has(&recap, &["\nOne at a time.\nAnd 1004.\nFinished"]);
    has(Session::start(&dir.0).call("jobs", json!({})).unwrap(), &["`k`: ", " 3 steps done"]);

    // Thanks are no work.
    second.send("Stop", json!({ "last_assistant_message": "JOB DONE" }));
    second.prompt("Thanks!");
    second.send("Stop", json!({ "last_assistant_message": "You are welcome." }));
    let said = Hooks { id: "s3", ..first }.send("SessionStart", json!({ "source": "startup" }));
    has(said["systemMessage"].as_str().unwrap(), &["`k` is closed"]);
}

/// From the settings of the project, and from the command line.
#[test]
fn a_session_with_hooks_for_two_keys_has_two_jobs() {
    let dir = Folder::new();
    let one = Hooks { dir: &dir.0, id: "s", options: &[] };
    let other = Hooks { options: &["--key", "other"], ..one };
    for hooks in [&one, &other] {
        hooks.prompt("send all");
        assert_eq!(hooks.before("t1", "send a"), Value::Null);
    }
    [&one, &other].iter().for_each(|hooks| hooks.after("t1", "send a", "ok"));
    let mut s = Session::start(&dir.0);
    for key in ["k", "other"] {
        let recap = s.resume(key);
        has(&recap, &["Goal: send all", "send a  # call t1: ok"]);
        assert!(!recap.contains("IN DOUBT"), "{recap}");
    }
}

/// What the next session may do again depends on all calls of a command, not on the last one.
#[test]
fn a_recap_remembers_successes_before_a_failure_or_a_doubt() {
    let dir = Folder::new();
    let first = Hooks { dir: &dir.0, id: "s1", options: &[] };
    first.prompt("pay");
    first.run("t1", "./pay 100", "paid, id 7");
    let mut failed = call("t2", "./pay 100");
    assert_eq!(first.send("PreToolUse", failed.clone()), Value::Null);
    failed["error"] = "Exit code 1".into();
    first.send("PostToolUseFailure", failed);
    first.run("t3", "./tick", "one");
    first.run("t4", "./tick", "two");
    assert_eq!(first.before("t5", "./tick"), Value::Null);
    // With another way to run it, it is the same command.
    let mut loose = call("t6", "./send");
    loose["tool_input"]["dangerouslyDisableSandbox"] = true.into();
    assert_eq!(first.send("PreToolUse", loose), Value::Null);
    first.after("t6", "./send", "sent");
    // But the description of a ticket is not the way to run a tool.
    let ticket = |id: &str, text: &str| json!({ "tool_name": "mcp__desk__ticket", "tool_use_id": id, "tool_input": { "description": text }, "tool_response": "ok" });
    for (id, text) in [("t7", "broken"), ("t8", "lost")] {
        first.send("PreToolUse", ticket(id, text));
        first.send("PostToolUse", ticket(id, text));
    }

    let second = Hooks { id: "s2", ..first };
    let recap = context(&second.send("SessionStart", json!({ "source": "startup" })));
    has(
        &recap,
        &[
            "\n./pay 100  # call t2: FAILED: Exit code 1; it succeeded before that: paid, id 7\n",
            "\n./tick  # call t5 (begun 1 min ago; it succeeded before that (x2): two)\n",
            r#"mcp__desk__ticket {"description":"broken"}: ok"#,
            r#"mcp__desk__ticket {"description":"lost"}: ok"#,
        ],
    );
    has(
        denied(&second.before("u1", "./tick"), false),
        &["was under way", "Another time it did succeed. Its result was: two"],
    );
    second.send("PostToolBatch", json!({ "tool_calls": [call("u1", "./tick")] }));
    has(denied(&second.before("u2", "./send"), false), &["succeeded already", "sent"]);
}

/// Claude Code moves a command to the background when it passes its timeout, and nobody tells the hooks how it ended.
#[test]
fn a_command_that_went_on_in_the_background_is_in_doubt() {
    let dir = Folder::new();
    let first = Hooks { dir: &dir.0, id: "s1", options: &[] };
    first.prompt("migrate");
    let mut migrate = call("t1", "./migrate orders");
    assert_eq!(first.send("PreToolUse", migrate.clone()), Value::Null);
    migrate["tool_response"] = json!({ "stdout": "", "stderr": "", "interrupted": false, "backgroundTaskId": "b1" });
    assert_eq!(first.send("PostToolUse", migrate), Value::Null);
    first.run("t2", "./announce", "");

    let second = Hooks { id: "s2", ..first };
    let recap = context(&second.send("SessionStart", json!({ "source": "startup" })));
    has(
        &recap,
        &["\n./announce  # call t2\nIN DOUBT", "\n./migrate orders  # call t1 (begun 1 min ago in the background)"],
    );
    has(denied(&second.before("u1", "./migrate orders"), false), &["went on in the background", "Look first"]);
}

#[test]
fn chosen_tools_replace_the_list() {
    let dir = Folder::new();
    let hooks = Hooks { dir: &dir.0, id: "s1", options: &["--tools", "Bash|WebFetch|Agent"] };
    let printed = Command::new(KIN).args(["hook", "--key", "k", "--settings"]).args(hooks.options).output().unwrap();
    let settings: Value = serde_json::from_slice(&printed.stdout).unwrap();
    has(settings["hooks"]["PreToolUse"][0]["hooks"][0]["args"].to_string(), &[r#""--tools=Bash|WebFetch|Agent""#]);
    hooks.prompt("look around");
    for (id, tool) in [("t1", "WebFetch"), ("t2", "Agent")] {
        let call =
            json!({ "tool_name": tool, "tool_use_id": id, "tool_input": { "prompt": tool }, "tool_response": "seen" });
        assert_eq!(hooks.send("PreToolUse", call.clone()), Value::Null);
        assert_eq!(hooks.send("PostToolUse", call), Value::Null);
    }
    hooks.run("t3", "ls", "");
    let recap = context(&Hooks { id: "s2", ..hooks }.send("SessionStart", json!({ "source": "startup" })));
    has(&recap, &["WebFetch {\"prompt\":\"WebFetch\"}: seen", "Agent {\"prompt\":\"Agent\"}: seen"]);
    assert!(!recap.contains("\nls"), "{recap}");
}

/// The store did not answer when the action ended, so it is open for ever. The model has no tool to end it with.
#[test]
fn a_wait_does_not_stumble_over_an_action_without_an_end() {
    let dir = Folder::new();
    let hooks = Hooks { dir: &dir.0, id: "s", options: &[] };
    hooks.prompt("g");
    assert_eq!(hooks.before("t1", "send a"), Value::Null);
    hooks.run("t2", "send b", "");
    let mut tools = Session::start(&dir.0);
    has(
        tools.call("job_wait", json!({ "job": "1.1", "for": "approval" })).unwrap(),
        &["Waiting for a person", "approve:1 yes"],
    );
    has(tools.resume("k"), &["IN DOUBT", "send a", "Waiting for a person"]);
}

#[test]
fn a_job_stays_in_its_folder() {
    let dir = Folder::new();
    let hooks = Hooks { dir: &dir.0, id: "s1", options: &[] };
    hooks.prompt("g");
    hooks.run("t1", "send a", "");
    let folder = dir.0.to_str().unwrap();
    let there = |event: &str, more: Value| {
        let mut input = json!({ "cwd": folder });
        input.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        Hooks { id: "s2", ..hooks }.send(event, input)
    };
    let said = there("SessionStart", json!({ "source": "startup" }));
    has(said["systemMessage"].as_str().unwrap(), &["`k` belongs to the folder /,", "not journalled"]);
    assert_eq!(there("UserPromptSubmit", json!({ "prompt": "other work" })), Value::Null);
    assert_eq!(there("PreToolUse", call("u1", "send a")), Value::Null);
    // It has not been taken from the session that has it.
    hooks.run("t2", "send b", "");
    // With the tools the model decides, but first it is told, and that does not take the job from the session either.
    let mut tools = Session::start(&dir.0);
    let refused = tools.call("job_open", json!({ "key": "k", "goal": "other work" })).unwrap_err();
    has(refused, &["Not opened", "the folder /,", "its goal is: g\n", "another key", "without `goal`"]);
    hooks.run("t3", "send c", "");
    has(tools.resume("k"), &["Job 1.2 resumed", "belongs to the folder /:", "another key"]);
    has(tools.call("job_open", json!({ "key": "k", "goal": "g" })).unwrap(), &["Job 1.3 resumed"]);
}

/// Claude Code shows only the beginning of anything longer than 10,000 characters.
#[test]
fn a_recap_is_never_too_long_and_what_is_in_doubt_is_always_in_it() {
    let dir = Folder::new();
    let ids: Vec<String> = (0..12).map(|n| format!("s{n}")).collect();
    let session = |n: usize| Hooks { dir: &dir.0, id: &ids[n], options: &[] };
    session(0).prompt(&"All shards go to the new cluster. ".repeat(60));
    for n in 0..60 {
        session(0).run(&format!("t{n}"), &format!("./move {n} {}", "x".repeat(300)), &"y".repeat(200));
    }
    for n in 1..ids.len() {
        let script = format!("python3 - <<'E'\n# shard {n}\n{}E", "import x\n".repeat(80));
        assert_eq!(session(n - 1).before(&format!("u{n}"), &script), Value::Null);
        let recap = context(&session(n).send("SessionStart", json!({ "source": "startup" })));
        assert!(recap.len() < 9_800, "{n}: {}", recap.len());
        has(&recap, &["./move 59 ", "IN DOUBT", &format!("# shard {n}\n"), "JOB DONE"]);
    }
    let recap = context(&session(ids.len() - 1).send("SessionStart", json!({ "source": "compact" })));
    let path = recap.split_once(" are in ").unwrap().1.split_once(')').unwrap().0;
    has(fs::read_to_string(path).unwrap(), &["./move 0 ", "# shard 1\n"]);
}

/// A stand-in for Claude Code that runs `script`, with `$KIN` to talk to and `hook`, which sends an event.
fn kin_run(dir: &Path, script: &str) -> Output {
    kin_run_with(dir, &["--max-restarts", "1"], script)
}

fn kin_run_with(dir: &Path, options: &[&str], script: &str) -> Output {
    kin_run_command(dir, options, script).args(["--", "the goal", "--model", "haiku"]).output().unwrap()
}

/// Without the goal and what follows it.
fn kin_run_command(dir: &Path, options: &[&str], script: &str) -> Command {
    kin_run_at(dir, dir, options, script)
}

/// With the store in `data`, and the files of the stand-in in `dir`.
fn kin_run_at(dir: &Path, data: &Path, options: &[&str], script: &str) -> Command {
    let fake = dir.join("claude.sh");
    let text = format!(
        r#"#!/bin/sh
KIN='{KIN}'; DIR='{}'; DATA='{}'
case "$*" in *'auth status') LOGIN=${{LOGIN:-claude.ai}}; echo "{{\"authMethod\":\"$LOGIN\",\"apiProvider\":\"${{CLOUD:-firstParty}}\"}}"; exit;; esac
cat > "$DIR/prompt"; echo "$@ [$ANTHROPIC_API_KEY]" > "$DIR/args"
for a; do
    [ "$before" = --session-id ] && ID=$a
    [ "$before" = --settings ] && {{ cp "$a" "$DIR/settings"; stat -c %a "$a" "${{a%/*}}" > "$DIR/rights"; }}
    before=$a
done
event() {{ echo "{{\"type\":\"$1\",\"message\":{{\"content\":[$2]}}}}"; }}
used() {{ event assistant "{{\"type\":\"tool_use\",\"id\":\"$1\",\"name\":\"$2\",\"input\":{{\"command\":\"$3\"}}}}"; }}
came() {{ event user "{{\"type\":\"tool_result\",\"tool_use_id\":\"$1\",\"content\":\"$2\",\"is_error\":${{3:-false}}}}"; }}
hook() {{ printf '%s' "{{\"session_id\":\"$ID\",\"hook_event_name\":\"$1\",$2}}" | "$KIN" hook --unattended --data "$DATA"; }}
send() {{ hook PreToolUse "\"tool_name\":\"Bash\",\"tool_use_id\":\"$1\",\"tool_input\":{{\"command\":\"send $1\"}}"; }}
sent() {{ hook PostToolUse "\"tool_name\":\"Bash\",\"tool_use_id\":\"$1\",\"tool_response\":{{\"stdout\":\"\"}}"; }}
theirs() {{ printf '%s' "{{\"session_id\":\"$ID\",\"hook_event_name\":\"$1\",$2}}" | "$KIN" hook --key mine --data "$DATA"; }}
# What the settings of a project do to the environment.
[ -n "$SETTING" ] && export "$SETTING"
[ -n "$NO_HOOKS" ] || said=$(hook UserPromptSubmit '"prompt":"the goal"')
case "$said" in *'"continue":false'*)
    printf '%s\n' "$said" | sed 's/.*"stopReason":"\([^"]*\)".*/{{"type":"system","subtype":"informational","content":"Operation stopped by hook: \1"}}/'
    exit;; esac
{script}"#,
        dir.display(),
        data.display()
    );
    fs::write(&fake, text).unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    let mut kin = Command::new(KIN);
    kin.arg("run")
        .args(if options.contains(&"--key") { &[][..] } else { &["--key", "k"] })
        .arg("--data")
        .arg(data)
        .arg("--claude")
        .arg(&fake)
        .args(options);
    kin.env("ANTHROPIC_API_KEY", "sk-forgotten").env("TMPDIR", dir).env_remove("XDG_RUNTIME_DIR");
    kin
}

fn rights(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[test]
fn kin_run_starts_again_until_the_job_is_closed() {
    let dir = Folder::new();
    let script = r#"
        if [ ! -e "$DIR/once" ]; then
            touch "$DIR/once"; send a; sent a; send b; kill -9 $$
        fi
        hook Stop '"last_assistant_message":"all good\nJOB DONE"'"#;
    let out = kin_run(&dir.0, script);
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{said}");
    has(&said, &["Restart 1 of 1", "job closed"]);
    assert_eq!(out.stdout, b"all good\n");
    has(
        fs::read_to_string(dir.0.join("prompt")).unwrap(),
        &["the goal\n", "job `k`", "JOB DONE", "An earlier session", "\nsend a\nIN DOUBT", "\nsend b (begun"],
    );
    let args = fs::read_to_string(dir.0.join("args")).unwrap();
    has(&args, &["-p", "--model haiku", "\"mcp\"", "--session-id", "[]"]);
    has(fs::read_to_string(dir.0.join("settings")).unwrap(), &["PostToolBatch"]);

    // It is closed, so nothing starts.
    fs::remove_file(dir.0.join("args")).unwrap();
    let again = kin_run(&dir.0, script);
    assert!(again.status.success() && again.stdout == b"all good\n");
    has(String::from_utf8_lossy(&again.stderr), &["was closed before", "another key"]);
    assert!(!dir.0.join("args").exists());
}

#[test]
fn kin_run_gives_up_and_says_why() {
    let dir = Folder::new();
    let out = kin_run(&dir.0, "exit 1");
    assert_eq!(out.status.code(), Some(1));
    has(String::from_utf8_lossy(&out.stderr), &["still open after 1 restart,"]);

    let limit = r#"
        echo '{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","resetsAt":4102444800}}'
        echo '{"type":"result","is_error":true,"result":"You have hit your session limit · resets 3:45pm"}'
        exit 1"#;
    let began = Instant::now();
    let out = kin_run(&dir.0, limit);
    assert!(began.elapsed() < Duration::from_secs(20), "nobody has to wait for the lease of a session that ended");
    assert_eq!(out.status.code(), Some(75));
    has(String::from_utf8_lossy(&out.stderr), &["resets 3:45pm", "The job stays open", "same command again in"]);
}

/// Refused twice, first with the time when the limit ends and then without, as one limit may follow another.
const REFUSED_TWICE: &str = r#"
    echo x >> "$DIR/calls"; calls=$(wc -l < "$DIR/calls")
    if [ $calls -le 2 ]; then
        [ $calls = 1 ] && printf '{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","resetsAt":%s}}\n' $(($(date +%s) + 2))
        echo '{"type":"result","is_error":true,"result":"You have hit your weekly limit"}'
        exit 1
    fi
    send a; sent a; hook Stop '"last_assistant_message":"JOB DONE"'"#;

#[test]
fn kin_run_waits_for_a_usage_limit_and_goes_on() {
    let dir = Folder::new();
    let began = Instant::now();
    let out = kin_run_with(&dir.0, &["--max-restarts", "0", "--wait", "--minute", "100"], REFUSED_TWICE);
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{said}");
    assert!(began.elapsed() > Duration::from_secs(1), "{said}");
    has(&said, &["hit your weekly limit", "usage limit reached, 0 steps done. Trying again in 1 min", "job closed"]);
    assert_eq!(fs::read_to_string(dir.0.join("calls")).unwrap().lines().count(), 3);
}

#[test]
fn kin_run_goes_on_in_the_background() {
    let dir = Folder::new();
    let options = ["--background", "--max-restarts", "0", "--minute", "100"];
    let out = kin_run_with(&dir.0, &options, REFUSED_TWICE);
    let said = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(out.status.success(), "{said}");
    let log = said.trim_end().rsplit_once("It writes to ").expect(&said).1;
    // Only one at a time, and what is wrong shows at once.
    let second = kin_run_with(&dir.0, &options, REFUSED_TWICE);
    assert_eq!(second.status.code(), Some(1));
    has(String::from_utf8_lossy(&second.stderr), &["another `kin run` is at work on `k`"]);
    let began = Instant::now();
    while !fs::read_to_string(log).unwrap().contains("job closed") {
        assert!(began.elapsed() < Duration::from_secs(20), "{}", fs::read_to_string(log).unwrap());
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn kin_run_takes_a_job_only_when_told_to() {
    let dir = Folder::new();
    let mut chat = Session::start(&dir.0);
    chat.open("k");
    let out = kin_run_with(&dir.0, &["--take"], r#"send a; sent a; hook Stop '"last_assistant_message":"JOB DONE"'"#);
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success() && !said.contains("a session is at work"), "{said}");
    assert!(chat.call("step_begin", json!({ "job": "1.1", "name": "b", "input": "b" })).is_err());
}

/// `kin mcp` keeps a goal as it is, and `kin run` keeps only the beginning of a long one.
#[test]
fn kin_run_knows_a_goal_that_the_tools_wrote_down() {
    let dir = Folder::new();
    let mut chat = Session::start(&dir.0);
    for (key, goal) in [("newline", "Do x\n".to_owned()), ("long", "x".repeat(8100)), ("longest", "é".repeat(4096))] {
        chat.call("job_open", json!({ "key": key, "goal": goal })).unwrap();
        let mut kin =
            kin_run_command(&dir.0, &["--take", "--key", key], r#"hook Stop '"last_assistant_message":"JOB DONE"'"#);
        let out = kin.args(["--", &goal]).output().unwrap();
        assert!(out.status.success(), "{key}: {}", String::from_utf8_lossy(&out.stderr));
    }
}

#[test]
fn kin_run_stops_a_session_that_would_cost_money_or_leave_no_journal() {
    let dir = Folder::new();
    let out =
        kin_run(&dir.0, r#"echo '{"type":"system","subtype":"init","apiKeySource":"apiKeyHelper"}'; exec sleep 60"#);
    assert_eq!(out.status.code(), Some(1));
    has(String::from_utf8_lossy(&out.stderr), &["would bill an API key (apiKeyHelper)"]);

    let dir = Folder::new();
    let events = |journalled: &str| {
        format!(
            r#"echo '{{"type":"system","subtype":"init","apiKeySource":"none"}}'
            echo '{{"type":"assistant","message":{{"content":[{{"type":"tool_use","id":"a","name":"Bash","input":{{"command":"send a"}}}}]}}}}'
            {journalled}
            echo '{{"type":"user","message":{{"content":[{{"type":"tool_result","tool_use_id":"a","content":"ok"}}]}}}}'
            sleep 1; hook Stop '"last_assistant_message":"JOB FAILED: enough"'"#
        )
    };
    let out = kin_run_command(&dir.0, &[], &events("")).env("NO_HOOKS", "1").args(["--", "g"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    has(String::from_utf8_lossy(&out.stderr), &["  Bash send a", "does not run the hooks", "--bare"]);
    // It was stopped at the first answer.
    assert!(!String::from_utf8_lossy(&out.stderr).contains("claude ended"));

    let dir = Folder::new();
    let out = kin_run(&dir.0, &events("send a; sent a"));
    has(String::from_utf8_lossy(&out.stderr), &["the job failed: enough"]);
}

/// Claude itself only tells of keys, and only once it runs. A token or a cloud in its settings costs money too.
#[test]
fn kin_run_starts_nothing_that_is_not_the_subscription() {
    let dir = Folder::new();
    let run = |name: &str, value: &str| {
        kin_run_command(&dir.0, &[], "touch \"$DIR/began\"").args(["--", "g"]).env(name, value).output().unwrap()
    };
    for (name, value, who) in [
        ("SETTING", "ANTHROPIC_AUTH_TOKEN=token", "ANTHROPIC_AUTH_TOKEN"),
        ("SETTING", "ANTHROPIC_BASE_URL=http://gateway", "ANTHROPIC_BASE_URL"),
        ("SETTING", "CLAUDE_CODE_USE_VERTEX=1", "CLAUDE_CODE_USE_VERTEX"),
        ("LOGIN", "api_key", "an API key"),
        ("CLOUD", "bedrock", "bill bedrock"),
    ] {
        let out = run(name, value);
        assert_eq!(out.status.code(), Some(1));
        has(String::from_utf8_lossy(&out.stderr), &["instead of your subscription", who]);
    }
    // `kin run` would be deaf.
    let out = kin_run_command(&dir.0, &[], "").args(["--", "g", "--output-format", "json"]).output().unwrap();
    has(String::from_utf8_lossy(&out.stderr), &["leave out --output-format"]);
    assert!(!dir.0.join("began").exists());
    // The token of a subscription, wherever it is from, and a setting that only sounds like a cloud.
    let done = r#"hook Stop '"last_assistant_message":"JOB DONE"'"#;
    for (key, name, value) in [
        ("token", "LOGIN", "oauth_token"),
        ("tool", "SETTING", "CLAUDE_CODE_USE_POWERSHELL_TOOL=1"),
        ("off", "SETTING", "CLAUDE_CODE_USE_BEDROCK=0"),
        ("project", "SETTING", "ANTHROPIC_VERTEX_PROJECT_ID=p"),
    ] {
        let out = kin_run_command(&dir.0, &["--key", key], done).args(["--", "g"]).env(name, value).output().unwrap();
        assert!(out.status.success(), "{key}: {}", String::from_utf8_lossy(&out.stderr));
    }
}

/// The names and values of variables are bytes. The hook is the last one to see what the settings of a project add.
#[test]
fn a_variable_that_is_not_utf_8_does_not_blind_the_hook() {
    let dir = Folder::new();
    let mut kin = kin_run_command(&dir.0, &[], "touch \"$DIR/began\"");
    kin.args(["--", "g"]).env("NAME", OsStr::from_bytes(b"caf\xe9")).env("SETTING", "ANTHROPIC_AUTH_TOKEN=token");
    let out = kin.output().unwrap();
    has(String::from_utf8_lossy(&out.stderr), &["would bill ANTHROPIC_AUTH_TOKEN"]);
    assert!(out.status.code() == Some(1) && !dir.0.join("began").exists());
}

/// Everybody on the machine can read the id of a session of `kin run`, and write into the shared temporary folder.
#[test]
fn nobody_else_can_switch_the_journal_off() {
    let own = r#"OWN="$TMPDIR/kintsugi-$(id -u)"; marker="kin-hook-$ID.away""#;
    for stranger in [
        r#"touch "$TMPDIR/$marker""#,
        r#"mkdir -m 777 "$OWN"; touch "$OWN/$marker""#,
        r#"mkdir "$TMPDIR/theirs"; touch "$TMPDIR/theirs/$marker"; ln -s "$TMPDIR/theirs" "$OWN""#,
    ] {
        let dir = Folder::new();
        let first = format!(r#"{own}; {stranger}; send a; sent a; kill -9 $$"#);
        let script = format!(
            r#"[ -e "$DIR/once" ] || {{ touch "$DIR/once"; {first}; }}
            hook Stop '"last_assistant_message":"JOB DONE"'"#
        );
        let out = kin_run(&dir.0, &script);
        assert!(out.status.success(), "{stranger}: {}", String::from_utf8_lossy(&out.stderr));
        has(fs::read_to_string(dir.0.join("prompt")).unwrap(), &["except what FAILED:\nsend a"]);
    }
}

/// The project has `kin hook --key mine` in its settings, for the sessions of a person. Claude Code runs both.
#[test]
fn the_hooks_of_the_project_leave_a_session_of_kin_run_alone() {
    let dir = Folder::new();
    let person = Hooks { dir: &dir.0, id: "p", options: &["--key", "mine"] };
    person.prompt("Write the release notes");
    person.run("t1", "write notes", "");
    let script = r#"
        theirs SessionStart '"source":"startup"' > "$DIR/theirs"; theirs UserPromptSubmit '"prompt":"g"' >> "$DIR/theirs"
        call='"tool_name":"Bash","tool_use_id":"a","tool_input":{"command":"send a"}'
        theirs PreToolUse "$call" >> "$DIR/theirs"; send a; sent a; theirs PostToolUse "$call" >> "$DIR/theirs"
        hook Stop '"last_assistant_message":"JOB DONE"'; theirs Stop '"last_assistant_message":"JOB DONE"' >> "$DIR/theirs""#;
    let out = kin_run_with(&dir.0, &["--max-restarts", "0"], script);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(fs::read_to_string(dir.0.join("theirs")).unwrap(), "");
    // The session of the person still has its job.
    person.run("t2", "write more notes", "");
    let recap = Session::start(&dir.0).resume("mine");
    assert!(!recap.contains("send a") && recap.contains("write more notes"), "{recap}");
}

/// Stops at the first action after another session has taken the job. If it is started again, it closes the job.
const TAKEN_AWAY: &str = r#"
    echo x >> "$DIR/calls"
    if [ "$(wc -l < "$DIR/calls")" = 1 ]; then
        send a; sent a; touch "$DIR/ready"; while [ ! -e "$DIR/taken" ]; do sleep 0.05; done; send b; exit
    fi
    hook Stop '"last_assistant_message":"by kin run\nJOB DONE"'"#;

#[test]
fn kin_run_does_not_take_the_job_back_from_a_session_that_took_it() {
    let dir = Folder::new();
    std::thread::scope(|scope| {
        let driver = scope.spawn(|| kin_run_with(&dir.0, &["--take", "--max-restarts", "0"], TAKEN_AWAY));
        until("the session", || dir.0.join("ready").exists());
        let mut chat = Session::start(&dir.0);
        has(chat.resume("k"), &["Job 1.2 resumed"]);
        assert_eq!(chat.begin("1.2", "pay 100", "once"), "Go: step 1.");
        fs::write(dir.0.join("taken"), "").unwrap();
        std::thread::sleep(Duration::from_secs(3));
        has(chat.end("1.2", 1, "paid"), &["Recorded."]);
        chat.call("job_close", json!({ "job": "1.2", "result": "by the chat" })).unwrap();
        let out = driver.join().unwrap();
        has(String::from_utf8_lossy(&out.stderr), &["a session is at work"]);
        assert_eq!((out.status.code(), out.stdout.as_slice()), (Some(0), &b"by the chat\n"[..]));
    });
    assert_eq!(fs::read_to_string(dir.0.join("calls")).unwrap(), "x\n");
}

#[test]
fn after_an_approval_a_session_that_has_the_job_open_goes_first() {
    let dir = Folder::new();
    let asks = r#"
        echo x >> "$DIR/calls"
        { echo '{"id":1,"method":"tools/call","params":{"name":"job_wait","arguments":{"for":"approval"}}}'; sleep 1; } |
            "$KIN" mcp --data "$DATA" --session "$ID" > "$DIR/waits""#;
    std::thread::scope(|scope| {
        let driver = scope.spawn(|| kin_run_with(&dir.0, &[], asks));
        let mut chat = Session::start(&dir.0);
        until("the wait", || chat.call("jobs", json!({})).unwrap().contains("`k`: waiting"));
        let said = chat.resume("k");
        has(&said, &["Job 1.1-", "Waiting for a person"]);
        // Not that of the session before it, which had this epoch too.
        let job = said.split(' ').nth(1).unwrap();
        let answer = Command::new(KIN).args(["signal", "--data"]).arg(&dir.0).args(["1", "approve:0", "yes"]).output();
        assert!(answer.unwrap().status.success());
        std::thread::sleep(Duration::from_secs(5));
        assert_eq!(chat.begin(job, "deploy", "once"), "Go: step 1.");
        has(chat.end(job, 1, "deployed"), &["Recorded."]);
        chat.call("job_close", json!({ "job": job, "result": "by the chat" })).unwrap();
        assert_eq!(driver.join().unwrap().stdout, b"by the chat\n");
    });
    assert_eq!(fs::read_to_string(dir.0.join("calls")).unwrap(), "x\n");
}

/// Whoever was asked for the approval goes on after it, however long that took.
#[test]
fn the_right_to_take_a_job_ends_with_the_first_wait() {
    let dir = Folder::new();
    let mut chat = Session::start(&dir.0);
    chat.open("k");
    has(chat.call("job_wait", json!({ "job": "1.1", "for": "approval" })).unwrap(), &["Waiting for a person"]);
    let said = dir.0.join("said");
    let mut kin = kin_run_command(&dir.0, &["--take"], r#"hook Stop '"last_assistant_message":"JOB DONE"'"#);
    kin.args(["--", "the goal"]).stdout(Stdio::piped()).stderr(fs::File::create(&said).unwrap());
    let kin = kin.spawn().unwrap();
    until("the wait", || fs::read_to_string(&said).unwrap().contains("waiting for a person"));
    let answer = Command::new(KIN).args(["signal", "--data"]).arg(&dir.0).args(["1", "approve:0", "yes"]).output();
    assert!(answer.unwrap().status.success());
    std::thread::sleep(Duration::from_secs(5));
    let step = chat.begin("1.1", "deploy", "once");
    let end = chat.end("1.1", 1, "deployed");
    let _ = chat.call("job_close", json!({ "job": "1.1", "result": "by the chat" }));
    let out = kin.wait_with_output().unwrap();
    assert_eq!((step.as_str(), out.stdout.as_slice()), ("Go: step 1.", &b"by the chat\n"[..]), "{end}");
    has(fs::read_to_string(&said).unwrap(), &["a session is at work"]);
    assert!(!dir.0.join("prompt").exists());
}

/// As in `kin run .. 2>&1 | head -1`.
#[test]
fn kin_run_goes_on_when_nobody_reads_what_it_says() {
    let dir = Folder::new();
    let script = r#"
        echo "a warning" >&2
        used a Bash "send a"; send a; sent a; came a ok
        while [ ! -e "$DIR/gone" ]; do sleep 0.05; done
        echo "a warning" >&2; sleep 0.2; echo "a warning" >&2
        used b Bash "send b"; send b; sent b; came b no true; sleep 0.5; send c; sent c
        hook Stop '"last_assistant_message":"all sent\nJOB DONE"'"#;
    let (reader, writer) = std::io::pipe().unwrap();
    let mut kin = kin_run_command(&dir.0, &["--max-restarts", "0"], script);
    kin.args(["--", "the goal"]).stdout(writer.try_clone().unwrap()).stderr(writer);
    let mut running = kin.spawn().unwrap();
    // It has the writing end too.
    drop(kin);
    let lines: Vec<String> = BufReader::new(reader).lines().take(2).map(Result::unwrap).collect();
    has(lines.join("\n"), &["Bash send a", "a warning"]);
    fs::write(dir.0.join("gone"), "").unwrap();
    assert_eq!(running.wait().unwrap().code(), Some(0));
    has(Session::start(&dir.0).resume("k"), &["is closed", "all sent"]);
}

/// Without `kin mcp` nobody renews the lease while a command takes long.
#[test]
fn kin_run_waits_for_a_session_that_has_only_the_hooks() {
    let dir = Folder::new();
    let event = |name: &str, more: Value| {
        let mut event = json!({ "session_id": "p", "hook_event_name": name, "cwd": std::env::current_dir().unwrap() });
        event.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        format!("printf '%s' '{event}' | {KIN} hook --key k --data {}\n", dir.0.display())
    };
    let script = event("UserPromptSubmit", json!({ "prompt": "the goal" }))
        + &event("PreToolUse", call("t1", "./deploy prod"))
        + "echo; exec sleep 60";
    let mut person = Command::new("sh");
    person.arg("-c").arg(script).env("TMPDIR", &dir.0).env_remove("XDG_RUNTIME_DIR").stdout(Stdio::piped());
    let mut person = person.spawn().unwrap();
    let mut said = String::new();
    // The context at the first prompt, and the line after both hooks.
    BufReader::new(person.stdout.take().unwrap()).read_line(&mut said).unwrap();
    until("the hooks", || Session::start(&dir.0).call("jobs", json!({})).unwrap().contains("`k`"));
    std::thread::sleep(Duration::from_millis(300));
    let_the_lease_run_out(&dir.0);
    std::thread::scope(|scope| {
        let driver = scope.spawn(|| kin_run(&dir.0, r#"hook Stop '"last_assistant_message":"JOB DONE"'"#));
        std::thread::sleep(Duration::from_secs(3));
        assert!(!dir.0.join("prompt").exists(), "a session began while the other was at work");
        // It dies, and the system knows it.
        person.kill().unwrap();
        person.wait().unwrap();
        let out = driver.join().unwrap();
        assert!(out.status.success());
        has(String::from_utf8_lossy(&out.stderr), &["a session is at work"]);
    });
    has(fs::read_to_string(dir.0.join("prompt")).unwrap(), &["IN DOUBT", "./deploy prod"]);
}

/// The state of a process as `ps` shows it.
fn state(pid: u32) -> char {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    stat.rsplit_once(") ").unwrap().1.chars().next().unwrap()
}

#[test]
fn ctrl_z_does_not_lock_other_sessions_out_of_the_store() {
    let dir = Folder::new();
    let script = r#"
        send a; sent a; touch "$DIR/ready"; while [ ! -e "$DIR/end" ]; do sleep 0.05; done
        hook Stop '"last_assistant_message":"JOB DONE"'"#;
    let mut kin = kin_run_command(&dir.0, &[], script).args(["--", "g"]).stdout(Stdio::null()).spawn().unwrap();
    until("the session", || dir.0.join("ready").exists());
    signal(kin.id(), "-TSTP");
    until("the stop", || state(kin.id()) == 'T');
    let other = Hooks { dir: &dir.0, id: "other", options: &["--key", "other"] };
    let began = Instant::now();
    has(other.prompt("pay"), &["journalled"]);
    other.run("t1", "./pay 100", "paid");
    assert!(began.elapsed() < Duration::from_secs(2), "{:?}", began.elapsed());
    signal(kin.id(), "-CONT");
    fs::write(dir.0.join("end"), "").unwrap();
    assert!(kin.wait().unwrap().success());
}

/// Another process has the store open and is stopped, or a cluster has lost its majority. A job can wait for days.
#[test]
fn kin_run_goes_on_waiting_while_the_store_is_away() {
    let dir = Folder::new();
    let mut chat = Session::start(&dir.0);
    chat.open("k");
    chat.call("job_wait", json!({ "job": "1.1", "for": "approval" })).unwrap();
    let mut kin = kin_run_command(&dir.0, &[], r#"hook Stop '"last_assistant_message":"JOB DONE"'"#);
    let kin = kin.args(["--", "the goal"]).stdout(Stdio::null()).stderr(Stdio::piped()).spawn().unwrap();
    std::thread::sleep(Duration::from_secs(1));
    signal(chat.kin.id(), "-STOP");
    std::thread::sleep(Duration::from_secs(13));
    // It dies before the answer comes. Otherwise it would take the job up again, and hold it for a minute.
    chat.kill();
    let answer = Command::new(KIN).args(["signal", "--data"]).arg(&dir.0).args(["1", "approve:0", "yes"]).output();
    assert!(answer.unwrap().status.success());
    let out = kin.wait_with_output().unwrap();
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{said}");
    assert_eq!(said.matches("Trying again until it is back").count(), 1, "{said}");
}

#[test]
fn a_new_kin_in_the_place_of_the_old_one_does_not_end_kin_run() {
    let dir = Folder::new();
    let kin = dir.0.join("kin");
    fs::copy(KIN, &kin).unwrap();
    let script = r#"
        [ -e "$DIR/new" ] && { hook Stop '"last_assistant_message":"JOB DONE"'; exit; }
        cp "$DIR/kin" "$DIR/new"; mv "$DIR/new" "$DIR/kin"; touch "$DIR/new"; exit 1"#;
    // This writes the stand-in.
    drop(kin_run_command(&dir.0, &[], script));
    let mut run = Command::new(&kin);
    run.args(["run", "--key", "k", "--data"])
        .arg(&dir.0)
        .arg("--claude")
        .arg(dir.0.join("claude.sh"))
        .args(["--", "g"]);
    run.env("TMPDIR", &dir.0).env_remove("XDG_RUNTIME_DIR");
    assert!(run.output().unwrap().status.success());
    let given = ["settings", "args"].map(|name| fs::read_to_string(dir.0.join(name)).unwrap()).concat();
    assert!(!given.contains("(deleted)") && given.contains(kin.to_str().unwrap()), "{given}");
}

/// Neither do they start the hooks, so nothing can be missing from the journal.
#[test]
fn kin_run_lets_a_session_use_tools_that_are_not_journalled() {
    let dir = Folder::new();
    let script = r#"
        echo '{"type":"system","subtype":"init","apiKeySource":"none"}'
        used s Skill; came s ok; used w ScheduleWakeup; came w ok
        used a Bash 'send a'; send a; sent a; came a ok
        hook Stop '"last_assistant_message":"JOB DONE"'"#;
    let out = kin_run(&dir.0, script);
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{said}");
    assert!(said.contains("  Bash send a") && !said.contains("Skill"), "{said}");
}

#[test]
fn kin_run_does_not_give_the_result_of_other_work() {
    let dir = Folder::new();
    let (a, b) = (dir.0.join("a"), dir.0.join("b"));
    [&a, &b].iter().for_each(|folder| fs::create_dir(folder).unwrap());
    let done = r#"echo x >> "$DIR/calls"; hook Stop '"last_assistant_message":"Fixed A.\nJOB DONE"'"#;
    let run = |folder: &Path, goal: &str| {
        let out = kin_run_command(&dir.0, &[], done).args(["--", goal]).current_dir(folder).output().unwrap();
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };
    let first = run(&a, "Fix the tests");
    assert_eq!((first.0, first.1.as_str()), (Some(0), "Fixed A.\n"));
    assert_eq!(run(&a, "Fix the tests").1, "Fixed A.\n");
    for (folder, goal, why) in [
        (&b, "Fix the tests", ["belongs to the folder", "/a.", "another key"]),
        (&a, "Fix the lints", ["has another goal", "another key", "\nFix the tests"]),
    ] {
        let (code, out, said) = run(folder, goal);
        assert_eq!((code, out.as_str()), (Some(1), ""), "{said}");
        has(said, &why);
    }
    assert_eq!(fs::read_to_string(dir.0.join("calls")).unwrap(), "x\n");
    // The project has moved.
    fs::remove_dir(&a).unwrap();
    assert_eq!(run(&b, "Fix the tests").1, "Fixed A.\n");
}

#[test]
fn kin_run_says_at_once_that_a_person_is_needed() {
    let dir = Folder::new();
    let script = r#"
        if [ -e "$DIR/asked" ]; then hook Stop '"last_assistant_message":"JOB DONE"'; exit; fi
        wait() {
            echo '{"id":1,"method":"tools/call","params":{"name":"job_wait","arguments":{"for":"approval"}}}'
            sleep 1
        }
        used a Bash './move 1'; came a 'This command requires approval' true
        event assistant '{"type":"text","text":"May I run ./move 1?"}'
        used w mcp__kintsugi__job_wait; wait | "$KIN" mcp --data "$DIR" --session "$ID" > "$DIR/waits"; came w 'Waiting for a person.'
        touch "$DIR/asked"
        while [ ! -e "$DIR/end" ]; do sleep 0.1; done
        echo '{"type":"result","is_error":false,"result":"I wait."}'"#;
    let mut kin = kin_run_command(&dir.0, &[], script);
    let mut kin = kin.args(["--", "g"]).stderr(Stdio::piped()).spawn().unwrap();
    let mut said = String::new();
    let mut lines = BufReader::new(kin.stderr.take().unwrap()).lines().map(Result::unwrap);
    while !said.contains("To approve") {
        said += &(lines.next().expect(&said) + "\n");
    }
    // The session is still open.
    has(&said, &["did not work: This command requires approval", "claude: May I run ./move 1?", " 1 approve:0 yes"]);
    fs::write(dir.0.join("end"), "").unwrap();
    let command = said.split_once("To approve: kin ").unwrap().1.trim_end().to_owned();
    while !said.contains("claude: I wait.") {
        said += &(lines.next().expect(&said) + "\n");
    }
    assert!(Command::new("sh").arg("-c").arg(format!("{KIN} {command}")).status().unwrap().success());
    let rest: String = lines.map(|line| line + "\n").collect();
    assert!(kin.wait().unwrap().success(), "{rest}");
    assert_eq!((said + &rest).matches("To approve").count(), 1, "{rest}");
}

/// A job is not over because a permission is missing, and trying again would not help.
#[test]
fn kin_run_ends_when_only_a_person_can_help() {
    let dir = Folder::new();
    let blocked = r#"
        echo x >> "$DIR/calls"; hook Stop '"last_assistant_message":"JOB BLOCKED: ./move is not allowed"' > "$DIR/said"
        printf '%s\n' '{"type":"result","is_error":false,"result":"No.\nJOB BLOCKED: ./move is not allowed"}'"#;
    let out = kin_run(&dir.0, blocked);
    assert_eq!(out.status.code(), Some(1));
    has(
        String::from_utf8_lossy(&out.stderr),
        &["without you: ./move is not allowed", "--allowedTools", "The job stays open"],
    );
    assert_eq!(fs::read_to_string(dir.0.join("said")).unwrap(), "", "it is not asked whether it is done");
    assert_eq!(fs::read_to_string(dir.0.join("calls")).unwrap(), "x\n");
    assert!(kin_run(&dir.0, r#"hook Stop '"last_assistant_message":"JOB DONE"'"#).status.success());
}

#[test]
fn what_kin_run_leaves_behind_is_for_its_owner_alone() {
    let dir = Folder::new();
    let data = dir.0.join("new/data");
    let secret = dir.0.join("mine.json");
    fs::write(&secret, r#"{"env":{"DEPLOY_TOKEN":"s3cret"}}"#).unwrap();
    let done = r#"hook Stop '"last_assistant_message":"JOB DONE"'"#;
    let out = kin_run_at(&dir.0, &data, &[], done).args(["--", "g", "--settings"]).arg(&secret).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    for folder in [data.parent().unwrap(), &data, &data.join("store"), &data.join("sessions")] {
        assert_eq!(rights(folder), 0o700, "{}", folder.display());
    }
    // Everybody can read a command line.
    let given = |name: &str| fs::read_to_string(dir.0.join(name)).unwrap();
    assert!(!given("args").contains("s3cret"));
    has(given("settings"), &["s3cret", "PostToolBatch"]);
    assert_eq!(given("rights"), "600\n700\n");
    let left = || {
        let names = fs::read_dir(data.join("sessions")).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap());
        names.filter(|name| name.contains("settings")).count()
    };
    assert_eq!(left(), 0);

    // Nor when it is stopped. The session cannot do without the file, so it ends too.
    for (name, code) in [("INT", Some(130)), ("TERM", Some(143)), ("KILL", None)] {
        let _ = fs::remove_file(dir.0.join("ready"));
        let waits = r#"echo $$ > "$DIR/ready"; exec sleep 60"#;
        let mut kin = kin_run_at(&dir.0, &data, &["--key", name], waits);
        let mut kin = kin.args(["--", "g", "--settings"]).arg(&secret).stderr(Stdio::null()).spawn().unwrap();
        until("the session", || fs::read_to_string(dir.0.join("ready")).is_ok_and(|pid| pid.ends_with('\n')));
        assert_eq!(left(), 1);
        signal(kin.id(), &format!("-{name}"));
        assert_eq!(kin.wait().unwrap().code(), code, "{name}");
        let session: u32 = fs::read_to_string(dir.0.join("ready")).unwrap().trim().parse().unwrap();
        if name == "KILL" {
            // The next session of anybody cleans up, but only once this one has ended.
            let done = || {
                assert!(kin_run_at(&dir.0, &data, &["--key", "next"], done)
                    .args(["--", "g"])
                    .status()
                    .unwrap()
                    .success())
            };
            assert_eq!(left(), 1);
            signal(session, "-KILL");
            until("the end of the session", || !Path::new(&format!("/proc/{session}")).exists());
            done();
        }
        assert!(!Path::new(&format!("/proc/{session}")).exists(), "{name}");
        assert_eq!(left(), 0, "{name}");
    }
}

#[test]
fn kin_run_does_not_get_in_the_way_of_a_session_at_work() {
    let dir = Folder::new();
    let mut s = Session::start(&dir.0);
    s.open("k");
    std::thread::scope(|scope| {
        let driver = scope.spawn(|| kin_run(&dir.0, "exit 1"));
        std::thread::sleep(Duration::from_millis(1500));
        assert!(!driver.is_finished());
        s.call("job_close", json!({ "job": "1.1", "result": "by the other" })).unwrap();
        let out = driver.join().unwrap();
        has(String::from_utf8_lossy(&out.stderr), &["a session is at work"]);
        assert_eq!((out.status.code(), out.stdout.as_slice()), (Some(0), &b"by the other\n"[..]));
    });
}

#[test]
fn jobs_in_a_cluster_survive_the_loss_of_the_node_that_leads() {
    let dir = Folder::new();
    let kin = |args: &[&str]| {
        let out = Command::new(KIN).arg("--home").arg(&dir.0).args(args).output().unwrap();
        (out.status.success(), [out.stdout, out.stderr].map(|t| String::from_utf8_lossy(&t).into_owned()).concat())
    };
    let port = kintsugi_node::cluster::free_ports(7).unwrap().to_string();
    // The workers are there to show that they leave these jobs alone.
    let (up, said) = kin(&["up", "--nodes=3", "--workers=2", "--port", &port]);
    assert!(up, "{said}");
    let _down = Down(&dir.0);

    let hooks = Hooks { dir: &dir.0, id: "s1", options: &[] };
    hooks.prompt("over there");
    let mut tools = Session::at("--home", &dir.0, &[]);
    let job = tools.open("by hand").split(' ').nth(1).unwrap().to_owned();
    assert_eq!(tools.begin(&job, "a", "once"), "Go: step 0.");
    assert_eq!(hooks.before("t1", "send a"), Value::Null);

    let (_, status) = kin(&["status"]);
    let leader = status.lines().find(|line| line.contains(" leader ")).expect(&status).split(' ').next().unwrap();
    let pid = fs::read_to_string(dir.0.join(format!("node{leader}.pid"))).unwrap();
    assert!(Command::new("kill").args(["-9", pid.lines().next().unwrap()]).status().unwrap().success());

    hooks.after("t1", "send a", "sent");
    has(tools.end(&job, 0, "did a"), &["Recorded."]);
    hooks.run("t2", "send b", "sent");
    let next = Hooks { id: "s2", ..hooks };
    let recap = context(&next.send("SessionStart", json!({ "source": "startup" })));
    has(&recap, &["send a  # call t1: sent", "send b  # call t2: sent"]);
    has(denied(&hooks.before("t3", "send c"), true), &["taken over"]);

    let waiting = tools.call("job_wait", json!({ "job": job, "for": "approval" })).unwrap();
    let command = waiting.lines().find(|line| line.starts_with("kin signal --home ")).expect(&waiting);
    let approved = Command::new("sh").arg("-c").arg(command.replacen("kin", KIN, 1)).output().unwrap();
    assert!(approved.status.success(), "{command}: {approved:?}");
    has(tools.call("job_wait", json!({ "job": job, "for": "approval" })).unwrap(), &["answered: yes"]);
    assert_eq!(tools.call("job_close", json!({ "job": job, "result": "x" })).unwrap(), "Job closed.");
    has(tools.call("jobs", json!({})).unwrap(), &["`k`: ", "2 steps done"]);
}

/// The lease of a session that ended is over at once, but a cluster only notices at the next tick of its leader.
#[test]
fn kin_run_counts_its_restarts_in_a_cluster_too() {
    let dir = Folder::new();
    let kin = |args: &[&str]| Command::new(KIN).arg("--home").arg(&dir.0).args(args).output().unwrap();
    let port = kintsugi_node::cluster::free_ports(1).unwrap().to_string();
    let up = kin(&["up", "--nodes=1", "--workers=0", "--port", &port]);
    assert!(up.status.success(), "{up:?}");
    let _down = Down(&dir.0);

    // It ends at once. If nobody counted, it would be started for ever, so it puts an end to that.
    let (fake, calls) = (dir.0.join("claude.sh"), dir.0.join("claude.sh.calls"));
    let text = r#"#!/bin/sh
        case "$*" in *'auth status') echo '{"authMethod":"claude.ai","apiProvider":"firstParty"}'; exit;; esac
        echo x >> "$0.calls"; [ $(wc -l < "$0.calls") -lt 5 ] || kill $PPID
        exit 1"#;
    fs::write(&fake, text).unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    let out = kin(&["run", "--key", "k", "--max-restarts", "1", "--claude", fake.to_str().unwrap(), "--", "the goal"]);
    let said = String::from_utf8_lossy(&out.stderr);
    has(&said, &["Restart 1 of 1", "still open after 1 restart,"]);
    assert!(!said.contains("a session is at work"), "{said}");
    assert_eq!(fs::read_to_string(calls).unwrap().lines().count(), 2, "{said}");

    has(String::from_utf8_lossy(&kin(&["runs"]).stdout), &["Claude Code: the goal"]);
    let shown = String::from_utf8(kin(&["show", "k"]).stdout).unwrap();
    assert!(
        shown.contains("(k)") && shown.contains("\nClaude Code: the goal\n") && !shown.contains("tokens"),
        "{shown}"
    );
}

struct Down<'a>(&'a Path);

impl Drop for Down<'_> {
    fn drop(&mut self) {
        let _ = Command::new(KIN).arg("--home").arg(self.0).arg("down").output();
    }
}
