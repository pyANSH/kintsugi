//! The lab: many universes behind one function that takes JSON and gives JSON. docs/DESIGN.md lists the calls.
//!
//! [`Lab::call`] is all there is to it, and works anywhere. `exports` hands it to the browser.
#![deny(unsafe_code)]

mod exports;
mod universes;

use kintsugi_core::mutants::Mutant;
use kintsugi_sim::hunt::{Hunt, Progress, Quarry};
use kintsugi_sim::op::{Micros, Op, Scenario};
use serde::{Deserialize, Serialize};
use universes::Universes;

/// The most time one `advance` makes. More would keep the caller waiting for too long.
const LONGEST: Micros = 3_600_000_000;

#[derive(Default)]
pub struct Lab {
    universes: Option<Universes>,
    hunt: Option<Hunt>,
}

#[derive(Deserialize)]
#[serde(tag = "call", rename_all = "snake_case")]
enum Call {
    Open {
        scenario: Scenario,
    },
    SetMutants {
        mutants: Vec<Mutant>,
    },
    Advance {
        us: Micros,
    },
    View,
    Act {
        op: Op,
    },
    Seek {
        at: Micros,
    },
    Fork,
    Show {
        universe: usize,
    },
    Tree,
    Export,
    /// Fingerprint of the shown history up to the cursor.
    Digest,
    /// With a `budget` of simulated microseconds the answer may be `{"going": universes seen so far}`. The same call
    /// again goes on from there.
    Hunt {
        mutant: Mutant,
        from: u64,
        seeds: u64,
        budget: Option<Micros>,
    },
}

impl Lab {
    /// Gives `{"ok": ..}` or `{"err": "text"}`.
    pub fn call(&mut self, call: &[u8]) -> String {
        let answer = serde_json::from_slice(call).map_err(|e| e.to_string()).and_then(|call| self.answer(call));
        match answer {
            Ok(json) => format!(r#"{{"ok":{json}}}"#),
            Err(why) => format!(r#"{{"err":{}}}"#, serde_json::Value::from(why)),
        }
    }

    fn answer(&mut self, call: Call) -> Result<String, String> {
        match call {
            Call::Open { scenario } => self.universes = Some(Universes::open(bounded(scenario)?)),
            Call::SetMutants { mutants } => self.universes = Some(self.shown()?.with_mutants(mutants)),
            Call::Advance { us } if us > LONGEST => return Err(format!("at most {LONGEST} us at once")),
            Call::Advance { us } => self.shown()?.advance(us),
            Call::View => return json(&self.shown()?.world().view()),
            Call::Act { op } => self.shown()?.act(op),
            Call::Seek { at } => self.shown()?.seek(at),
            Call::Fork => self.shown()?.fork(),
            Call::Show { universe } => self.shown()?.show(universe)?,
            Call::Tree => return json(&self.shown()?.tree()),
            Call::Export => return json(&self.shown()?.export()),
            Call::Digest => return json(&format!("{:016x}", self.shown()?.world().digest())),
            Call::Hunt { mutant, from, seeds, budget } => {
                return self.hunt(Quarry { mutant: Some(mutant), from, seeds }, budget);
            }
        }
        json(&())
    }

    fn shown(&mut self) -> Result<&mut Universes, String> {
        self.universes.as_mut().ok_or("open a scenario first".into())
    }

    fn hunt(&mut self, quarry: Quarry, budget: Option<Micros>) -> Result<String, String> {
        let mut hunt = self.hunt.take().filter(|hunt| hunt.quarry == quarry).unwrap_or_else(|| Hunt::new(quarry));
        loop {
            match hunt.go_on(budget.unwrap_or(1_000_000)) {
                Progress::Found(find) => return json(&find),
                Progress::Nothing => return json(&()),
                Progress::Going(_) if budget.is_none() => {}
                Progress::Going(seen) => {
                    self.hunt = Some(hunt);
                    return json(&serde_json::json!({ "going": seen }));
                }
            }
        }
    }
}

fn json(value: &impl Serialize) -> Result<String, String> {
    serde_json::to_string(value).map_err(|e| e.to_string())
}

/// Scenarios come in from strings that people paste. None may be so large that the page stands still.
fn bounded(scenario: Scenario) -> Result<Scenario, String> {
    let Scenario { nodes, workers, load, ops, .. } = &scenario;
    if !(1..=7).contains(nodes) || *workers > 32 || *load > 1_000 || ops.len() > 20_000 {
        return Err("too large: 1 to 7 nodes, at most 32 workers, 1000 runs and 20000 ops".into());
    }
    Ok(scenario)
}
