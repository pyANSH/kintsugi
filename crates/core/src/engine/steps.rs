//! The journal of a run: intents, outcomes and waits.
use super::{Engine, Outcome};
use crate::engine::types::*;
use crate::mutants::Mutant;
use std::fmt::Write;

/// Identifies a step at the outside service, the same on every attempt.
fn step_key(run: RunId, seq: u32) -> String {
    format!("r{run}/s{seq}")
}

/// The signal by which a person settles this step when nobody else can. It names the attempt, so that an answer
/// about one attempt is never taken for an answer about the next.
pub fn resolve_signal(step: &StepRecord) -> String {
    format!("resolve:{}:{}", step.seq, step.attempts)
}

/// The step and the attempt, if given, that a `resolve:` signal is about. `None` for any other signal.
pub(super) fn parse_resolve(signal: &str) -> Option<(u32, Option<u32>)> {
    let about = signal.strip_prefix("resolve:")?;
    Some(match about.split_once(':') {
        Some((seq, attempt)) => (seq.parse().ok()?, Some(attempt.parse().ok()?)),
        None => (about.parse().ok()?, None),
    })
}

pub(super) fn settle(step: &mut StepRecord, result: Result<String, String>, now: Millis) {
    step.state = StepState::Done(result);
    step.ended_at = Some(now);
}

fn step_mut(run: &mut Run, seq: u32) -> Option<&mut StepRecord> {
    run.journal.get_mut(seq as usize)
}

/// May the agent take this step now? `Err` holds the journalled result or the contradiction.
fn check_journal(run: &Run, seq: u32, name: &str, kind: Option<StepKind>, input: &str) -> Result<(), Reply> {
    let why = match run.journal.get(seq as usize) {
        Some(step) if step.name != name || step.kind != kind || step.input != input => format!(
            "step {seq} is `{}` ({:?}) in the journal, but the agent asks for `{name}` ({kind:?}){}",
            step.name,
            step.kind,
            if step.name == name && step.kind == kind { " with another input" } else { "" },
        ),
        Some(StepRecord { state: StepState::Done(result), .. }) => {
            return Err(Reply::Recorded(result.clone()))
        }
        Some(_) => return Ok(()),
        None => match run.journal.last() {
            Some(open) if !matches!(open.state, StepState::Done(_)) => {
                format!("the agent asks for step {seq} while step {} `{}` is open", open.seq, open.name)
            }
            _ if seq as usize == run.journal.len() => return Ok(()),
            _ => format!("the agent asks for step {seq}, but the next one is {}", run.journal.len()),
        },
    };
    Err(Reply::Diverged(why))
}

impl Engine {
    /// The run, if `epoch` holds it and the journal lets it take this step.
    fn admit(
        &mut self,
        id: RunId,
        epoch: Epoch,
        seq: u32,
        name: &str,
        kind: Option<StepKind>,
        input: &str,
    ) -> Result<&mut Run, Reply> {
        match check_journal(self.leased(id, epoch)?, seq, name, kind, input) {
            Ok(()) => self.leased(id, epoch),
            Err(Reply::Diverged(why)) => Err(self.diverge(id, why)),
            Err(recorded) => Err(recorded),
        }
    }

    pub(super) fn step_begin(
        &mut self,
        id: RunId,
        epoch: Epoch,
        seq: u32,
        name: &str,
        kind: StepKind,
        input: &str,
    ) -> Outcome {
        let now = self.clock;
        let blind = self.mutants.has(Mutant::BlindRetry);
        let key = step_key(id, seq);
        let run = self.admit(id, epoch, seq, name, Some(kind), input)?;
        match run.journal.get(seq as usize).map(|s| &s.state) {
            Some(StepState::InDoubt { .. }) => return Err(Reply::InDoubt { key }),
            // Begun twice under one lease. Only a newer epoch can fence the first attempt.
            Some(StepState::Started { .. }) if kind == StepKind::AtMostOnce && !blind => {
                self.give_back(id);
                return Err(Reply::Parked);
            }
            _ => {}
        }
        if name.starts_with("model:") && run.tokens_used >= run.token_budget {
            self.table.pause(id);
            return Err(Reply::Parked);
        }
        let started = StepState::Started { epoch: run.epoch };
        let attempt = match step_mut(run, seq) {
            Some(step) => {
                step.state = started;
                step.attempts = step.attempts.saturating_add(1);
                step.attempts
            }
            None => {
                run.journal.push(new_step(seq, name, Some(kind), input, started, now));
                1
            }
        };
        Ok(Reply::Proceed { attempt, key })
    }

    pub(super) fn step_end(
        &mut self,
        id: RunId,
        epoch: Epoch,
        seq: u32,
        result: &Result<String, String>,
        tokens: u64,
        retry_ms: Option<Millis>,
    ) -> Outcome {
        let now = self.clock;
        let run = self.leased(id, epoch)?;
        // True only for the NoFencing mutant: a zombie writes over whatever is there.
        let zombie = run.epoch != epoch;
        let step = step_mut(run, seq).ok_or(Reply::NotFound)?;
        match &step.state {
            _ if zombie && step.kind.is_some() => {}
            StepState::Started { epoch: begun } if *begun == epoch => {}
            StepState::Done(recorded) => return Err(Reply::Recorded(recorded.clone())),
            StepState::InDoubt { .. } => return Err(Reply::InDoubt { key: step_key(id, seq) }),
            // Not begun under this lease, so there is nothing of this worker's to end.
            _ => return Err(Reply::NotFound),
        }
        step.tokens = step.tokens.saturating_add(tokens);
        let retry_at = match (result, retry_ms) {
            (Err(error), Some(ms)) => {
                let until = now.saturating_add(ms);
                step.state = StepState::Backoff { until, error: error.clone() };
                Some(until)
            }
            _ => {
                settle(step, result.clone(), now);
                None
            }
        };
        run.tokens_used = run.tokens_used.saturating_add(tokens);
        self.totals.tokens_used = self.totals.tokens_used.saturating_add(tokens);
        if retry_at.is_some() {
            self.table.wait(id, retry_at);
            return Ok(Reply::Parked);
        }
        Ok(Reply::Ok)
    }

    pub(super) fn step_resolve(
        &mut self,
        id: RunId,
        epoch: Epoch,
        seq: u32,
        happened: Option<&Result<String, String>>,
    ) -> Outcome {
        let now = self.clock;
        let run = self.leased(id, epoch)?;
        let step = step_mut(run, seq).ok_or(Reply::NotFound)?;
        match &step.state {
            StepState::InDoubt { .. } => {}
            StepState::Done(recorded) => return Err(Reply::Recorded(recorded.clone())),
            _ => return Err(Reply::NotFound),
        }
        let answer = resolve_signal(step);
        match happened {
            Some(result) => settle(step, result.clone(), now),
            // Due already: the holder of the lease may begin it again at once.
            None => {
                step.state = StepState::Backoff { until: now, error: "the attempt never happened".to_owned() }
            }
        }
        run.mailbox.remove(&answer);
        Ok(Reply::Ok)
    }

    pub(super) fn sleep(&mut self, id: RunId, epoch: Epoch, seq: u32, ms: Millis) -> Outcome {
        let until = self.clock.saturating_add(ms);
        let input = ms.to_string();
        self.admit(id, epoch, seq, "sleep", None, &input)?;
        self.wait(
            id,
            new_step(seq, "sleep", None, &input, StepState::Sleeping { until }, self.clock),
            Some(until),
        )
    }

    pub(super) fn await_signal(
        &mut self,
        id: RunId,
        epoch: Epoch,
        seq: u32,
        signal: &str,
        timeout_ms: Option<Millis>,
    ) -> Outcome {
        let now = self.clock;
        let run = self.leased(id, epoch)?;
        let doubt = run.journal.get(seq as usize).filter(|step| {
            // The epoch already says which attempt the worker means.
            let asked = parse_resolve(signal)
                .is_some_and(|(of, attempt)| of == seq && attempt.is_none_or(|a| a == step.attempts));
            asked && matches!(step.state, StepState::InDoubt { .. })
        });
        if let Some(step) = doubt {
            if let Some(answer) = run.mailbox.get(&resolve_signal(step)).and_then(|m| m.first()) {
                return Ok(Reply::Recorded(Ok(answer.clone())));
            }
            self.table.wait(id, None);
            return Ok(Reply::Parked);
        }

        let name = format!("signal:{signal}");
        let input = timeout_ms.map(|ms| ms.to_string()).unwrap_or_default();
        let run = self.admit(id, epoch, seq, &name, None, &input)?;
        if let Some(waiting) = run.mailbox.get_mut(signal) {
            let payload = waiting.remove(0);
            if waiting.is_empty() {
                run.mailbox.remove(signal);
            }
            let result = Ok(payload);
            let mut step = new_step(seq, &name, None, &input, StepState::Done(result.clone()), now);
            step.ended_at = Some(now);
            run.journal.push(step);
            return Ok(Reply::Recorded(result));
        }
        let until = timeout_ms.map(|ms| now.saturating_add(ms));
        let state = StepState::AwaitingSignal { name: signal.to_owned(), until };
        self.wait(id, new_step(seq, &name, None, &input, state, now), until)
    }

    /// The children and the wait for them are one log entry, so no child can finish before the wait exists.
    pub(super) fn spawn_all(
        &mut self,
        id: RunId,
        epoch: Epoch,
        seq: u32,
        children: &[(String, String, u64)],
    ) -> Outcome {
        let now = self.clock;
        let input = json_array(children, |out, (agent, input, budget)| {
            out.push('[');
            json_string(out, agent);
            out.push(',');
            json_string(out, input);
            let _ = write!(out, ",{budget}]");
        });
        self.admit(id, epoch, seq, "spawn", None, &input)?;
        let runs = children
            .iter()
            .enumerate()
            .map(|(i, (agent, input, budget))| {
                self.table.insert(Some(id), format!("{}/{i}", step_key(id, seq)), agent, input, *budget, now)
            })
            .collect();
        self.wait(id, new_step(seq, "spawn", None, &input, StepState::AwaitingChildren { runs }, now), None)?;
        if children.is_empty() {
            self.children_closed(id);
        }
        Ok(Reply::Parked)
    }

    /// Journals a wait and lets go of the worker.
    fn wait(&mut self, id: RunId, step: StepRecord, until: Option<Millis>) -> Outcome {
        let run = self.table.get_mut(id).ok_or(Reply::NotFound)?;
        run.journal.push(step);
        self.table.wait(id, until);
        Ok(Reply::Parked)
    }

    /// Every child of the current step is closed: journal their results and wake the parent.
    pub(super) fn children_closed(&mut self, parent: RunId) {
        let now = self.clock;
        let Some(StepState::AwaitingChildren { runs }) =
            self.table.get(parent).and_then(|p| p.journal.last()).map(|s| &s.state)
        else {
            return;
        };
        let results = json_array(runs, |out, child| {
            let (tag, text) = match self.table.get(*child).map(|c| &c.status) {
                Some(RunStatus::Done(Ok(text))) => ("ok", text.clone()),
                Some(RunStatus::Done(Err(text))) => ("err", text.clone()),
                Some(RunStatus::Cancelled(reason)) => ("err", format!("cancelled: {reason}")),
                _ => ("err", "lost".to_owned()),
            };
            let _ = write!(out, "{{\"{tag}\":");
            json_string(out, &text);
            out.push('}');
        });
        if let Some(step) = self.table.get_mut(parent).and_then(|p| p.journal.last_mut()) {
            settle(step, Ok(results), now);
        }
        self.table.wake(parent, now);
    }
}

fn new_step(
    seq: u32,
    name: &str,
    kind: Option<StepKind>,
    input: &str,
    state: StepState,
    now: Millis,
) -> StepRecord {
    StepRecord {
        seq,
        name: name.to_owned(),
        kind,
        input: input.to_owned(),
        attempts: 1,
        tokens: 0,
        started_at: now,
        ended_at: None,
        state,
    }
}

fn json_array<T>(items: &[T], mut item: impl FnMut(&mut String, &T)) -> String {
    let mut out = String::from("[");
    for (i, it) in items.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        item(&mut out, it);
    }
    out.push(']');
    out
}

fn json_string(out: &mut String, text: &str) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if c < ' ' => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}
