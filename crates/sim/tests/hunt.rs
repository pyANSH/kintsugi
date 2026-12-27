//! The hunter finds every planted bug, the correct build survives it, and what it found once stays in `scenarios/`.
//!
//! A scenario only shows what it shows as long as the same seed gives the same history. A change to the simulator that
//! moves the dice makes the file of a planted bug fail here. Then hunt for a new one:
//! `kin hunt --mutant BlindRetry --out crates/sim/scenarios/BlindRetry.json`.
use kintsugi_core::mutants::Mutant;
use kintsugi_sim::hunt::{on_threads, replay, shrink, Hunt, Progress, Quarry, Report};
use kintsugi_sim::op::{Op, Pace, Scenario, TimedOp};
use kintsugi_sim::World;
use std::fs;
use std::path::PathBuf;

/// What each of them breaks first in its scenario.
const PLANTED: [(Mutant, &str); 12] = [
    (Mutant::CommitOldTerm, "leader_completeness"),
    (Mutant::ForgetVote, "election_safety"),
    (Mutant::AckBeforeFsync, "durability"),
    (Mutant::TruncateAlways, "durability"),
    (Mutant::StaleReads, "read_linearizability"),
    (Mutant::NoFencing, "go_ahead"),
    (Mutant::NoDedup, "submit_once"),
    (Mutant::SnapshotDropsSessions, "state_machine_safety"),
    (Mutant::EffectBeforeIntent, "effect_once"),
    (Mutant::BlindRetry, "effect_once"),
    (Mutant::ProbeWithoutFence, "effect_once"),
    (Mutant::FreshKeyOnRetry, "effect_once"),
];

fn folder() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scenarios")
}

fn load(name: &str) -> Scenario {
    let path = folder().join(name).with_extension("json");
    let json = fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    serde_json::from_slice(&json).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn first_broken(world: &World) -> Option<&str> {
    world.violations().first().map(|v| v.rule.as_str())
}

fn hunt(mutant: Option<Mutant>, from: u64, seeds: u64, threads: usize) -> Report {
    on_threads(Quarry { mutant, from, seeds }, threads, None, |_| {})
}

#[test]
fn each_planted_bug_breaks_its_scenario_and_the_correct_build_does_not() {
    assert_eq!(PLANTED.map(|(mutant, _)| mutant), Mutant::ALL);
    for (mutant, rule) in PLANTED {
        let scenario = load(&format!("{mutant:?}"));
        assert_eq!(scenario.mutants, [mutant]);
        assert!(scenario.ops.len() <= 12, "{mutant:?} needs {} ops", scenario.ops.len());
        let correct = Scenario { mutants: vec![], ..scenario.clone() };
        assert_eq!(first_broken(&replay(scenario)), Some(rule), "{mutant:?}");
        assert_eq!(first_broken(&replay(correct)), None, "{mutant:?}");
    }
}

/// Everything else in the folder: histories that showed a real bug, see docs/BUGS-FOUND.md.
#[test]
fn bugs_that_were_fixed_do_not_come_back() {
    let mut seen = 0;
    for file in fs::read_dir(folder()).unwrap() {
        let name = file.unwrap().file_name().into_string().unwrap();
        let scenario = load(&name);
        if scenario.mutants.is_empty() {
            let world = replay(scenario);
            assert_eq!(world.violations(), [], "{name}");
            seen += 1;
        }
    }
    assert!(seen > 0);
}

#[test]
fn every_planted_bug_is_found_from_scratch() {
    for (mutant, _) in PLANTED {
        let find = hunt(Some(mutant), 1, 1_000, 4).find.unwrap_or_else(|| panic!("{mutant:?} got away"));
        assert_eq!(replay(find.scenario).violations()[0], find.violation, "{mutant:?}");
    }
}

#[test]
fn a_find_shrinks_to_what_it_needs() {
    let find = hunt(Some(Mutant::NoDedup), 1, 1_000, 4).find.unwrap();
    let small = shrink(find.clone());
    assert_eq!(small.violation.rule, find.violation.rule);
    assert!(find.scenario.ops.len() > 100 && small.scenario.ops.len() <= 2, "{find}\n{small}");
    assert!(small.scenario.load == 1 && small.scenario.workers == 0, "{small}");
    assert_eq!(replay(small.scenario).violations()[0], small.violation);
}

/// `SEEDS=100000 cargo test --release -p kintsugi-sim survives` for more.
#[test]
fn the_correct_build_survives() {
    let seeds: u64 = std::env::var("SEEDS").map_or(400, |n| n.parse().unwrap());
    let report = hunt(None, 1, seeds, 4);
    assert!(report.find.is_none(), "{report}");
    assert_eq!(report.seeds, seeds);
}

/// A replay does not stop in the middle of work that a dead minority does not keep from being done.
#[test]
fn a_replay_waits_for_work_that_can_be_done() {
    let crash = TimedOp { at: 1, op: Op::CrashNode { node: 0, torn: false } };
    let (timing, mutants, ops) = (Pace::Fast, vec![], vec![crash]);
    let long = Scenario { seed: 1, nodes: 3, workers: 1, load: 60, auto_approve: true, timing, mutants, ops };
    let world = replay(long);
    assert!(world.now() > 3 * world.patience(), "{} s are too short", world.now() / 1_000_000);
    assert_eq!((world.left(), world.violations()), (None, &[][..]));
}

#[test]
fn a_hunt_that_saw_nothing_proves_nothing() {
    let nothing = hunt(None, 1, 0, 1);
    assert!(nothing.find.is_none() && !nothing.is_clean());
    assert!(nothing.to_string().ends_with("no universe was played to its end, so this proves nothing"), "{nothing}");
    assert!(hunt(None, 1, 1, 1).is_clean());
}

#[test]
fn the_answer_depends_neither_on_threads_nor_on_slices() {
    let quarry = Quarry { mutant: Some(Mutant::BlindRetry), from: 1, seeds: 1_000 };
    let one = hunt(quarry.mutant, quarry.from, quarry.seeds, 1);
    let four = hunt(quarry.mutant, quarry.from, quarry.seeds, 4);
    assert_eq!(one.find, four.find);
    assert!(one.find.is_some());

    let in_slices = |budget| {
        let mut hunt = Hunt::new(quarry);
        loop {
            match hunt.go_on(budget) {
                Progress::Found(find) => return find,
                Progress::Going(_) => {}
                Progress::Nothing => panic!("nothing found"),
            }
        }
    };
    assert_eq!(in_slices(10_000), in_slices(u64::MAX));
}
