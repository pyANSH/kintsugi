//! Histories that grow out of each other, and a cursor that moves in one of them.
//!
//! Each universe keeps its newest state, and copies from earlier on: the checkpoints. A look at the past takes the
//! nearest checkpoint before it, here or in the universe this one left, and plays the recorded ops again.
use kintsugi_core::mutants::Mutant;
use kintsugi_sim::op::{Micros, Op, Pace, Scenario, TimedOp};
use kintsugi_sim::World;
use serde::Serialize;

/// Checkpoints kept, all universes together. Those of long ago lie further apart, see [`Universes::thin_out`].
pub const CHECKPOINTS: usize = 64;

/// Kinds of events that the page marks on the line of time.
const MARKED: [&str; 6] = ["crash", "restart", "partition", "heal", "leader", "violation"];

pub struct Universes {
    /// What universe 0 was opened with.
    opened: Scenario,
    /// Checkpoints are taken at multiples of this.
    step: Micros,
    all: Vec<Universe>,
    shown: usize,
    /// The shown universe at the cursor, while that is before the end.
    past: Option<World>,
}

struct Universe {
    parent: Option<usize>,
    forked_at: Micros,
    /// The state at the end of what is recorded.
    tip: World,
    /// By time. Universe 0 always keeps the one at time 0, so every moment can be reached.
    checkpoints: Vec<World>,
    marks: Vec<Mark>,
    /// The newest event that was looked at for a mark.
    told: u64,
}

#[derive(Clone, Serialize)]
pub struct Mark {
    at: Micros,
    kind: String,
}

/// A universe as the page draws it.
#[derive(Serialize)]
pub struct Branch<'a> {
    id: usize,
    parent: Option<usize>,
    forked_at: Micros,
    end: Micros,
    violations: usize,
    ops: &'a [TimedOp],
    marks: &'a [Mark],
}

impl Universes {
    pub fn open(scenario: Scenario) -> Universes {
        let step = match scenario.timing {
            Pace::Lab => 1_000_000,
            Pace::Fast => 100_000,
        };
        let world = World::new(scenario.clone());
        let mut first = Universe::new(None, world.clone(), vec![]);
        first.checkpoints.push(world);
        Universes { opened: scenario, step, all: vec![first], shown: 0, past: None }
    }

    /// Starts over with other bugs planted and all else as it was opened.
    pub fn with_mutants(&self, mutants: Vec<Mutant>) -> Universes {
        Universes::open(Scenario { mutants, ..self.opened.clone() })
    }

    /// The shown universe at the cursor.
    pub fn world(&self) -> &World {
        self.past.as_ref().unwrap_or(&self.all[self.shown].tip)
    }

    /// The whole history of the shown universe, also what comes after the cursor.
    pub fn export(&self) -> Scenario {
        self.all[self.shown].tip.history()
    }

    pub fn advance(&mut self, us: Micros) {
        let to = self.world().now().saturating_add(us);
        let shown = &mut self.all[self.shown];
        if let Some(world) = self.past.as_mut().filter(|_| to < shown.tip.now()) {
            return world.run_until(to);
        }
        self.past = None;
        shown.grow(to, self.step);
        self.thin_out();
    }

    /// Does something at the cursor. The past cannot change: touched there, history splits.
    pub fn act(&mut self, op: Op) {
        if self.past.is_some() {
            self.fork();
        }
        let shown = &mut self.all[self.shown];
        shown.tip.act(op);
        shown.mark();
    }

    pub fn seek(&mut self, at: Micros) {
        let here = self.past.take();
        let tip = &self.all[self.shown].tip;
        if at >= tip.now() {
            return;
        }
        let checkpoint = self.checkpoint(at);
        // A finger that drags forward finds the cursor itself nearer.
        let mut world = match here {
            Some(past) if (checkpoint.now()..=at).contains(&past.now()) => past,
            _ => checkpoint.clone(),
        };
        world.retrace(tip);
        world.run_until(at);
        self.past = Some(world);
    }

    /// Copies the shown universe as it is at the cursor, and shows the copy. Nobody knows what comes next there.
    pub fn fork(&mut self) {
        let world = match self.past.take() {
            Some(mut world) => {
                world.forget_plans();
                world
            }
            None => self.all[self.shown].tip.clone(),
        };
        let mut marks = self.all[self.shown].marks.clone();
        marks.retain(|mark| mark.at <= world.now());
        self.all.push(Universe::new(Some(self.shown), world, marks));
        self.shown = self.all.len() - 1;
    }

    /// Goes to the same time in another universe, or to its end if it is not that old.
    pub fn show(&mut self, id: usize) -> Result<(), String> {
        if id >= self.all.len() {
            return Err(format!("there is no universe {id}"));
        }
        let at = self.world().now();
        self.past = None;
        self.shown = id;
        self.seek(at);
        Ok(())
    }

    pub fn tree(&self) -> Vec<Branch<'_>> {
        self.all.iter().enumerate().map(|(id, universe)| universe.branch(id)).collect()
    }

    /// The last one in the history of the shown universe that is not after `at`.
    fn checkpoint(&self, mut at: Micros) -> &World {
        let mut universe = &self.all[self.shown];
        loop {
            let found = universe.checkpoints.iter().rfind(|world| world.now() <= at);
            match (found, universe.parent) {
                (Some(world), _) => return world,
                (None, Some(parent)) => {
                    at = at.min(universe.forked_at);
                    universe = &self.all[parent];
                }
                (None, None) => unreachable!("universe 0 keeps its first checkpoint"),
            }
        }
    }

    /// Drops the checkpoints that are missed least: those that leave the smallest gap for their age. So what
    /// happened just now is always near, and the way to a moment long ago is some part of the time since.
    fn thin_out(&mut self) {
        while self.all.iter().map(|u| u.checkpoints.len()).sum::<usize>() > CHECKPOINTS {
            let gaps = self.all.iter().enumerate().flat_map(|(id, u)| {
                let keep = usize::from(u.parent.is_none());
                (keep..u.checkpoints.len()).map(move |i| (u.gap_without(i), id, i))
            });
            let Some((_, id, i)) = gaps.min_by(|a, b| a.0.total_cmp(&b.0)) else { return };
            self.all[id].checkpoints.remove(i);
        }
    }
}

impl Universe {
    fn new(parent: Option<usize>, tip: World, marks: Vec<Mark>) -> Universe {
        let told = tip.events().next_back().map_or(0, |event| event.id);
        Universe { parent, forked_at: tip.now(), tip, checkpoints: vec![], marks, told }
    }

    fn branch(&self, id: usize) -> Branch<'_> {
        Branch {
            id,
            parent: self.parent,
            forked_at: self.forked_at,
            end: self.tip.now(),
            violations: self.tip.violations().len(),
            ops: self.tip.ops(),
            marks: &self.marks,
        }
    }

    /// Makes new history up to `to`.
    fn grow(&mut self, to: Micros, step: Micros) {
        while self.tip.now() < to {
            let next = (self.tip.now() / step + 1) * step;
            self.tip.run_until(next.min(to));
            self.mark();
            if self.tip.now() == next {
                self.checkpoints.push(self.tip.clone());
            }
        }
    }

    /// Marks what is new. Workers have no place on the line of time.
    fn mark(&mut self) {
        let new: Vec<_> = self.tip.events().rev().take_while(|event| event.id > self.told).collect();
        let Some(newest) = new.first() else { return };
        self.told = newest.id;
        let marked = new.into_iter().rev().filter(|event| {
            MARKED.contains(&event.kind.as_str()) && !event.about.iter().any(|who| who.starts_with('w'))
        });
        self.marks.extend(marked.map(|event| Mark { at: event.at, kind: event.kind.clone() }));
    }

    /// How long the way between its neighbours would be without checkpoint `i`, for its age.
    fn gap_without(&self, i: usize) -> f64 {
        let time = |i: usize| self.checkpoints.get(i).map_or(self.tip.now(), World::now);
        let before = i.checked_sub(1).map_or(self.forked_at, time);
        (time(i + 1) - before) as f64 / (self.tip.now() - time(i) + 1) as f64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkpoints_thin_out_with_age() {
        let (seed, timing) = (1, Pace::Lab);
        let quiet =
            Scenario { seed, nodes: 3, workers: 0, load: 0, auto_approve: false, timing, mutants: vec![], ops: vec![] };
        let mut universes = Universes::open(quiet);
        let minute = 60_000_000;
        universes.advance(30 * minute);
        for back in [20 * minute, 10 * minute, 0] {
            universes.seek(universes.world().now() - back);
            universes.fork();
            universes.advance(10 * minute);
        }
        let kept = |id: usize| universes.all[id].checkpoints.iter().map(World::now).collect::<Vec<_>>();
        assert_eq!((0..4).map(|id| kept(id).len()).sum::<usize>(), CHECKPOINTS);
        assert_eq!(kept(0)[0], 0);

        let (first, end) = (kept(0), 30 * minute);
        for (i, at) in first.iter().enumerate() {
            let next = first.get(i + 1).unwrap_or(&end);
            assert!((next - at) * 2 <= end - at || next - at <= 2_000_000, "nothing between {at} and {next}");
        }
    }
}
