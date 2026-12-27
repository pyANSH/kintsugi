//! Looks for a history in which a rule breaks, then takes away what is not needed for it.
//!
//! Every seed is a universe of its own with an opponent of its own, see `nemesis`. [`Hunt`] looks at them one after the
//! other and in slices, for a page that has no time to spare. [`on_threads`] is for everybody else.
use crate::nemesis::Nemesis;
use crate::op::{Micros, Scenario};
use crate::shrink::Shrinker;
use crate::view::ViolationView;
use crate::World;
use kintsugi_core::mutants::Mutant;
use serde::Serialize;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// What to look for, and where. Without a mutant it is the correct build that has to survive.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Quarry {
    pub mutant: Option<Mutant>,
    pub from: u64,
    pub seeds: u64,
}

/// A world opened with this scenario breaks this rule at this time.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Find {
    pub scenario: Scenario,
    pub violation: ViolationView,
}

impl Find {
    pub(crate) fn new(world: &World, violation: ViolationView) -> Find {
        let mut scenario = world.history();
        scenario.ops.retain(|op| op.at <= violation.at);
        Find { scenario, violation }
    }
}

#[derive(Debug, PartialEq)]
pub enum Progress {
    Found(Find),
    /// No universe in the range came to harm.
    Nothing,
    /// Not done. This many universes were looked at.
    Going(u64),
}

/// Replays a page spends on making a find smaller, so that it is done within seconds.
const TRIALS_IN_SLICES: u32 = 300;
const TRIALS: u32 = 5_000;

pub struct Hunt {
    pub quarry: Quarry,
    tried: u64,
    stage: Stage,
}

enum Stage {
    Next,
    Search(Box<(World, Nemesis)>),
    Shrink(Box<Shrinker>),
}

impl Hunt {
    pub fn new(quarry: Quarry) -> Hunt {
        Hunt { quarry, tried: 0, stage: Stage::Next }
    }

    /// Plays `budget` microseconds of simulated time, or a little more.
    pub fn go_on(&mut self, budget: Micros) -> Progress {
        let mut spent = 0;
        while spent < budget {
            // A slice is never free, so that this ends.
            spent += 1_000;
            match &mut self.stage {
                Stage::Next if self.tried == self.quarry.seeds => return Progress::Nothing,
                Stage::Next => {
                    let seed = self.quarry.from.wrapping_add(self.tried);
                    self.stage = Stage::Search(Box::new(Nemesis::new(seed, self.quarry.mutant)));
                    self.tried += 1;
                }
                Stage::Search(game) => {
                    let (world, nemesis) = &mut **game;
                    let before = world.now();
                    let going = nemesis.strike(world);
                    spent += world.now() - before;
                    if let Some(violation) = world.violations().first() {
                        let find = Find::new(world, violation.clone());
                        self.stage = Stage::Shrink(Box::new(Shrinker::new(find, TRIALS_IN_SLICES)));
                    } else if !going {
                        self.stage = Stage::Next;
                    }
                }
                Stage::Shrink(shrinker) => match shrinker.go_on() {
                    Some(time) => spent += time,
                    None => {
                        let find = shrinker.best.clone();
                        self.stage = Stage::Next;
                        return Progress::Found(find);
                    }
                },
            }
        }
        Progress::Going(self.tried)
    }
}

/// What came of a hunt.
#[derive(Clone, Debug, Default)]
pub struct Report {
    /// Universes played to their end.
    pub seeds: u64,
    /// How much time passed in them, all together.
    pub simulated: Micros,
    pub took: Duration,
    /// The first of the seeds that came to harm.
    pub find: Option<Find>,
}

impl Report {
    /// Nothing was found, and something was looked at.
    pub fn is_clean(&self) -> bool {
        self.find.is_none() && self.seeds > 0
    }
}

/// Hunts on several threads until something is found, all seeds were looked at, or `limit` is over. Of several finds
/// the one with the lowest seed counts, so the answer does not depend on the number of threads. `news` is called about
/// once a second with the seeds looked at so far.
pub fn on_threads(quarry: Quarry, threads: usize, limit: Option<Duration>, news: impl Fn(u64)) -> Report {
    let begin = Instant::now();
    let late = || limit.is_some_and(|limit| begin.elapsed() >= limit);
    let (next, best) = (AtomicU64::new(0), AtomicU64::new(quarry.seeds));
    let (seeds, simulated) = (AtomicU64::new(0), AtomicU64::new(0));
    let find: Mutex<Option<Find>> = Mutex::new(None);
    let work = || loop {
        let nth = next.fetch_add(1, Relaxed);
        // Somebody may have found something in an earlier one meanwhile.
        let wanted = || nth < best.load(Relaxed) && !late();
        let Some((world, broken)) = play(quarry.from.wrapping_add(nth), quarry.mutant, wanted) else { break };
        simulated.fetch_add(world.now(), Relaxed);
        seeds.fetch_add(1, Relaxed);
        if let Some(violation) = broken {
            let mut find = find.lock().expect("no panics in here");
            if nth < best.fetch_min(nth, Relaxed) {
                *find = Some(Find::new(&world, violation));
            }
        }
    };
    std::thread::scope(|scope| {
        let hunters: Vec<_> = (0..threads).map(|_| scope.spawn(work)).collect();
        for tick in 1.. {
            if hunters.iter().all(|hunter| hunter.is_finished()) {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
            if tick % 50 == 0 {
                news(seeds.load(Relaxed));
            }
        }
    });
    let find = find.into_inner().expect("no panics in here");
    Report { seeds: seeds.into_inner(), simulated: simulated.into_inner(), took: begin.elapsed(), find }
}

/// One universe from beginning to end. `None` if it was not wanted any more.
fn play(seed: u64, mutant: Option<Mutant>, wanted: impl Fn() -> bool) -> Option<(World, Option<ViolationView>)> {
    let (mut world, mut nemesis) = Nemesis::new(seed, mutant);
    while wanted() {
        let going = nemesis.strike(&mut world);
        let broken = world.violations().first().cloned();
        if broken.is_some() || !going {
            return Some((world, broken));
        }
    }
    None
}

/// The same rule still breaks in what this returns, and all that is left seems to be needed. Takes seconds.
pub fn shrink(find: Find) -> Find {
    let mut shrinker = Shrinker::new(find, TRIALS);
    while shrinker.go_on().is_some() {}
    shrinker.best
}

/// Plays a scenario, and what follows from it until a rule breaks, all work is done, or nothing more can be expected.
pub fn replay(scenario: Scenario) -> World {
    let last = scenario.ops.iter().map(|op| op.at).max().unwrap_or(0);
    let mut world = World::new(scenario);
    let soon = last + world.patience() / 4;
    // What is still broken may stay so for ever. If it does not stop the work, the watch says when that takes too long.
    let end = |world: &World| {
        let watched = world.is_calm() || world.can_go_on() && world.left().is_some();
        last + if watched { world.bound() + world.patience() } else { 3 * world.patience() }
    };
    while world.violations().is_empty() && world.now() < end(&world) && !(world.now() > soon && world.is_settled()) {
        world.run_until(world.now() + 100_000);
    }
    world
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let hours = self.simulated as f64 / 3.6e9;
        writeln!(f, "{} universes, {hours:.1} simulated hours, {:.1} s", self.seeds, self.took.as_secs_f64())?;
        match &self.find {
            Some(find) => write!(f, "found: {find}"),
            None if self.seeds == 0 => write!(f, "no universe was played to its end, so this proves nothing"),
            None => write!(f, "no rule was broken"),
        }
    }
}

impl fmt::Display for Find {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Scenario { seed, nodes, workers, load, ops, .. } = &self.scenario;
        let ViolationView { at, rule, text } = &self.violation;
        write!(f, "seed {seed}, {} ops, {nodes} nodes, {workers} workers, {load} runs: ", ops.len())?;
        write!(f, "after {:.3} s {rule} is broken, {text}", *at as f64 / 1e6)
    }
}
