//! The same session in wasm and natively gives the same bytes, so a history found by one is a history of the other.
use kintsugi_wasm::Lab;
use serde_json::{json, Value};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

/// Runs in node: a call on each line of the input, a reply on each line of the output.
const HOST: &str = r#"
    import { readFileSync } from 'node:fs';
    const { caller } = await import(process.argv[1]);
    const { instance } = await WebAssembly.instantiate(readFileSync(process.argv[2]), {});
    const call = caller(instance.exports);
    process.stdout.write(readFileSync(0, 'utf8').trim().split('\n').map(call).join('\n'));
"#;

fn session(timing: &str) -> Vec<Value> {
    let (step, freeze) = if timing == "lab" { (1_734_567, 8_000_000) } else { (173_456, 1_200_000) };
    let scenario = json!({
        "seed": 11, "nodes": 5, "workers": 3, "load": 24, "auto_approve": true, "timing": timing,
        "mutants": ["NoFencing"], "ops": [],
    });
    let mut calls = vec![json!({ "call": "open", "scenario": scenario })];
    for i in 0..80u64 {
        let op = match i % 10 {
            2 => json!({ "op": "crash_node", "node": i % 5, "torn": i % 4 == 0 }),
            4 => json!({ "op": "restart_node", "node": (i - 2) % 5 }),
            5 => json!({ "op": "partition", "groups": [[0, 1], [2, 3, 4]] }),
            7 => json!({ "op": "heal" }),
            8 => json!({ "op": "pause_worker", "worker": 1 + i % 3, "us": freeze }),
            9 => json!({ "op": "submit", "agent": "research", "input": "" }),
            _ => json!({ "op": "net_faults", "drop_ppm": 20_000, "dup_ppm": 20_000, "slow_ppm": 20_000 }),
        };
        calls.push(json!({ "call": "act", "op": op }));
        calls.push(json!({ "call": "advance", "us": step }));
        calls.push(json!({ "call": "digest" }));
        if i % 25 == 24 {
            calls.push(json!({ "call": "seek", "at": step * i / 2 }));
            calls.push(json!({ "call": "view" }));
        }
    }
    calls.extend(["view", "tree", "export"].map(|call| json!({ "call": call })));
    calls
}

#[test]
#[ignore = "needs node and the wasm32-unknown-unknown target"]
fn wasm_and_native_agree() {
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
    let build = ["build", "-p", "kintsugi-wasm", "--profile", "wasm", "--target", "wasm32-unknown-unknown"];
    let built = Command::new(env!("CARGO")).args(build).current_dir(root).status().unwrap();
    assert!(built.success());

    let hunts = ["BlindRetry", "ForgetVote", "ProbeWithoutFence"];
    let hunts = hunts.map(|mutant| json!({ "call": "hunt", "mutant": mutant, "from": 1, "seeds": 400 }));
    let calls: Vec<String> =
        [session("lab"), session("fast"), hunts.to_vec()].concat().iter().map(Value::to_string).collect();
    // An absolute one replaces the root, as it does for `cargo`.
    let target = Path::new(root).join(std::env::var_os("CARGO_TARGET_DIR").unwrap_or("target".into()));
    let mut node = Command::new("node")
        .args(["--input-type=module", "-e", HOST])
        .arg(format!("{root}/web/src/transport.js"))
        .arg(target.join("wasm32-unknown-unknown/wasm/kintsugi_wasm.wasm"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    node.stdin.take().unwrap().write_all(calls.join("\n").as_bytes()).unwrap();
    let out = node.wait_with_output().unwrap();
    assert!(out.status.success());

    let mut lab = Lab::default();
    let mut replies = std::str::from_utf8(&out.stdout).unwrap().lines();
    for call in &calls {
        let reply = lab.call(call.as_bytes());
        assert!(reply.starts_with(r#"{"ok":"#), "{call}: {reply}");
        assert!(replies.next() == Some(&reply), "wasm gives another reply to {call}");
    }
    assert_eq!(replies.next(), None);
}
