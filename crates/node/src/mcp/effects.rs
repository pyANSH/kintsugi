//! What the hooks journal: every action of a session that has an effect, without a word from the model.
//!
//! A step here is one tool call. It begins right before the tool runs and ends right after, so what a dead session
//! leaves open is exactly what was in flight. Nobody but the outside world knows what became of that, and the model
//! is not asked to settle it in the journal either: the next session records it as [`UNKNOWN`], is told, and looks.
//!
//! A job does one step at a time, but subagents act side by side. An action that begins while another is under way
//! goes to a lane, a run of its own that belongs to the job. Lanes are not leased for a minute at a time like the job.
//! They follow it: whoever takes the job takes its lanes too, and that alone fences the old session off from them.
//!
//! In a session of a person two kinds of notes stand between the actions: what the person asked for after the job had
//! begun, and that the model called the job done. The second does not close the job yet, because the person may go on in
//! the same session. It is closed as soon as anybody else looks at it, see [`Journal::look`].
use super::journal::{
    again, clip, down, either, open_step, refused, unexpected, wait_over, Handle, Journal, No, Taken,
};
use crate::crc::crc32c;
use crate::shell::{self, Part};
use kintsugi_core::engine::{Command, Millis, Reply, Run, RunId, RunStatus, StepKind, StepRecord, StepState};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::PathBuf;
use std::time::Duration;
use tokio::time::sleep;

/// The agent of a lane; `input` is the number of the job.
pub const LANE: &str = "claude-code-lane";
/// A lane is held for as long as its job is, and taken with it.
const LANE_LEASE: Millis = 365 * 86_400_000;

/// The outcome of an action whose session died under it.
pub const UNKNOWN: &str = "the session died while this ran, so nobody recorded whether it happened";
/// The outcome of an action that was not allowed to begin.
const HELD: &str = "held back once, to ask whether it should run again";
/// The outcome of a command that Claude Code let go on in the background, on request or because it took too long.
pub const BACKGROUND: &str = "it went on in the background, and nobody recorded how it ended";

/// The names of the notes. They are events of Claude Code, so no tool has them.
const ASKED: &str = "UserPromptSubmit";
const SAID_DONE: &str = "Stop";

/// What a recap says of actions in doubt, and of each at least and at most.
const DOUBTS: usize = 2_500;
const DOUBT: (usize, usize) = (150, 500);

const MAX_WHAT: usize = 1000;
const MAX_WHY: usize = 200;
/// What the journal keeps of a request, and what a recap says of all of them.
const MAX_ASKED: usize = 2000;

/// One tool call, as the input of its step.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Effect {
    /// The session, by the handle under which it took the job.
    by: String,
    /// The number Claude Code gave to the call.
    id: String,
    /// The command, the file or the arguments; cut if it is long.
    what: String,
    /// What the model said that it is for. Often this names the part of the goal that the command alone does not.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    why: String,
    /// Of the whole input. Two calls are the same if this, `what` and the tool are.
    crc: u32,
}

/// A tool call that is about to happen.
#[derive(Clone, Debug)]
pub struct Call {
    pub tool: String,
    pub id: String,
    pub what: String,
    why: String,
    crc: u32,
    /// What a shell command is made of. Those that change nothing are left out.
    parts: Vec<Part>,
}

impl Call {
    /// `repeatable`: commands that the person called harmless.
    pub fn new(tool: &str, id: &str, input: &Value, repeatable: &[String]) -> Call {
        let text = |name: &str| input[name].as_str().map(str::to_owned);
        let command = text("command").filter(|_| tool == "Bash").unwrap_or_default();
        let what = match tool {
            "Bash" | "PowerShell" => text("command"),
            "Write" | "Edit" => text("file_path"),
            "NotebookEdit" => text("notebook_path"),
            _ => None,
        };
        let mut identity = input.clone();
        let is_shell = matches!(tool, "Bash" | "PowerShell");
        if let Some(fields) = identity.as_object_mut().filter(|_| is_shell) {
            // How a command is run or described does not make it another one.
            for name in ["description", "timeout", "run_in_background", "dangerouslyDisableSandbox"] {
                fields.remove(name);
            }
        }
        Call {
            tool: tool.to_owned(),
            id: id.to_owned(),
            what: clip(what.as_deref().unwrap_or(&identity.to_string()), MAX_WHAT),
            why: clip(input["description"].as_str().filter(|_| is_shell).unwrap_or_default(), MAX_WHY),
            crc: crc32c(0, identity.to_string().as_bytes()),
            parts: shell::parts(&command, repeatable).into_iter().filter(Part::has_effect).collect(),
        }
    }

    fn is(&self, step: &StepRecord, effect: &Effect) -> bool {
        step.name == self.tool && effect.crc == self.crc && effect.what == self.what
    }
}

impl Effect {
    fn of(step: &StepRecord) -> Option<Effect> {
        serde_json::from_str(&step.input).ok()
    }

    /// The same without the notes.
    fn action(step: &StepRecord) -> Option<Effect> {
        Effect::of(step).filter(|_| !is_note(step))
    }
}

fn is_note(step: &StepRecord) -> bool {
    [ASKED, SAID_DONE].contains(&step.name.as_str()) && Effect::of(step).is_some()
}

/// Whether this step only says what the person asked for.
pub(super) fn is_asked(step: &StepRecord) -> bool {
    step.name == ASKED && is_note(step)
}

/// Whether the hooks journal this step, and not the model.
pub(super) fn is_effect(step: &StepRecord) -> bool {
    Effect::of(step).is_some()
}

/// How many steps of the job itself have succeeded.
pub fn steps_done(run: &Run) -> usize {
    run.journal.iter().filter(|s| matches!(s.state, StepState::Done(Ok(_))) && !is_note(s)).count()
}

/// How the job ended, if the session that has it said so and did nothing since. A note goes to the job itself, and so does
/// the next thing after it.
pub(super) fn said_done(run: &Run) -> Option<Result<String, String>> {
    let last = run.journal.last().filter(|s| run.ended_at.is_none() && s.name == SAID_DONE && is_note(s))?;
    match &last.state {
        StepState::Done(result) if !is_unknown(result) => Some(result.clone()),
        _ => None,
    }
}

/// Whether the job ended as [`Journal::look`] ends it, after this session had called it done.
pub(super) fn closed_on_word_of(run: &Run, job: Handle) -> bool {
    let last = run.journal.last().filter(|s| run.ended_at.is_some() && s.name == SAID_DONE);
    last.and_then(Effect::of).is_some_and(|note| note.by == job.to_string())
}

/// Whether nobody knows if it happened.
fn is_unknown(result: &Result<String, String>) -> bool {
    result.as_ref().is_err_and(|why| [UNKNOWN, BACKGROUND].contains(&why.as_str()))
}

impl Journal {
    /// Takes the job for a session whose actions the hooks will journal. Returns what the session has to know, unless
    /// the job is new. [`No::Closed`] if there is nothing left to do. Without `by_force` it is [`No::Busy`] if
    /// another session has the job.
    pub async fn adopt(
        &mut self,
        key: &str,
        goal: Option<String>,
        by_force: bool,
    ) -> Result<(Handle, Run, Option<String>), No> {
        // Before the session that has it is fenced off.
        if let Some(run) = self.store.run_by_key(key).await.map_err(down)? {
            if let Some(folder) = self.elsewhere(&run) {
                return Err(No::Elsewhere(format!("the job `{key}` belongs to the folder {}", folder.display())));
            }
        }
        match self.take(key, goal, Vec::new(), by_force).await? {
            Taken::Closed(text) => Err(No::Closed(text)),
            Taken::Open { job, run, existed: false, .. } => Ok((job, *run, None)),
            Taken::Open { job, run, .. } => {
                let (run, lanes) = self.settle(*run, true).await?;
                let recap = self.recap(job, &run, &lanes);
                Ok((job, run, Some(recap)))
            }
        }
    }

    /// The same for a session that has the job and forgot.
    pub async fn remind(&mut self, job: Handle) -> Result<(Run, String), No> {
        let lanes = self.lanes(job.run).await?;
        let run = self.hold(job).await?;
        let recap = self.recap(job, &run, &lanes);
        Ok((run, recap))
    }

    /// Records that `call` is about to happen. `Some`: it must not, and this is why. `after_held`: a call before it in
    /// the same message was held back.
    pub async fn before(&mut self, job: Handle, call: &Call, after_held: bool) -> Result<Option<String>, No> {
        match self.try_before(job, call, after_held).await {
            Err(No::Lapsed) => self.try_before(job, call, after_held).await,
            said => said,
        }
    }

    async fn try_before(&mut self, job: Handle, call: &Call, after_held: bool) -> Result<Option<String>, No> {
        // The lanes before the job. If the job is still ours after they were read, so are the epochs of the lanes.
        let lanes = self.lanes(job.run).await?;
        let run = self.leased(job).await?;
        let by = job.to_string();
        let held_back = hold_back(call, &by, [&run].into_iter().chain(&lanes)).or_else(|| {
            after_held.then(|| {
                "Held back too: the call before it in the same message was, and this one may rely on it. Settle that one \
                 first, then send this again."
                    .to_owned()
            })
        });

        let free = self.free(&run, &lanes).await?;
        let effect = Effect { by, id: call.id.clone(), what: call.what.clone(), why: call.why.clone(), crc: call.crc };
        let (run, epoch, seq) = (free.id, free.epoch, free.journal.len() as u32);
        let begin = Command::StepBegin {
            run,
            epoch,
            seq,
            name: call.tool.clone(),
            kind: StepKind::AtMostOnce,
            input: serde_json::to_string(&effect).map_err(down)?,
        };
        match self.apply(begin).await? {
            Reply::Proceed { .. } => {}
            other => return Err(refused(&other)),
        }
        if held_back.is_some() {
            let result = Err(HELD.to_owned());
            self.apply(Command::StepEnd { run, epoch, seq, result, tokens: 0, retry_ms: None }).await?;
        }
        Ok(held_back)
    }

    /// The job or one of its lanes, with no step under way.
    async fn free(&mut self, run: &Run, lanes: &[Run]) -> Result<Run, No> {
        match [run].into_iter().chain(lanes).find(|r| r.ended_at.is_none() && open_step(r).is_none()) {
            Some(free) => Ok(free.clone()),
            None => self.new_lane(run.id, lanes.len()).await,
        }
    }

    /// Records what the person asked for since the job began.
    pub async fn asked(&mut self, job: Handle, what: &str) -> Result<(), No> {
        let lanes = self.lanes(job.run).await?;
        let run = self.leased(job).await?;
        let free = self.free(&run, &lanes).await?;
        self.note(job, &free, ASKED, ends_of(what, MAX_ASKED), Ok(String::new())).await
    }

    /// Records that the session called the job done.
    pub async fn said_done(&mut self, job: Handle, result: Result<String, String>) -> Result<(), No> {
        let run = self.leased(job).await?;
        let run = self.conclude(&run).await?;
        self.note(job, &run, SAID_DONE, String::new(), result).await
    }

    async fn note(
        &mut self,
        by: Handle,
        to: &Run,
        name: &str,
        what: String,
        result: Result<String, String>,
    ) -> Result<(), No> {
        let (run, epoch, seq) = (to.id, to.epoch, to.journal.len() as u32);
        let result = match result {
            Ok(text) => Ok(self.shorten(to, "end", text)?),
            Err(why) => Err(self.shorten(to, "end", why)?),
        };
        let effect = Effect { by: by.to_string(), id: String::new(), what, why: String::new(), crc: 0 };
        let (name, input) = (name.to_owned(), serde_json::to_string(&effect).map_err(down)?);
        let begin = Command::StepBegin { run, epoch, seq, name, kind: StepKind::Idempotent, input };
        match self.apply(begin).await? {
            Reply::Proceed { .. } => {}
            other => return Err(refused(&other)),
        }
        match self.apply(Command::StepEnd { run, epoch, seq, result, tokens: 0, retry_ms: None }).await? {
            Reply::Ok => Ok(()),
            other => Err(refused(&other)),
        }
    }

    /// Records how calls came out, by their ids. Those that are not under way are left alone.
    pub async fn after(&mut self, job: Handle, outcomes: &[(String, Result<String, String>)]) -> Result<(), No> {
        let run = self.hold(job).await?;
        let mut left = outcomes.len();
        let mut lanes = None;
        for n in 0.. {
            let run = if n == 0 {
                &run
            } else {
                // Most of the time there is one call, and it is in the job itself.
                if left == 0 {
                    break;
                }
                if lanes.is_none() {
                    lanes = Some(self.lanes(job.run).await?);
                }
                match lanes.as_deref().unwrap_or_default().get(n - 1) {
                    Some(lane) => lane,
                    None => break,
                }
            };
            let Some(step) = open_step(run) else { continue };
            let Some(effect) = Effect::of(step) else { continue };
            if let Some((_, result)) = outcomes.iter().find(|(id, _)| *id == effect.id) {
                let handle = if n == 0 { job } else { Handle::new(run.id, run.epoch) };
                self.record(handle, step.seq, result.clone()).await?;
                left -= 1;
            }
        }
        Ok(())
    }

    /// Leaves the job to whoever comes next. For a session that is known to have ended: its lease would keep others
    /// waiting for a while.
    pub async fn let_go(&mut self, job: Handle) -> Result<(), No> {
        let run = self.hold(job).await;
        // The next session has not been told what this one was.
        self.met.remove(&job);
        let run = run?;
        let Some(over) = self.store.claim(run.id, Some(run.epoch), 0).await.map_err(down)? else { return Ok(()) };
        // This lease is over at once, but a cluster only notices at the next tick of its leader. Whoever looks before
        // that takes the job for one that a session is at work on.
        for _ in 0..100 {
            let run = self.store.run(over.id).await.map_err(down)?;
            if !run.is_some_and(|run| run.epoch == over.epoch && matches!(run.status, RunStatus::Leased { .. })) {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
        Ok(())
    }

    /// Ends the job.
    pub async fn complete(&mut self, job: Handle, result: Result<String, String>) -> Result<(), No> {
        let run = self.leased(job).await?;
        self.close_lanes(job.run).await?;
        // A subagent may still be at work. It is stopped at its next action.
        self.conclude(&run).await?;
        let result = match result {
            Ok(text) => Ok(self.shorten(&run, "end", text)?),
            Err(why) => Err(self.shorten(&run, "end", why)?),
        };
        match self.apply(Command::Finish { run: run.id, epoch: run.epoch, result }).await? {
            Reply::Ok => Ok(()),
            other => Err(refused(&other)),
        }
    }

    /// Takes over what an earlier session may have left: its lanes, and its open steps, whose outcome is
    /// [`UNKNOWN`] from now on. Steps that the model journals itself are only touched if `all` says so.
    pub(super) async fn settle(&mut self, run: Run, all: bool) -> Result<(Run, Vec<Run>), No> {
        let mut lanes = self.lanes(run.id).await?;
        for lane in lanes.iter_mut().filter(|lane| lane.ended_at.is_none()) {
            if let Some(taken) = self.store.claim(lane.id, None, LANE_LEASE).await.map_err(down)? {
                *lane = self.conclude(&taken).await?;
            }
        }
        let ours = open_step(&run).is_some_and(|step| all || is_effect(step));
        let run = if ours && run.status != RunStatus::Waiting { self.conclude(&run).await? } else { run };
        Ok((run, lanes))
    }

    pub(super) async fn close_lanes(&mut self, job: RunId) -> Result<(), No> {
        for lane in self.lanes(job).await?.iter().filter(|lane| lane.ended_at.is_none()) {
            self.conclude(lane).await?;
            // If this fails, a later end of the job tries again. An open lane does no harm.
            self.apply(Command::Finish { run: lane.id, epoch: lane.epoch, result: Ok(String::new()) }).await?;
        }
        Ok(())
    }

    /// Ends the open step, if there is one, without knowing how it went. The lease on the run must be ours.
    pub(super) async fn conclude(&mut self, run: &Run) -> Result<Run, No> {
        let Some(step) = open_step(run) else { return Ok(run.clone()) };
        let (id, epoch, seq) = (run.id, run.epoch, step.seq);
        let result = Err(match step.state {
            StepState::Backoff { .. } => "it did not happen".to_owned(),
            _ => UNKNOWN.to_owned(),
        });
        let reply = match step.state {
            StepState::InDoubt { .. } => {
                self.apply(Command::StepResolve { run: id, epoch, seq, happened: Some(result) }).await?
            }
            StepState::Started { epoch: begun } if begun == epoch => {
                self.apply(Command::StepEnd { run: id, epoch, seq, result, tokens: 0, retry_ms: None }).await?
            }
            _ => match self.apply(again(run, step)).await? {
                Reply::Proceed { .. } => {
                    self.apply(Command::StepEnd { run: id, epoch, seq, result, tokens: 0, retry_ms: None }).await?
                }
                other => other,
            },
        };
        match reply {
            Reply::Ok => self.store.run(id).await.map_err(down)?.ok_or(No::Taken),
            other => Err(refused(&other)),
        }
    }

    async fn lanes(&mut self, job: RunId) -> Result<Vec<Run>, No> {
        let mut lanes = Vec::new();
        while let Some(lane) = self.store.run_by_key(&lane_key(job, lanes.len())).await.map_err(down)? {
            if lane.agent != LANE {
                break;
            }
            lanes.push(lane);
        }
        Ok(lanes)
    }

    async fn new_lane(&mut self, job: RunId, n: usize) -> Result<Run, No> {
        let submit = Command::Submit {
            key: lane_key(job, n),
            agent: LANE.into(),
            input: job.to_string(),
            token_budget: u64::MAX,
        };
        let lane = match self.apply(submit).await? {
            Reply::Submitted { run, .. } => run,
            other => return Err(unexpected(&other)),
        };
        let lane = self.store.claim(lane, None, LANE_LEASE).await.map_err(down)?.ok_or(No::Lapsed)?;
        self.conclude(&lane).await
    }
}

fn lane_key(job: RunId, n: usize) -> String {
    format!("job {job}, lane {}", n + 1)
}

/// Whether [`lane_key`] may make this key, now or later. A job with it would be taken for a lane of another one.
pub(super) fn is_lane_key(key: &str) -> bool {
    let parts = key.strip_prefix("job ").and_then(|rest| rest.split_once(", lane "));
    parts.is_some_and(|(job, n)| job.parse::<RunId>().is_ok() && n.parse::<usize>().is_ok())
}

/// The reason why `call` must not run yet, if there is one.
///
/// A session that died may have done already what this one is about to do. If that very call succeeded or was in
/// flight in an earlier session, a blind repetition looks just like a wanted one: `git push` after new commits, or
/// the payment once more. Only the model can tell, so it is asked, once per session and call. Asking costs a
/// request, and not asking could cost a payment. What this session did itself is in its context, so it is not asked.
fn hold_back<'a>(call: &Call, by: &str, runs: impl Iterator<Item = &'a Run>) -> Option<String> {
    // The same content in the same file again changes nothing.
    if call.tool == "Write" {
        return None;
    }
    let of_tool = |step: &&StepRecord| step.name == call.tool;
    let mut steps: Vec<(&StepRecord, Effect)> =
        runs.flat_map(|run| &run.journal).filter(of_tool).filter_map(|step| Some((step, Effect::of(step)?))).collect();
    steps.sort_by_key(|(step, _)| step.started_at);
    let mut finished = None;
    let mut unknown = None;
    for (step, effect) in steps.iter().filter(|(step, effect)| call.is(step, effect)) {
        if effect.by == by {
            return None;
        }
        match &step.state {
            StepState::Done(Ok(result)) => finished = Some(result),
            StepState::Done(Err(why)) if why == BACKGROUND => {
                unknown = Some(
                    "went on in the background in an earlier session of this job, and how it ended is not recorded",
                );
            }
            StepState::Done(result) if !is_unknown(result) => {}
            _ => unknown = Some("was under way when an earlier session of this job died"),
        }
    }
    let result =
        |result: &String| if result.is_empty() { String::new() } else { format!(" Its result was: {result}\n") };
    if let Some(what) = unknown {
        let before = finished.map(|r| format!(" Another time it did succeed.{}", result(r))).unwrap_or_default();
        return Some(format!(
            "Held back once: this very call {what}, so it may have happened.{before} Look first at what it would have \
             changed. If it did not happen, send it again and it will run."
        ));
    }
    if let Some(finished) = finished {
        let result = result(finished);
        return Some(format!(
            "Held back once: this very call succeeded already in an earlier session of this job.{result} It is done and \
             counts for the goal, so go on with what comes after it. If you send it again, it happens a second time. That \
             is right only for what the goal wants more than once, such as a test or a deployment."
        ));
    }
    in_other_words(call, by, &steps)
}

/// The same for a command that is new as a whole, but not in all of its parts: a chain or a loop of what was done one by
/// one, or the other way round. `steps` are those of the same tool, oldest first.
fn in_other_words(call: &Call, by: &str, steps: &[(&StepRecord, Effect)]) -> Option<String> {
    let (own, earlier): (Vec<_>, Vec<_>) = steps.iter().partition(|(_, effect)| effect.by == by);
    if call.parts.is_empty() || earlier.is_empty() {
        return None;
    }
    // This session ran them, or was asked about them.
    let own: Vec<Part> = own.iter().flat_map(|(_, effect)| shell::parts(&effect.what, &[])).collect();
    let new: Vec<&Part> = call.parts.iter().filter(|part| !own.iter().any(|known| part.is_same(known))).collect();
    // What the earlier sessions did, whether that succeeded, and how to say it.
    let mut found: Vec<(Part, bool, String)> = Vec::new();
    for (step, effect) in earlier {
        let parts = shell::parts(&effect.what, &[]);
        let is_done = match &step.state {
            StepState::Done(Ok(_)) => true,
            StepState::Done(Err(why)) if why == HELD => continue,
            // Of a chain that failed, the first parts may have succeeded.
            StepState::Done(result) if !is_unknown(result) => {
                if parts.iter().filter(|part| part.has_effect()).count() < 2 {
                    continue;
                }
                false
            }
            _ => false,
        };
        for part in parts {
            // A loop may stand for anything, so one question about it is enough.
            let is_known = part.is_open() && own.iter().any(|own| own.is_like(&part));
            if is_known || !new.iter().any(|new| new.is_like(&part)) {
                continue;
            }
            // Only the whole says what a loop was about.
            let text = format!("`{}`", clip(if part.is_open() { &effect.what } else { &part.text }, 200));
            found.retain(|(known, ..)| !known.is_same(&part));
            found.push((part, is_done, text));
        }
    }
    let list = |wanted: bool| {
        let texts: Vec<&str> =
            found.iter().filter(|(_, is_done, _)| *is_done == wanted).map(|(.., text)| &**text).collect();
        let more = texts.len().saturating_sub(10);
        let more = if more > 0 { format!(" and {more} more") } else { String::new() };
        (!texts.is_empty()).then(|| texts.into_iter().take(10).collect::<Vec<_>>().join(", ") + &more)
    };
    let (finished, unknown) = (list(true), list(false));
    if finished.is_none() && unknown.is_none() {
        return None;
    }
    let mut said = String::from("Held back once: this seems to repeat what an earlier session of this job did.");
    if let Some(finished) = finished {
        let _ = write!(
            said,
            "\nFinished: {finished}. That is done and counts for the goal, so leave it out and go on with what comes after \
             it."
        );
    }
    if let Some(unknown) = unknown {
        let _ = write!(
            said,
            "\nIn doubt: {unknown}. Nobody recorded how it ended, or it failed halfway. So look first at what it would have \
             changed."
        );
    }
    Some(said + "\nIf you send all of this call again, it runs, and what is done happens a second time.")
}

/// What the person asked for after the job had begun.
pub(super) fn asked_later(run: &Run, lanes: &[Run]) -> String {
    let mut notes: Vec<&StepRecord> =
        [run].into_iter().chain(lanes).flat_map(|r| &r.journal).filter(|s| is_asked(s)).collect();
    notes.sort_by_key(|step| step.started_at);
    let all: Vec<String> = notes.into_iter().filter_map(Effect::of).map(|note| note.what).collect();
    if all.is_empty() {
        return String::new();
    }
    format!("After that the person said:\n{}\n", ends_of(&all.join("\n"), MAX_ASKED))
}

/// The beginning and the end of a long text.
pub fn ends_of(text: &str, max: usize) -> String {
    let text = text.trim();
    if text.len() <= max {
        return text.to_owned();
    }
    let half = max / 2;
    format!("{} ... {}", &text[..text.floor_char_boundary(half)], &text[text.ceil_char_boundary(text.len() - half)..])
}

/// What happened in a job, one line per action, oldest first and equal ones once. Not much more than `max` bytes, at
/// the cost of the oldest; `keep` puts the whole text somewhere and says where.
pub(super) fn history(
    run: &Run,
    lanes: &[Run],
    max: usize,
    each: usize,
    keep: impl FnOnce(&str) -> Option<PathBuf>,
) -> String {
    struct Line {
        text: String,
        result: Result<String, String>,
        at: Millis,
        /// How often it succeeded, and with what result the last time.
        count: u32,
        succeeded: Option<String>,
        /// Nobody knows about an earlier time, and no success came after that.
        doubtful: bool,
        /// It came again, so a later line stands for it.
        outdated: bool,
    }
    let mut steps: Vec<(&StepRecord, Option<Effect>)> =
        [run].into_iter().chain(lanes).flat_map(|r| &r.journal).map(|s| (s, Effect::action(s))).collect();
    steps.retain(|(step, _)| !is_note(step));
    steps.sort_by_key(|(step, _)| step.started_at);

    let mut lines: Vec<Line> = Vec::new();
    let mut known = HashMap::new();
    for (step, effect) in steps {
        let StepState::Done(result) = &step.state else { continue };
        if effect.is_some() && *result == Err(HELD.to_owned()) {
            continue;
        }
        let (text, key) = match (&effect, wait_over(step)) {
            (Some(e), _) if step.name == "Bash" => {
                let why = if e.why.is_empty() { String::new() } else { format!("  # {}", e.why) };
                (e.what.clone() + &why, (step.name.as_str(), e.what.clone(), e.crc))
            }
            // One line for all edits of a file.
            (Some(e), _) if !step.name.starts_with("mcp__") => {
                (format!("{} {}", step.name, e.what), (step.name.as_str(), e.what.clone(), 0))
            }
            (Some(e), _) => (format!("{} {}", step.name, e.what), (step.name.as_str(), e.what.clone(), e.crc)),
            (None, Some(_)) => (format!("{} (wait)", step.seq), ("", String::new(), step.seq)),
            (None, None) => {
                let input =
                    if *result == Err(UNKNOWN.to_owned()) { format!(": {}", step.input) } else { String::new() };
                (format!("{} {}{input}", step.seq, step.name), (step.name.as_str(), String::new(), 0))
            }
        };
        let result = match wait_over(step) {
            Some(over) => Ok(over),
            None => result.clone(),
        };
        let mut count = u32::from(result.is_ok());
        let mut succeeded = result.as_ref().ok().cloned();
        let mut doubtful = false;
        if let Some(earlier) = known.insert(key, lines.len()) {
            let earlier: &mut Line = &mut lines[earlier];
            earlier.outdated = true;
            count += earlier.count;
            if succeeded.is_none() {
                succeeded = earlier.succeeded.take();
                doubtful = earlier.doubtful || is_unknown(&earlier.result);
            }
        }
        lines.push(Line { text, result, at: step.started_at, count, succeeded, doubtful, outdated: false });
    }
    lines.retain(|line| !line.outdated);
    let (doubtful, finished): (Vec<Line>, Vec<Line>) = lines.into_iter().partition(|line| is_unknown(&line.result));

    // A line shows how the last call ended. If that was no success, an earlier one must not be forgotten over it.
    let before = |line: &Line, each: usize| {
        let mut text = String::new();
        if let Some(result) = line.succeeded.as_ref().filter(|_| line.result.is_err()) {
            text.push_str("; it succeeded before that");
            if line.count > 1 {
                let _ = write!(text, " (x{})", line.count);
            }
            if !result.is_empty() {
                let _ = write!(text, ": {}", clip(result.trim(), each));
            }
        }
        if line.doubtful && line.result.is_err() && !is_unknown(&line.result) {
            text.push_str("; and an earlier one may have happened");
        }
        text
    };

    let render = |line: &Line, each: usize| {
        let mut text = clip(&line.text, each.max(300));
        if line.count > 1 && line.result.is_ok() {
            let _ = write!(text, " (x{})", line.count);
        }
        match &line.result {
            Ok(result) if result.is_empty() => {}
            result => {
                let _ = write!(text, ": {}", clip(either(result).trim(), each));
            }
        }
        text + &before(line, each) + "\n"
    };
    let doubt = |line: &Line, each: usize| {
        let how = if line.result == Err(BACKGROUND.to_owned()) { " in the background" } else { "" };
        format!("{} (begun {}{how}{})\n", clip(&line.text, each), ago(line.at), before(line, each / 2))
    };
    // The newest that fit, oldest first, and how many do not.
    let fitting = |lines: &[Line], room: usize, render: &dyn Fn(&Line) -> String| {
        let mut used = 0;
        let mut shown: Vec<String> = lines.iter().rev().map(render).collect();
        let fit = shown.iter().take_while(|line| {
            used += line.len();
            used <= room
        });
        shown.truncate(fit.count());
        shown.reverse();
        (shown.concat(), lines.len() - shown.len())
    };
    let each_doubt = (DOUBTS / doubtful.len().max(1)).clamp(DOUBT.0, DOUBT.1);
    let (doubts, more_doubts) = fitting(&doubtful, DOUBTS, &|line| doubt(line, each_doubt));
    let max = max - doubts.len().min(max);
    let each = (max / finished.len().max(1)).clamp(each, 4 << 10);
    let (done, more_done) = fitting(&finished, max, &|line| render(line, each));

    let whole = (more_doubts + more_done > 0).then(|| {
        let mut all: String = finished.iter().map(|line| render(line, usize::MAX)).collect();
        if !doubtful.is_empty() {
            all.push_str("IN DOUBT:\n");
            all.extend(doubtful.iter().map(|line| doubt(line, usize::MAX)));
        }
        keep(&all).map_or(String::new(), |path| format!(" are in {}", path.display()))
    });
    let earlier = |n: usize| match &whole {
        Some(place) if n > 0 => format!("({n} earlier ones{place})\n"),
        _ => String::new(),
    };
    let mut text = String::new();
    if !finished.is_empty() {
        text.push_str("Finished. Do none of it again, nor what led to it, except what FAILED:\n");
        text = text + &earlier(more_done) + &done;
    }
    if !doubtful.is_empty() {
        text.push_str("IN DOUBT. How this ended was never recorded, so it may have happened or not:\n");
        text = text + &earlier(more_doubts) + &doubts;
        text.push_str(
            "Before anything else, look at what it would have changed: the file, the remote, the outbox. That settles \
             it. Run it again only if it did not happen, and if it is something that takes long, see first that it has \
             ended. If you cannot find out, leave it to a person.\n",
        );
    }
    text
}

fn ago(at: Millis) -> String {
    format!("{} ago", super::journal::in_words(super::journal::now().saturating_sub(at)))
}
