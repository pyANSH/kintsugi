//! Whole universes: the same seed gives the same history, faults do no harm, and mutants do.
use kintsugi_core::mutants::Mutant;
use kintsugi_core::rng::Rng;
use kintsugi_sim::op::{Op, Pace, Scenario, Service, TimedOp};
use kintsugi_sim::view::RunView;
use kintsugi_sim::World;

fn scenario(seed: u64, timing: Pace, load: u32) -> Scenario {
    Scenario { seed, nodes: 5, workers: 3, load, auto_approve: true, timing, mutants: vec![], ops: vec![] }
}

fn at(at: u64, op: Op) -> TimedOp {
    TimedOp { at, op }
}

/// Anything that can go wrong, at any time in the first seconds.
fn random(seed: u64) -> Scenario {
    let mut rng = Rng::new(seed ^ 0x5EED);
    let mut s = scenario(seed, Pace::Fast, 0);
    s.nodes = [3, 5, 5, 7][rng.range(0, 4) as usize];
    s.workers = rng.range(1, 5) as u8;
    s.load = rng.range(3, 16) as u32;
    let mut now = 0;
    for _ in 0..rng.range(5, 40) {
        now += rng.range(1_000, 250_000);
        let op = random_op(&mut rng, s.nodes, s.workers.into());
        s.ops.push(at(now, op));
    }
    s
}

/// Nodes lose power again and again and come back within moments, on a bad network.
fn storm(seed: u64) -> Scenario {
    let mut rng = Rng::new(seed ^ 0x57024);
    let mut s = scenario(seed, Pace::Fast, 12);
    s.nodes = [3, 5][rng.range(0, 2) as usize];
    let faults = Op::NetFaults { drop_ppm: 100_000, dup_ppm: 20_000, slow_ppm: 50_000 };
    s.ops.push(at(0, faults));
    let mut now = 100_000;
    for _ in 0..rng.range(20, 60) {
        now += rng.range(1_000, 200_000);
        let node = rng.range(0, s.nodes.into()) as u8;
        s.ops.push(at(now, Op::CrashNode { node, torn: rng.chance(500_000) }));
        s.ops.push(at(now + rng.range(1, 150_000), Op::RestartNode { node }));
    }
    s
}

fn random_op(rng: &mut Rng, nodes: u8, workers: u64) -> Op {
    let node = rng.range(0, nodes.into()) as u8;
    let worker = rng.range(1, workers + 1);
    match rng.range(0, 23) {
        0..=2 => Op::CrashNode { node, torn: rng.chance(500_000) },
        3..=6 => Op::RestartNode { node },
        7 => {
            let mut groups = vec![vec![], vec![]];
            (0..nodes).for_each(|n| groups[rng.range(0, 2) as usize].push(n));
            Op::Partition { groups }
        }
        8 => Op::CutLink { from: node, to: rng.range(0, nodes.into()) as u8 },
        9 => Op::Heal,
        10 => Op::NetFaults {
            drop_ppm: rng.range(0, 200_000) as u32,
            dup_ppm: rng.range(0, 200_000) as u32,
            slow_ppm: rng.range(0, 200_000) as u32,
        },
        11 => Op::NetFaults { drop_ppm: 0, dup_ppm: 0, slow_ppm: 0 },
        12 => Op::SlowDisk { node, fsync_us: rng.range(0, 60_000) },
        13 => Op::SkewClock { node, ms: rng.range(0, 40_000) as i64 - 20_000 },
        14 => Op::CrashWorker { worker },
        15..=16 => Op::RestartWorker { worker },
        17..=18 => Op::PauseWorker { worker, us: rng.range(10_000, 3_000_000) },
        19 => Op::Submit { agent: ["refund", "trip", "nobody"][rng.range(0, 3) as usize].into(), input: "".into() },
        20 => Op::Cancel { run: rng.range(1, 12) },
        21 => Op::Signal { run: rng.range(1, 12), name: "approve".into(), payload: "yes".into() },
        _ => {
            let service = [Service::Model, Service::Bank, Service::Mail][rng.range(0, 3) as usize];
            Op::ServiceDown { service, us: rng.range(10_000, 1_500_000) }
        }
    }
}

/// Even seeds get a mixture of everything, odd ones a storm.
fn trouble(seed: u64) -> Scenario {
    if seed.is_multiple_of(2) {
        random(seed)
    } else {
        storm(seed)
    }
}

fn play(s: Scenario) -> World {
    let mut world = World::new(s);
    world.settle();
    world
}

fn broken_rules(world: &World) -> Vec<&str> {
    world.violations().iter().map(|v| v.rule.as_str()).collect()
}

#[test]
fn a_calm_universe_finishes_its_work() {
    for timing in [Pace::Fast, Pace::Lab] {
        let world = play(scenario(1, timing, 6));
        let view = world.view();
        assert_eq!(view.violations, []);
        assert!(world.is_settled());
        assert!(view.totals.runs_done >= 6 && view.totals.runs_open == 0);
        assert_eq!((view.totals.crashes, view.totals.elections, view.totals.takeovers), (0, 1, 0));
        assert_eq!((view.totals.fenced, view.totals.tokens_respent), (0, 0));
    }
}

#[test]
fn the_same_scenario_is_the_same_history() {
    for seed in 0..20 {
        let timing = if seed % 5 == 0 { Pace::Lab } else { Pace::Fast };
        let s = Scenario { timing, ..trouble(seed) };
        let mut whole = World::new(s.clone());
        whole.run_until(3_000_000);
        whole.settle();

        // Looking often, or going on from a copy, changes nothing.
        let mut steps = World::new(s);
        for i in 0..=60 {
            steps.run_until(i * 50_000);
            steps.view();
            steps = steps.clone();
        }
        steps.settle();
        assert_eq!(steps.digest(), whole.digest(), "seed {seed}");
        assert_eq!(steps.view(), whole.view(), "seed {seed}");

        // What was done by hand replays from the record, also after a trip through JSON.
        let json = serde_json::to_string(&whole.history()).unwrap();
        let mut replay = World::new(serde_json::from_str(&json).unwrap());
        replay.run_until(whole.now());
        assert_eq!(replay.digest(), whole.digest(), "seed {seed}");
    }
    assert_eq!(play(random(1)).digest(), play(random(1)).digest());
    assert_ne!(play(random(1)).digest(), play(random(2)).digest());
}

#[test]
fn a_fork_goes_its_own_way() {
    let mut world = World::new(scenario(4, Pace::Lab, 3));
    world.run_until(9_000_000);
    let mut fork = world.clone();
    let leader = fork.leader().unwrap();
    fork.act(Op::CrashNode { node: leader, torn: true });
    fork.run_until(20_000_000);
    world.run_until(20_000_000);
    assert_eq!((world.view().totals.crashes, fork.view().totals.crashes), (0, 1));
    assert_eq!(fork.history().ops, [at(9_000_000, Op::CrashNode { node: leader, torn: true })]);
    assert_ne!(fork.leader(), Some(leader));
    assert_ne!(world.digest(), fork.digest());
}

/// `SEEDS=100000 cargo test --release -p kintsugi-sim faults` for a long hunt.
#[test]
fn faults_do_no_harm() {
    let seeds: u64 = std::env::var("SEEDS").map_or(400, |n| n.parse().unwrap());
    const THREADS: u64 = 4;
    let hunt = |part: u64| -> Vec<String> {
        let bad = (0..seeds).filter(|seed| seed % THREADS == part).filter_map(|seed| {
            let timing = if seed % 10 < 2 { Pace::Lab } else { Pace::Fast };
            let world = play(Scenario { timing, ..trouble(seed) });
            world.violations().first().map(|v| format!("seed {seed} at {}: {}: {}", v.at, v.rule, v.text))
        });
        bad.collect()
    };
    let bad: Vec<String> = std::thread::scope(|s| {
        let parts: Vec<_> = (0..THREADS).map(|part| s.spawn(move || hunt(part))).collect();
        parts.into_iter().flat_map(|part| part.join().unwrap()).collect()
    });
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// Shows that the checks bite. Mutants that need a rare accident (`CommitOldTerm`, `ForgetVote`) are left to
/// the hunter, which looks at far more universes.
#[test]
fn mutants_are_caught() {
    let cases = [
        (Mutant::AckBeforeFsync, "durability"),
        (Mutant::TruncateAlways, "durability"),
        (Mutant::StaleReads, "read_linearizability"),
        (Mutant::NoFencing, "journal_immutable"),
        (Mutant::NoDedup, "submit_once"),
        (Mutant::SnapshotDropsSessions, "state_machine_safety"),
        (Mutant::EffectBeforeIntent, "effect_once"),
        (Mutant::BlindRetry, "effect_once"),
        (Mutant::FreshKeyOnRetry, "effect_once"),
    ];
    for (mutant, rule) in cases {
        let caught = (0..400).any(|seed| {
            let world = play(Scenario { mutants: vec![mutant], ..trouble(seed) });
            broken_rules(&world).contains(&rule)
        });
        assert!(caught, "{mutant:?} never broke {rule}");
    }
}

/// A worker freezes just as it may send a mail. Its lease runs out, another worker takes over and sends the
/// mail, and then the first one wakes up and sends it too, if nobody stops it.
#[test]
fn a_zombie_sends_no_second_mail() {
    let play = |seed, mutants| {
        let mut world = World::new(Scenario { mutants, ..scenario(seed, Pace::Lab, 3) });
        while world.now() < 60_000_000 {
            world.run_until(world.now() + 50_000);
            let view = world.view();
            let sends = |r: &&RunView| r.steps.last().is_some_and(|s| s.kind == "at_most_once" && s.state == "started");
            let called = view.services[2].calls > 0 || view.messages.iter().any(|m| m.to == "mail");
            let sender = view.runs.iter().find(sends).and_then(|run| run.worker);
            if let Some(worker) = sender.filter(|_| !called) {
                world.act(Op::PauseWorker { worker, us: 15_000_000 });
                break;
            }
        }
        world.settle();
        world
    };
    let worlds: Vec<World> = (0..12).map(|seed| play(seed, vec![])).collect();
    assert!(worlds.iter().all(|w| w.violations().is_empty()));
    let turned_away: u64 = worlds.iter().map(|w| w.view().services[2].absorbed).sum();
    assert!(turned_away > 0, "no zombie ever reached the mail service, so this proves nothing");

    let broken = (0..12).any(|seed| broken_rules(&play(seed, vec![Mutant::ProbeWithoutFence])) == ["effect_once"]);
    assert!(broken, "asking without a fence did no harm");
}

/// Engine time is the highest that any leader ever stamped. The next leader has to go on from there at normal
/// speed, or every lease and every sleep would last for an hour more.
#[test]
fn a_leader_whose_clock_was_fast_does_not_stop_the_timers() {
    let mut world = World::new(scenario(2, Pace::Fast, 0));
    world.run_until(1_000_000);
    let node = world.leader().unwrap();
    let research = || Op::Submit { agent: "research".into(), input: String::new() };
    world.act(Op::SkewClock { node, ms: 3_600_000 });
    world.act(research());
    world.run_until(1_500_000);
    world.act(Op::CrashNode { node, torn: false });
    world.act(Op::SkewClock { node, ms: 0 });
    world.act(research());
    world.act(Op::CrashWorker { worker: 1 });
    world.settle();
    assert_eq!(broken_rules(&world), [""; 0]);
    assert_eq!(world.view().totals.runs_open, 0);
    assert!(world.now() < 15_000_000, "it took until {}", world.now());
}

#[test]
fn a_majority_is_needed_and_enough() {
    let mut world = World::new(scenario(7, Pace::Lab, 0));
    world.run_until(4_000_000);
    for node in 0..3 {
        world.act(Op::CrashNode { node, torn: true });
    }
    world.act(Op::Submit { agent: "refund".into(), input: String::new() });
    world.run_until(20_000_000);
    let view = world.view();
    assert_eq!(view.runs.len(), 0);
    assert_eq!(view.headline.title, "Bowls 1, 2 and 3 are broken. That is too many.");
    world.act(Op::RestartNode { node: 1 });
    world.run_until(32_000_000);
    let view = world.view();
    assert_eq!(view.runs.len(), 1);
    assert_eq!(view.headline.title, "Bowls 1 and 3 are in pieces.");
    assert_eq!(view.nodes[1].crashes, 1);
    assert!(!view.nodes[0].up && view.nodes[1].up);
}

/// A person has two minutes. The row counts them down, and nobody claims that waiting is free.
#[test]
fn a_deadline_is_told() {
    let mut world = World::new(Scenario { auto_approve: false, ..scenario(2, Pace::Lab, 0) });
    let asks = 'asks: loop {
        world.act(Op::Submit { agent: "refund".into(), input: String::new() });
        for _ in 0..100 {
            world.run_until(world.now() + 100_000);
            if let Some(run) = world.view().runs.into_iter().find(|r| r.needs_approval) {
                break 'asks run;
            }
        }
    };
    assert_eq!(asks.note.as_deref(), Some("Decide within 120 s."));
    world.run_until(world.now() + 60_000_000);
    let view = world.view();
    let same = view.runs.iter().find(|r| r.id == asks.id).unwrap();
    assert_eq!(same.note.as_deref(), Some("Decide within 60 s."));
    assert_eq!(view.headline.title, "Somebody has to say yes.");
    assert!(view.headline.detail.contains("not wait for ever"), "{}", view.headline.detail);
    world.run_until(world.now() + 64_000_000);
    assert_eq!(world.view().runs.iter().find(|r| r.id == asks.id).unwrap().status, "failed");
}

/// A snapshot takes the place of old entries, but they are still in the record, and so are their strokes on the page.
#[test]
fn a_folded_entry_keeps_its_term() {
    for crash in [false, true] {
        let mut world = World::new(scenario(1, Pace::Lab, 24));
        let (mut folds, mut first) = (0, 1);
        while world.now() < 100_000_000 {
            world.run_until(world.now() + 100_000);
            if crash && world.now() == 20_000_000 {
                world.act(Op::CrashNode { node: world.leader().unwrap(), torn: false });
            }
            if crash && world.now() == 60_000_000 {
                (0..5).for_each(|node| world.act(Op::RestartNode { node }));
            }
            let view = world.view();
            for n in view.nodes.iter().filter(|n| n.up) {
                assert_eq!(n.tail_terms.len(), n.last_index.min(24) as usize, "bowl {} at {}", n.id + 1, view.now);
                assert!(n.tail_terms.is_sorted());
            }
            if view.nodes.iter().all(|n| n.first_index > first) {
                (first, folds) = (view.nodes[0].first_index, folds + 1);
            }
        }
        assert!(folds >= 2, "folded {folds} times");
    }
}

/// A worker can come too late because it slept, or because nobody could hear it. Only the first one wakes up.
#[test]
fn a_late_worker_wakes_up_only_if_it_slept() {
    let late = |seed, sleeps: bool| {
        let mut world = World::new(scenario(seed, Pace::Lab, 8));
        world.run_until(6_000_000);
        if sleeps {
            let worker = world.view().workers.iter().find(|w| w.state == "busy").map_or(1, |w| w.id);
            world.act(Op::PauseWorker { worker, us: 14_000_000 });
        } else {
            (0..3).for_each(|node| world.act(Op::CrashNode { node, torn: false }));
        }
        world.run_until(26_000_000);
        (0..3).for_each(|node| world.act(Op::RestartNode { node }));
        world.run_until(46_000_000);
        world.view().events.into_iter().filter(|e| e.kind == "fenced").map(|e| e.text).collect::<Vec<_>>()
    };
    for (sleeps, what) in [(true, " wakes up too late"), (false, " comes too late")] {
        let told: Vec<String> = (1..=30).flat_map(|seed| late(seed, sleeps)).collect();
        assert!(!told.is_empty() && told.iter().all(|t| t.contains(what)), "{told:#?}");
    }
}

/// The page lists the reader of a run under its parent, so the news names the parent.
#[test]
fn a_reader_is_named_after_its_run() {
    let mut world = World::new(scenario(3, Pace::Lab, 0));
    world.act(Op::Submit { agent: "research".into(), input: String::new() });
    let worker = loop {
        world.run_until(world.now() + 50_000);
        if let Some(run) = world.view().runs.iter().find(|r| r.parent.is_some() && r.worker.is_some()) {
            break run.worker.unwrap();
        }
    };
    world.act(Op::CrashWorker { worker });
    let end = world.now() + 30_000_000;
    while !world.view().headline.title.contains("goes on") {
        assert!(world.now() < end);
        world.run_until(world.now() + 50_000);
    }
    assert_eq!(world.view().headline.title, "A reader of run 1 goes on.");
}

#[test]
fn a_handover_is_told_in_plain_words() {
    let mut world = World::new(scenario(3, Pace::Lab, 1));
    let holder = loop {
        world.run_until(world.now() + 100_000);
        let view = world.view();
        if let Some(run) = view.runs.iter().find(|r| r.steps.iter().any(|s| s.state == "done")) {
            assert!(run.planned >= run.steps.len() as u32);
            break run.worker.unwrap();
        }
    };
    world.act(Op::CrashWorker { worker: holder });
    world.run_until(world.now() + 200_000);
    let view = world.view();
    assert_eq!(view.headline.title, format!("Worker {holder} vanished."));
    assert_eq!(view.workers[holder as usize - 1].state, "down");
    world.run_until(world.now() + 8_000_000);
    let view = world.view();
    let note = view.runs[0].note.as_deref().unwrap();
    assert!(note.starts_with(&format!("Worker {holder} vanished. Worker ")), "{note}");
    assert!(note.contains(" carries on from step "), "{note}");
    assert_eq!(view.headline.title, "Run 1 goes on.");
    assert!(view.events.iter().any(|e| e.kind == "takeover"));
    assert!(view.totals.takeovers == 1);
}

#[test]
fn senseless_ops_are_ignored() {
    let mut world = World::new(Scenario { nodes: 0, workers: 0, ..scenario(1, Pace::Fast, 1) });
    let (node, worker) = (9, 9);
    for op in [
        Op::CrashNode { node, torn: true },
        Op::RestartNode { node: 0 },
        Op::Partition { groups: vec![vec![7, 9], vec![]] },
        Op::CutLink { from: 0, to: 0 },
        Op::CutLink { from: 3, to: 0 },
        Op::SlowDisk { node: 0, fsync_us: 1_000 },
        Op::SkewClock { node: 0, ms: i64::MIN },
        Op::SkewClock { node: 0, ms: i64::MAX },
        Op::CrashWorker { worker },
        Op::PauseWorker { worker: 0, us: u64::MAX },
        Op::ServiceDown { service: Service::Bank, us: 0 },
        Op::Submit { agent: "nobody".into(), input: "{".into() },
        Op::Signal { run: 99, name: String::new(), payload: String::new() },
        Op::Cancel { run: 99 },
    ] {
        world.act(op);
        world.run_until(world.now() + 300_000);
    }
    world.settle();
    let view = world.view();
    assert_eq!(view.violations, []);
    assert_eq!((view.nodes.len(), view.runs.len()), (1, 2));
}
