//! Takes away from a failure what it does not need, as long as the same rule still breaks: ops in ever smaller pieces
//! (delta debugging), then runs, workers and nodes, then time between the ops and whatever else makes an op special.
//! Then all of it again, until nothing more can go.
//!
//! Taking anything away also changes all the chances after it, so something may only seem to be needed because the dice
//! fall differently without it. Therefore all that is left at the end has to prove itself under other seeds too.
use crate::hunt::Find;
use crate::op::{Micros, Op, Pace, Scenario};
use crate::World;

/// How many other seeds have to agree that something is needed.
const SEEDS: u64 = 40;

pub struct Shrinker {
    pub best: Find,
    cut: Cut,
    /// Something was taken away since the first cut.
    shrunk: bool,
    /// The world of the scenario on trial, and when to give it up.
    trial: Option<(World, Micros)>,
    /// Replays left.
    trials: u32,
}

#[derive(Clone, Copy)]
enum Cut {
    /// Without `size` ops from `from` on.
    Ops {
        from: usize,
        size: usize,
    },
    Load {
        fewer: u32,
    },
    Workers,
    Nodes,
    /// Op `at` in a simpler form: the `way`-th of those there are.
    Simpler {
        at: usize,
        way: usize,
    },
    /// Without one more thing, the `nth` of those there are, and with another seed.
    Reseeded {
        nth: usize,
        seed: u64,
    },
    Done,
}

impl Shrinker {
    pub fn new(best: Find, trials: u32) -> Shrinker {
        let cut = Cut::first(&best.scenario);
        Shrinker { best, cut, shrunk: false, trial: None, trials }
    }

    /// Plays a little. Returns how long that was, or `None` when nothing more can go.
    pub fn go_on(&mut self) -> Option<Micros> {
        let Some((world, end)) = &mut self.trial else {
            self.trial = Some(self.next_trial()?);
            return Some(0);
        };
        let before = world.now();
        world.run_until((before + 100_000).min(*end));
        let time = world.now() - before;
        if let Some(violation) = world.violations().first().filter(|v| v.rule == self.best.violation.rule) {
            self.best = Find::new(world, violation.clone());
            self.trial = None;
            self.shrunk = true;
        } else if world.now() == *end || !world.violations().is_empty() {
            self.trial = None;
            self.cut = self.cut.after_failure();
        }
        Some(time)
    }

    fn next_trial(&mut self) -> Option<(World, Micros)> {
        self.trials = self.trials.checked_sub(1)?;
        let best = &self.best;
        let smaller = loop {
            match self.cut.apply(&best.scenario) {
                Ok(smaller) => break smaller,
                Err(Cut::Done) if self.shrunk => {
                    self.shrunk = false;
                    self.cut = Cut::first(&best.scenario);
                }
                Err(Cut::Done) => return None,
                Err(next) => self.cut = next,
            }
        };
        // Whatever still goes wrong does so soon enough to be worth it.
        let more = if smaller.timing == Pace::Lab { 5_000_000 } else { 500_000 };
        Some((World::new(smaller), best.violation.at + more))
    }
}

impl Cut {
    fn first(scenario: &Scenario) -> Cut {
        Cut::Ops { from: 0, size: scenario.ops.len().div_ceil(2) }
    }

    /// The scenario after this cut, or the cut to try instead because this one takes nothing away.
    fn apply(self, scenario: &Scenario) -> Result<Scenario, Cut> {
        let mut smaller = scenario.clone();
        let ops = &mut smaller.ops;
        match self {
            Cut::Ops { size: 0, .. } => return Err(Cut::Load { fewer: scenario.load }),
            Cut::Ops { from, size } if from >= ops.len() => {
                return Err(Cut::Ops { from: 0, size: if size == 1 { 0 } else { size.div_ceil(2) } });
            }
            Cut::Ops { from, size } => drop(ops.drain(from..ops.len().min(from + size))),
            Cut::Load { fewer } if fewer > 0 && smaller.load > 0 => {
                smaller.load = smaller.load.saturating_sub(fewer);
            }
            Cut::Workers if smaller.workers > 0 => smaller.workers -= 1,
            Cut::Nodes if smaller.nodes > 1 => smaller.nodes = fewer_nodes(scenario),
            Cut::Simpler { at, .. } if at >= ops.len() => return Err(Cut::Reseeded { nth: 0, seed: 1 }),
            Cut::Simpler { at, way } => match simpler(scenario, at).into_iter().nth(way) {
                Some(simpler) => smaller = simpler,
                None => return Err(Cut::Simpler { at: at + 1, way: 0 }),
            },
            Cut::Reseeded { nth, seed } => match without(scenario).into_iter().nth(nth) {
                Some(without) => smaller = Scenario { seed, ..without },
                None => return Err(Cut::Done),
            },
            Cut::Done => return Err(Cut::Done),
            _ => return Err(self.after_failure()),
        }
        Ok(smaller)
    }

    fn after_failure(self) -> Cut {
        match self {
            // Pieces overlap, so that a fault and its repair can go together.
            Cut::Ops { from, size } => Cut::Ops { from: from + size.div_ceil(2), size },
            Cut::Load { fewer: 0 | 1 } => Cut::Workers,
            Cut::Load { fewer } => Cut::Load { fewer: fewer / 2 },
            Cut::Workers => Cut::Nodes,
            Cut::Nodes => Cut::Simpler { at: 0, way: 0 },
            Cut::Simpler { at, way } => Cut::Simpler { at, way: way + 1 },
            Cut::Reseeded { nth, seed: SEEDS } => Cut::Reseeded { nth: nth + 1, seed: 1 },
            Cut::Reseeded { nth, seed } => Cut::Reseeded { nth, seed: seed + 1 },
            Cut::Done => Cut::Done,
        }
    }
}

/// Clusters have an odd size.
fn fewer_nodes(scenario: &Scenario) -> u8 {
    scenario.nodes.saturating_sub(2).max(1)
}

/// Every scenario that has one thing less.
fn without(scenario: &Scenario) -> Vec<Scenario> {
    let Scenario { nodes, workers, load, ops, .. } = scenario;
    let same = || scenario.clone();
    let mut all = vec![];
    all.extend((*nodes > 1).then(|| Scenario { nodes: fewer_nodes(scenario), ..same() }));
    all.extend((*workers > 0).then(|| Scenario { workers: workers - 1, ..same() }));
    all.extend((*load > 0).then(|| Scenario { load: load / 2, ..same() }));
    all.extend((*load > 1).then(|| Scenario { load: load - 1, ..same() }));
    all.extend((0..ops.len()).map(|at| {
        let mut without = same();
        without.ops.remove(at);
        without
    }));
    all
}

/// The same scenario with op `at` sooner, at a rounder time, or simpler in itself. Later ops keep their distance.
/// Every form is simpler than the one before by a measure that cannot fall for ever.
fn simpler(scenario: &Scenario, at: usize) -> Vec<Scenario> {
    let ops = &scenario.ops;
    let (now, before) = (ops[at].at, if at == 0 { 0 } else { ops[at - 1].at });
    let times = [before, now - (now - before) / 2, round(now, 100_000), round(now, 10_000), round(now, 1_000)];
    let moved = times.into_iter().filter(|time| (before..now).contains(time)).map(|time| {
        let mut scenario = scenario.clone();
        scenario.ops[at..].iter_mut().for_each(|op| op.at -= now - time);
        scenario
    });
    let changed = plainer(&ops[at].op).into_iter().filter(|op| *op != ops[at].op).map(|op| {
        let mut scenario = scenario.clone();
        scenario.ops[at].op = op;
        scenario
    });
    moved.chain(changed).collect()
}

fn plainer(op: &Op) -> Vec<Op> {
    // One digit is enough, the rest zeros.
    let short = |us: Micros| round(us, 10_u64.pow(us.checked_ilog10().unwrap_or(0)));
    match *op {
        Op::CrashNode { node, .. } => vec![Op::CrashNode { node, torn: false }],
        Op::NetFaults { drop_ppm, dup_ppm, slow_ppm } => vec![
            Op::NetFaults { drop_ppm: 0, dup_ppm, slow_ppm },
            Op::NetFaults { drop_ppm, dup_ppm: 0, slow_ppm },
            Op::NetFaults { drop_ppm, dup_ppm, slow_ppm: 0 },
            Op::NetFaults {
                drop_ppm: short(drop_ppm.into()) as u32,
                dup_ppm: short(dup_ppm.into()) as u32,
                slow_ppm: short(slow_ppm.into()) as u32,
            },
        ],
        Op::Delay { from, to, us } => vec![Op::Delay { from, to, us: short(us) }],
        Op::SlowDisk { node, fsync_us } => vec![Op::SlowDisk { node, fsync_us: short(fsync_us) }],
        Op::SkewClock { node, ms } => vec![Op::SkewClock { node, ms: short(ms.unsigned_abs()) as i64 * ms.signum() }],
        Op::PauseWorker { worker, us } => vec![Op::PauseWorker { worker, us: short(us) }],
        Op::ServiceDown { service, us } => vec![Op::ServiceDown { service, us: short(us) }],
        _ => vec![],
    }
}

/// Down to a multiple of `unit`.
fn round(value: u64, unit: u64) -> u64 {
    value - value % unit
}
