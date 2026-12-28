//! What an agent is: a function from its journal to its next action.
//!
//! An agent keeps no state of its own. After a crash another worker calls `next` with the same journal and
//! gets the same action. So finished steps are never repeated, and a model answer in the journal is never paid for
//! again.
use crate::engine::{Millis, StepKind, StepRecord};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Action {
    Step { name: String, kind: StepKind, input: String, max_attempts: u32 },
    Sleep { ms: Millis },
    AwaitSignal { name: String, timeout_ms: Option<Millis> },
    SpawnAll { children: Vec<(String, String, u64)> },
    Finish(Result<String, String>),
}

pub trait Agent {
    fn name(&self) -> &'static str;
    /// `journal` holds finished steps only (`StepState::Done`), in order. Must be deterministic.
    fn next(&self, input: &str, journal: &[StepRecord]) -> Action;
}
