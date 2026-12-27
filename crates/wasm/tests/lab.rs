//! The lab through its only door: JSON in, JSON out.
use kintsugi_wasm::Lab;
use serde_json::{json, Value};

const SECOND: u64 = 1_000_000;
/// From one look to the next in `play`.
const STRIDE: u64 = 1_734_568;

struct Page(Lab);

impl Page {
    fn open(scenario: Value) -> Page {
        let mut page = Page(Lab::default());
        page.ask(json!({ "call": "open", "scenario": scenario }));
        page
    }

    fn try_ask(&mut self, call: Value) -> Result<Value, String> {
        let reply: Value = serde_json::from_str(&self.0.call(call.to_string().as_bytes())).unwrap();
        match reply.get("err") {
            Some(why) => Err(why.as_str().unwrap().into()),
            None => Ok(reply["ok"].clone()),
        }
    }

    fn ask(&mut self, call: Value) -> Value {
        self.try_ask(call.clone()).unwrap_or_else(|why| panic!("{call}: {why}"))
    }

    fn advance(&mut self, us: u64) {
        self.ask(json!({ "call": "advance", "us": us }));
    }

    fn act(&mut self, op: Value) {
        self.ask(json!({ "call": "act", "op": op }));
    }

    fn seek(&mut self, at: u64) {
        self.ask(json!({ "call": "seek", "at": at }));
    }

    fn view(&mut self) -> Value {
        self.ask(json!({ "call": "view" }))
    }

    fn tree(&mut self) -> Value {
        self.ask(json!({ "call": "tree" }))
    }

    fn digest(&mut self) -> Value {
        self.ask(json!({ "call": "digest" }))
    }
}

fn scenario(seed: u64) -> Value {
    json!({
        "seed": seed, "nodes": 5, "workers": 3, "load": 24, "auto_approve": false, "timing": "lab",
        "mutants": [], "ops": [],
    })
}

/// A busy session. Returns what was seen on the way: time, digest and view.
fn play(page: &mut Page) -> Vec<(u64, Value, Value)> {
    let mut seen = vec![];
    for i in 0..60u64 {
        let node = i % 5;
        match i % 12 {
            3 => page.act(json!({ "op": "crash_node", "node": node, "torn": i % 2 == 0 })),
            6 => page.act(json!({ "op": "restart_node", "node": (i - 3) % 5 })),
            7 => page.act(json!({ "op": "partition", "groups": [[0, 1], [2, 3, 4]] })),
            9 => page.act(json!({ "op": "heal" })),
            10 => page.act(json!({ "op": "pause_worker", "worker": 1 + i % 3, "us": 8 * SECOND })),
            11 => page.act(json!({ "op": "submit", "agent": "refund", "input": "" })),
            _ => {}
        }
        page.advance(STRIDE / 2);
        let view = page.view();
        seen.push((view["now"].as_u64().unwrap(), page.digest(), view));
        page.advance(STRIDE / 2);
    }
    seen
}

#[test]
fn every_moment_can_be_seen_again() {
    let mut page = Page::open(scenario(3));
    let seen = play(&mut page);
    let order = (0..seen.len()).rev().step_by(7).chain((0..seen.len()).step_by(3));
    for (at, digest, view) in order.map(|i| &seen[i]) {
        page.seek(*at);
        assert_eq!((&page.digest(), &page.view()), (digest, view), "at {at}");
    }
    // Playing on from the past shows the same again, and at the end makes new history.
    let end = seen[seen.len() - 1].0 + STRIDE / 2;
    page.seek(seen[10].0);
    for (_, digest, _) in &seen[11..] {
        page.advance(STRIDE);
        assert_eq!(page.digest(), *digest);
    }
    page.advance(STRIDE / 2);
    assert_eq!(page.tree()[0]["end"], end);
    page.seek(end - 10);
    page.advance(SECOND);
    assert_eq!(page.tree()[0]["end"], end - 10 + SECOND);
    page.seek(u64::MAX);
    assert_eq!(page.view()["now"], end - 10 + SECOND);
}

#[test]
fn a_shared_history_is_the_same_elsewhere() {
    let mut page = Page::open(scenario(8));
    play(&mut page);
    let export = page.ask(json!({ "call": "export" }));
    let mut other = Page::open(export.clone());
    other.advance(page.view()["now"].as_u64().unwrap());
    assert_eq!(other.digest(), page.digest());
    assert_eq!(other.view(), page.view());
    assert_eq!(other.tree(), page.tree());
    assert_eq!(other.ask(json!({ "call": "export" })), export);
}

#[test]
fn touching_the_past_begins_a_second_history() {
    let mut page = Page::open(scenario(5));
    let seen = play(&mut page);
    let first = page.tree();
    page.seek(seen[20].0);
    page.act(json!({ "op": "crash_node", "node": 4, "torn": false }));
    page.advance(40 * SECOND);
    let tree = page.tree();
    assert_eq!(tree[0], first[0], "the first history is as it was");
    assert_eq!((&tree[1]["parent"], &tree[1]["forked_at"]), (&json!(0), &json!(seen[20].0)));
    assert_eq!(tree[1]["end"], seen[20].0 + 40 * SECOND);
    let ops = tree[1]["ops"].as_array().unwrap();
    assert_eq!(ops.last().unwrap()["node"], 4);
    assert_eq!(ops[..ops.len() - 1], first[0]["ops"].as_array().unwrap()[..ops.len() - 1]);

    // Both can be seen at every time, also where the second has only the first to begin from.
    let second = page.digest();
    page.seek(seen[7].0);
    assert_eq!(page.digest(), seen[7].1);
    page.seek(u64::MAX);
    assert_eq!(page.digest(), second);
    page.ask(json!({ "call": "show", "universe": 0 }));
    assert_eq!(page.view()["now"], tree[1]["end"], "the cursor keeps its time");
    page.seek(seen[50].0);
    assert_eq!(page.digest(), seen[50].1);

    // At the end of a history nothing has to be split, unless asked for.
    page.seek(u64::MAX);
    page.act(json!({ "op": "heal" }));
    assert_eq!(page.tree().as_array().unwrap().len(), 2);
    page.ask(json!({ "call": "fork" }));
    assert_eq!(page.tree()[2]["parent"], 0);
    assert_eq!(page.view()["now"], seen[59].0 + STRIDE / 2);
}

#[test]
fn several_ops_at_the_same_moment_stay_in_order() {
    let mut page = Page::open(scenario(6));
    page.advance(9 * SECOND);
    for node in [0, 1, 2] {
        page.act(json!({ "op": "crash_node", "node": node, "torn": false }));
        page.act(json!({ "op": "restart_node", "node": node }));
    }
    let now = page.digest();
    page.advance(20 * SECOND);
    let end = page.digest();
    page.seek(9 * SECOND);
    assert_eq!(page.digest(), now);
    page.advance(20 * SECOND);
    assert_eq!(page.digest(), end);
}

#[test]
fn planted_bugs_are_hunted_down() {
    for (mutant, rules) in [
        ("AckBeforeFsync", &["durability", "election_safety"][..]),
        ("NoFencing", &["go_ahead", "journal_immutable", "epoch_monotonic"]),
        ("BlindRetry", &["effect_once"]),
        ("ForgetVote", &["election_safety"]),
    ] {
        let mut page = Page(Lab::default());
        let hunt =
            |budget: Value| json!({ "call": "hunt", "mutant": mutant, "from": 1, "seeds": 400, "budget": budget });
        let whole = page.ask(hunt(Value::Null));
        assert!(rules.contains(&whole["violation"]["rule"].as_str().unwrap()), "{mutant}: {whole}");

        // Slices are short, and find the same.
        let mut slices = 0;
        let found = loop {
            let answer = page.ask(hunt(json!(200_000)));
            if answer.get("going").is_none() {
                break answer;
            }
            slices += 1;
        };
        assert!(slices > 3);
        assert_eq!(found, whole);

        // The lab sees what the hunter saw, to the microsecond.
        let at = whole["violation"]["at"].as_u64().unwrap();
        let mut page = Page::open(whole["scenario"].clone());
        page.advance(at - 1);
        assert_eq!(page.view()["violations"], json!([]));
        page.advance(1);
        assert_eq!(page.view()["violations"][0], whole["violation"]);
    }
    let mut page = Page(Lab::default());
    let none = page.ask(json!({ "call": "hunt", "mutant": "NoFencing", "from": 1, "seeds": 2 }));
    assert_eq!(none, Value::Null);
}

#[test]
fn mistakes_get_an_answer() {
    let mut page = Page(Lab::default());
    assert_eq!(page.try_ask(json!({ "call": "view" })).unwrap_err(), "open a scenario first");
    assert_eq!(page.0.call(b"\xff{"), r#"{"err":"expected value at line 1 column 1"}"#);
    for (key, value) in [("load", 4_000_000_000u32), ("workers", 200), ("nodes", 0)] {
        let mut huge = scenario(1);
        huge[key] = json!(value);
        page.try_ask(json!({ "call": "open", "scenario": huge })).unwrap_err();
    }
    page.ask(json!({ "call": "open", "scenario": scenario(1) }));
    for call in [
        json!({ "call": "dance" }),
        json!({ "call": "show", "universe": 7 }),
        json!({ "call": "advance", "us": u64::MAX }),
        json!({ "call": "advance", "us": -1 }),
        json!({ "call": "act", "op": { "op": "sing" } }),
    ] {
        page.try_ask(call.clone()).expect_err(&call.to_string());
    }
    page.advance(5 * SECOND);
    page.ask(json!({ "call": "set_mutants", "mutants": ["NoFencing"] }));
    assert_eq!(page.view()["now"], 0);
    assert_eq!(page.ask(json!({ "call": "export" }))["mutants"], json!(["NoFencing"]));
}
