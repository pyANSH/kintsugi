//! `kin hunt` and `kin replay` as somebody at a terminal sees them. What the hunter can do is tested in `sim`.
use std::path::{Path, PathBuf};
use std::process::Command;

fn kin(args: &[&str]) -> (bool, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_kin")).args(args).output().unwrap();
    let text = [output.stdout, output.stderr].map(|bytes| String::from_utf8(bytes).unwrap());
    (output.status.success(), text.concat())
}

fn scenario(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../sim/scenarios").join(name)
}

#[test]
fn the_correct_build_survives() {
    let (good, text) = kin(&["hunt", "--seeds", "20", "--threads", "2"]);
    assert!(good && text.contains("20 universes") && text.contains("no rule was broken"), "{text}");
    let file = scenario("first-write-of-a-lone-leader-is-lost.json");
    let (good, text) = kin(&["replay", file.to_str().unwrap()]);
    assert!(good && text.contains("Bowl 1 broke") && text.ends_with("No rule was broken.\n"), "{text}");
}

#[test]
fn a_hunt_that_saw_nothing_is_no_success() {
    for limit in [["--seeds", "0"], ["--minutes", "0"]] {
        let (good, text) = kin(&["hunt", limit[0], limit[1], "--threads", "1"]);
        assert!(!good && text.contains("this proves nothing"), "{text}");
    }
}

/// The build of the whole workspace has the planted bugs, that of this package alone has not.
#[test]
fn a_planted_bug_is_caught_or_not_in_this_build() {
    let out = std::env::temp_dir().join(format!("kin-hunt-{}.json", std::process::id()));
    let out = out.to_str().unwrap();
    let (good, text) = kin(&["hunt", "--mutant", "NoDedup", "--out", out]);
    let (replayed, story) = kin(&["replay", scenario("NoDedup.json").to_str().unwrap()]);
    if text.contains("is not in this build") {
        assert!(!good && !replayed && story.contains("--features mutants"), "{story}");
        return;
    }
    assert!(good && text.contains("submit_once is broken"), "{text}");
    // The kin of somebody who reads this may be another one, without the planted bugs.
    let again = format!("see it: cargo run --release -p kintsugi-node --features mutants -- replay {out}\n");
    assert!(text.contains(&again), "{text}");
    assert!(!replayed && story.ends_with("A rule was broken.\n"), "{story}");
    let (replayed, story) = kin(&["replay", out]);
    assert!(!replayed && story.contains("submit_once"), "{story}");
    std::fs::remove_file(out).unwrap();
}

/// As in `kin hunt | head -1`. What it was started for is the file.
#[test]
fn a_hunt_goes_on_when_nobody_reads_what_it_says() {
    let out = std::env::temp_dir().join(format!("kin-hunt-unread-{}.json", std::process::id()));
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let mut hunt = Command::new(env!("CARGO_BIN_EXE_kin"));
    hunt.args(["hunt", "--mutant", "NoDedup", "--out"]).arg(&out).stdout(writer.try_clone().unwrap()).stderr(writer);
    let code = hunt.status().unwrap().code();
    if kin(&["replay", scenario("NoDedup.json").to_str().unwrap()]).1.contains("is not in this build") {
        assert_eq!(code, Some(1));
        return;
    }
    assert_eq!(code, Some(0));
    std::fs::remove_file(out).unwrap();
}

#[test]
fn mistakes_get_an_answer() {
    let (good, text) = kin(&["replay", "/nowhere.json"]);
    assert!(!good && text.contains("/nowhere.json: No such file"), "{text}");
    let (good, text) = kin(&["hunt", "--mutant", "NoSuchBug"]);
    assert!(!good && text.contains("one of CommitOldTerm, ForgetVote"), "{text}");
}
