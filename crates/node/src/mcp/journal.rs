//! The tools: what a session of Claude Code asks for, in terms of the engine.
//!
//! A job is a run, and its handle is `run.epoch`, the epoch under which `job_open` gave it out. So the handle is
//! also the fencing token: once another session has opened the job, everything said with the old handle is refused,
//! even by the same server process. And a server that was killed under a living session goes on with the handle the
//! model still knows.
//!
//! A model names its steps, it does not count them. Within a job the name is the identity of a step: beginning a
//! finished one again returns its result. What the engine would call divergence, and end the run for, is caught
//! here and explained instead.
use super::effects;
use super::store::Store;
use crate::crc::crc32c;
use crate::files::{self, SafeFile};
use crate::{count, local};
use kintsugi_core::engine::{
    Command, Epoch, Millis, Reply, Run, RunId, RunStatus, StepKind, StepRecord, StepState, WorkerId,
};
use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::{HashMap, HashSet};
use std::fmt::{self, Write as _};
use std::fs;
use std::io::{self, Write as _};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::{Duration, SystemTime};
use tokio::time::sleep;

/// Runs of this agent are jobs of ours; `input` holds a [`Plan`].
pub const AGENT: &str = "claude-code";
const LEASE_MS: Millis = 60_000;
pub const RENEW_EVERY: Duration = Duration::from_secs(20);
/// How soon a session has its lease back after a wait.
pub const LOOK_EVERY: Duration = Duration::from_secs(1);
/// How long one `job_wait` call stays open. Within the shortest lifetime of the model's prompt cache.
pub const WAIT: Duration = Duration::from_secs(280);

const MAX_NAME: usize = 200;
const MAX_TEXT: usize = 8 << 10;
const MAX_PLAN: usize = 200;
/// What `kin run` and the hooks keep of a goal.
pub const MAX_GOAL: usize = 8000;
/// Longer results go to a file.
const MAX_RESULT: usize = 4 << 10;
/// What a recap says of all steps together, and at least of each. Claude Code shows the model no more than a small part
/// of what a hook says if that has over 10,000 characters, and the goal and a few sentences come on top.
const RECAP: usize = 7_000;
const RECAP_EACH: usize = 100;
const MAX_LISTED: usize = 20;

/// Why the journal did not do as asked, in words the model can act on.
#[derive(Clone, Debug, PartialEq)]
pub enum No {
    Refused(String),
    /// Another session has the job now.
    Taken,
    /// Another session has the job, and it was not to be taken from it.
    Busy,
    /// The lease ran out between two requests, or somebody took it. Asking once more tells which.
    Lapsed,
    Closed(String),
    /// The job belongs to another folder.
    Elsewhere(String),
    /// The job waits for a person or for a time.
    Waiting(String),
    /// The store did not answer, or failed.
    Down(String),
}

pub type Said = Result<String, No>;

impl From<String> for No {
    fn from(why: String) -> No {
        No::Refused(why)
    }
}

impl From<&str> for No {
    fn from(why: &str) -> No {
        No::Refused(why.to_owned())
    }
}

impl std::error::Error for No {}

impl fmt::Display for No {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            No::Refused(why) | No::Closed(why) | No::Elsewhere(why) | No::Waiting(why) => f.write_str(why),
            No::Taken | No::Lapsed => f.write_str(TAKEN),
            No::Busy => f.write_str("another session has the job"),
            No::Down(why) => {
                write!(f, "Nothing is known to be recorded: {why}. Do not start new steps until this works again.")
            }
        }
    }
}

#[derive(Serialize, Deserialize)]
pub struct Plan {
    pub goal: String,
    steps: Vec<String>,
    /// Sets the idempotency keys of this job apart from those of every other store in the world.
    nonce: u64,
    /// Where the work is done. All projects of a machine share a store, and two of them may use the same key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    folder: Option<PathBuf>,
}

impl Plan {
    pub fn of(run: &Run) -> Plan {
        serde_json::from_str(&run.input).unwrap_or_else(|_| Plan {
            goal: run.input.clone(),
            steps: Vec::new(),
            nonce: run.created_at,
            folder: None,
        })
    }

    /// Whether this is the goal of the job. `kin run` keeps only the beginning of a long one.
    pub fn is_goal(&self, goal: &str) -> bool {
        let kept = |goal: &str| clip(goal.trim(), MAX_GOAL);
        kept(&self.goal) == kept(goal)
    }

    /// Planned steps without a success.
    fn left<'a>(&'a self, run: &Run) -> Vec<&'a str> {
        let done = |name: &str| run.journal.iter().any(|s| s.name == name && matches!(s.state, StepState::Done(Ok(_))));
        self.steps.iter().map(String::as_str).filter(|name| !done(name)).collect()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Handle {
    pub run: RunId,
    pub epoch: Epoch,
    /// Nobody has a lease on a job that waits, so its epoch stays the same whoever opens it. Then this tells the
    /// sessions apart. Mostly 0, which is not written.
    guest: u16,
}

impl Handle {
    pub fn new(run: RunId, epoch: Epoch) -> Handle {
        Handle { run, epoch, guest: 0 }
    }
}

impl FromStr for Handle {
    type Err = &'static str;

    fn from_str(text: &str) -> Result<Handle, &'static str> {
        let parse = |(run, epoch): (&str, &str)| {
            let (epoch, guest) = epoch.split_once('-').unwrap_or((epoch, "0"));
            let guest = u16::from_str_radix(guest, 16).ok()?;
            Some(Handle { run: run.parse().ok()?, epoch: epoch.parse().ok()?, guest })
        };
        let handle = text.trim().split_once('.').and_then(parse);
        handle.ok_or("`job` must be the handle that job_open returned, like \"3.1\"")
    }
}

impl<'de> Deserialize<'de> for Handle {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Handle, D::Error> {
        // Not from a JSON number: 3.10 would come out as 3.1.
        String::deserialize(d)?.parse().map_err(D::Error::custom)
    }
}

impl fmt::Display for Handle {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}.{}", self.run, self.epoch)?;
        match self.guest {
            0 => Ok(()),
            guest => write!(f, "-{guest:x}"),
        }
    }
}

#[derive(Deserialize)]
pub struct Open {
    key: String,
    goal: Option<String>,
    #[serde(default)]
    steps: Vec<String>,
}

#[derive(Clone, Deserialize)]
pub struct Begin {
    job: Handle,
    #[serde(flatten)]
    step: Step,
}

#[derive(Clone, Deserialize)]
struct Step {
    name: String,
    #[serde(default)]
    kind: Kind,
    #[serde(default)]
    input: String,
}

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Repeatable,
    Keyed,
    #[default]
    Once,
}

impl From<Kind> for StepKind {
    fn from(kind: Kind) -> StepKind {
        match kind {
            Kind::Repeatable => StepKind::Idempotent,
            Kind::Keyed => StepKind::Keyed,
            Kind::Once => StepKind::AtMostOnce,
        }
    }
}

#[derive(Deserialize)]
pub struct End {
    job: Handle,
    step: u32,
    ok: bool,
    #[serde(default)]
    result: String,
    /// Begun at once if the end was recorded, which saves the model a request.
    next: Option<Step>,
}

#[derive(Deserialize)]
pub struct Resolve {
    job: Handle,
    step: u32,
    happened: bool,
    result: Option<String>,
}

#[derive(Deserialize)]
pub struct Wait {
    pub job: Handle,
    #[serde(rename = "for")]
    what: String,
}

#[derive(Deserialize)]
pub struct Close {
    job: Handle,
    #[serde(default)]
    result: String,
    #[serde(default = "yes")]
    ok: bool,
    #[serde(default)]
    skip: bool,
}

fn yes() -> bool {
    true
}

pub struct Journal {
    pub(crate) store: Store,
    /// The jobs this process keeps leased, and their epochs now. An epoch moves on from that of the handle when a
    /// lease had to be taken again, after a wait or because the machine was asleep.
    held: HashMap<Handle, Epoch>,
    /// Those of them that wait for a person or a time.
    waiting: HashSet<Handle>,
    /// Every handle that this process has met. They are all of one session, see [`Journal::carry`].
    pub(super) met: HashSet<Handle>,
    /// Where the processes of one session share the epoch of its job, see [`Journal::share`].
    shared: HashMap<Handle, PathBuf>,
    /// New keys that the session was asked about, see [`Journal::ask`].
    asked: HashSet<String>,
    /// Where the session works.
    pub folder: Option<PathBuf>,
    /// `kin run` waits with the session, and goes on without it.
    pub unattended: bool,
    lease_ms: Millis,
}

pub(super) enum Taken {
    Open {
        job: Handle,
        run: Box<Run>,
        existed: bool,
        /// From a session that still had its lease.
        from_another: bool,
    },
    Closed(String),
}

impl Journal {
    pub fn new(store: Store) -> Journal {
        let folder = std::env::current_dir().ok();
        Journal {
            store,
            held: HashMap::new(),
            waiting: HashSet::new(),
            met: HashSet::new(),
            shared: HashMap::new(),
            asked: HashSet::new(),
            folder,
            unattended: false,
            lease_ms: LEASE_MS,
        }
    }

    /// Keeps the leases while the session lives, however long it thinks. A job that waits has none. The session gets it
    /// back right after the wait, so that no other one takes the job for free: ask often for `only_waiting`.
    pub async fn renew(&mut self, only_waiting: bool) {
        let jobs = self.held.keys().filter(|job| !only_waiting || self.waiting.contains(job));
        for job in jobs.copied().collect::<Vec<_>>() {
            // Taken over, closed or waiting: nothing to renew. No store: the next round tries again.
            if let Ok(run) = self.leased(job).await {
                let _ = self.apply(Command::Heartbeat { run: run.id, epoch: run.epoch, lease_ms: self.lease_ms }).await;
            }
        }
    }

    pub async fn open(&mut self, a: Open) -> Said {
        // Before the session that has it is fenced off.
        let mut other_goal = false;
        let run = self.store.run_by_key(&a.key).await.map_err(down)?;
        if run.is_none() && a.goal.is_some() {
            if let Some(question) = self.ask(&a.key).await? {
                return Ok(question);
            }
        }
        if let Some(run) = run.filter(|run| run.agent == AGENT && run.ended_at.is_none()) {
            let plan = Plan::of(&run);
            other_goal = a.goal.as_ref().is_some_and(|goal| !goal.is_empty() && !plan.is_goal(goal));
            if let Some(folder) = self.elsewhere(&run).filter(|_| other_goal) {
                return Err(format!(
                    "Not opened, since `{}` is other work: that job belongs to the folder {}, and its goal is: {}\nUse \
                     another key. Only if you mean that very job, call job_open again without `goal`. That takes it from \
                     the session that has it.",
                    a.key,
                    folder.display(),
                    clip(&plan.goal, 500)
                )
                .into());
            }
        }
        let (job, run, existed, from_another) = match self.take(&a.key, a.goal, a.steps, true).await? {
            Taken::Open { job, run, existed, from_another } => (job, run, existed, from_another),
            Taken::Closed(text) => {
                return Ok(format!("{text}\nNothing is left to do. To do the work again, use another key."));
            }
        };
        if !existed {
            return Ok(format!("Job {job} started.{}{}", next(&run), self.others(job).await));
        }
        let (run, lanes) = self.settle(*run, false).await?;
        let mut text = format!("Job {job} resumed.");
        if from_another {
            text.push_str(" The session that had it until now can no longer write to it.");
        }
        if let Some(folder) = self.elsewhere(&run) {
            let _ =
                write!(text, " It belongs to the folder {}: if this is other work, use another key.", folder.display());
        } else if other_goal {
            text.push_str(" Its goal is not the one you gave: if this is other work, use another key.");
        }
        let _ = write!(text, "\nGoal: {}\n{}", clip(&Plan::of(&run).goal, 2000), self.recap(job, &run, &lanes));
        Ok(text.trim_end().to_owned())
    }

    /// Whether somebody else left this job open in the folder of this session, or still works on it.
    fn is_next_to_us(&self, run: &Run) -> bool {
        self.folder.is_some() && Plan::of(run).folder == self.folder && !self.holds(run)
    }

    /// A model that makes up a new key for the work of an open job would do that work twice. So if there is one that it
    /// may mean, the first job_open with a new key starts nothing.
    async fn ask(&mut self, key: &str) -> Result<Option<String>, No> {
        let mut runs = self.open_jobs().await?;
        runs.retain(|run| self.is_next_to_us(run));
        if runs.is_empty() || !self.asked.insert(key.to_owned()) {
            return Ok(None);
        }
        let list: String = runs.iter().take(MAX_LISTED).map(|run| self.line(run)).collect();
        Ok(Some(format!(
            "Not started yet, because work is open in this folder already:{list}\nIf that is the work that you were given, do \
             not begin it again, but go on with it: job_open with that key, even if it looks in use. After a crash it does \
             for a minute. If yours is other work, send this job_open again, and it starts."
        )))
    }

    /// The open jobs that nobody was asked about, for a session that has started one.
    async fn others(&mut self, job: Handle) -> String {
        let mut runs = self.open_jobs().await.unwrap_or_default();
        runs.retain(|run| run.id != job.run && !self.is_next_to_us(run));
        if runs.is_empty() {
            return String::new();
        }
        let list: String = runs.iter().take(3).map(|run| self.line(run)).collect();
        format!(
            "\nThese jobs are also open:{list}\nIf one of them is the work that you were given, job_close this one with ok: \
             false and job_open that one."
        )
    }

    /// An open job, for a list of them.
    fn line(&self, run: &Run) -> String {
        let plan = Plan::of(run);
        let state = match run.status {
            RunStatus::Leased { .. } if self.holds(run) => "open in this session",
            RunStatus::Leased { .. } => "in use less than a minute ago",
            RunStatus::Waiting => "waiting",
            _ => "interrupted",
        };
        let (done, left) = (count(effects::steps_done(run), "step", "steps"), plan.left(run).len());
        format!("\n`{}`: {state}, {done} done, {left} planned left. {}", run.key, clip(&plan.goal, 100))
    }

    /// The folder of the job, if that is another one than ours. Not if it is gone: then the project has moved, or was on
    /// another machine.
    pub fn elsewhere(&self, run: &Run) -> Option<PathBuf> {
        let theirs = Plan::of(run).folder?;
        (self.folder.as_ref().is_some_and(|ours| *ours != theirs) && theirs.is_dir()).then_some(theirs)
    }

    /// Newest first, without those that are as good as closed.
    async fn open_jobs(&mut self) -> Result<Vec<Run>, No> {
        let mut runs = self.store.open_runs().await.map_err(down)?;
        runs.retain(|run| run.agent == AGENT && effects::said_done(run).is_none());
        Ok(runs)
    }

    /// The job with this key. If the session that had it said that it is done, that counts now: the job is closed, unless
    /// that session is the one that asks.
    pub async fn look(&mut self, key: &str) -> Result<Option<Run>, No> {
        let Some(run) = self.store.run_by_key(key).await.map_err(down)? else { return Ok(None) };
        let result = effects::said_done(&run).filter(|_| !self.holds(&run));
        let Some(result) = result else { return Ok(Some(run)) };
        // `None`: somebody else did just that.
        if let Some(run) = self.store.claim(run.id, None, self.lease_ms).await.map_err(down)? {
            let job = Handle::new(run.id, run.epoch);
            self.held.insert(job, run.epoch);
            self.complete(job, result).await?;
            self.held.remove(&job);
        }
        self.store.run(run.id).await.map_err(down)
    }

    /// Takes the job with this key for the session that asks, and starts it if need be. From another session it is only
    /// taken `by_force`.
    pub(super) async fn take(
        &mut self,
        key: &str,
        goal: Option<String>,
        steps: Vec<String>,
        by_force: bool,
    ) -> Result<Taken, No> {
        check_name("key", key)?;
        if steps.len() > MAX_PLAN {
            return Err(format!("At most {MAX_PLAN} planned steps. Group them.").into());
        }
        steps.iter().try_for_each(|name| check_name("a step name", name))?;
        if effects::is_lane_key(key) {
            return Err(format!("`{key}` is a name that kin uses itself. Use another key.").into());
        }

        let mut run = self.look(key).await?;
        let mut existed = run.is_some();
        if !existed {
            let goal = goal.filter(|g| !g.is_empty()).ok_or_else(|| {
                format!("There is no job `{key}`. To start it, give `goal`. `jobs` lists the open ones.")
            })?;
            check_len("goal", &goal)?;
            let nonce = local::random().map_err(down)?;
            let input =
                serde_json::to_string(&Plan { goal, steps, nonce, folder: self.folder.clone() }).map_err(down)?;
            let submit = Command::Submit { key: key.to_owned(), agent: AGENT.into(), input, token_budget: u64::MAX };
            run = match self.apply(submit).await? {
                Reply::Submitted { run, existing } => {
                    existed = existing; // another session was quicker, and its plan counts
                    self.store.run(run).await.map_err(down)?
                }
                other => return Err(unexpected(&other)),
            };
        }
        let run = run.ok_or("This key belongs to a job closed long ago, whose journal is gone. Use another key.")?;
        if run.agent != AGENT {
            return Err(format!("`{key}` is a run of the agent `{}`, not a job.", run.agent).into());
        }
        if let Some(text) = closed(&run) {
            return Ok(Taken::Closed(text));
        }
        let from_another = matches!(run.status, RunStatus::Leased { .. });
        if from_another && !by_force {
            return Err(No::Busy);
        }
        let known = (!by_force).then_some(run.epoch);
        let mut run = match self.store.claim(run.id, known, self.lease_ms).await.map_err(down)? {
            Some(run) => run,
            // Another session was quicker.
            None if !by_force => return Err(No::Busy),
            // Nobody has a lease on a job that waits.
            None => self.store.run(run.id).await.map_err(down)?.ok_or(GONE)?,
        };
        let mut job = Handle::new(run.id, run.epoch);
        if run.status == RunStatus::Waiting {
            let own = self.held.iter().find(|(own, epoch)| own.run == run.id && **epoch == run.epoch);
            job = match own {
                Some((own, _)) => *own,
                None => Handle { guest: (local::random().map_err(down)? as u16).max(1), ..job },
            };
        }
        self.held.insert(job, run.epoch);
        self.note_wait(job, &run);
        self.carry(job, &mut run).await?;
        self.met.insert(job);
        Ok(Taken::Open { job, run: Box::new(run), existed, from_another })
    }

    pub async fn begin(&mut self, a: Begin) -> Said {
        match self.try_begin(&a).await {
            Err(No::Lapsed) => self.try_begin(&a).await,
            said => said,
        }
    }

    async fn try_begin(&mut self, a: &Begin) -> Said {
        let Begin { job, step: Step { name, kind, input } } = a;
        check_name("name", name)?;
        check_len("input", input)?;
        let run = self.leased(*job).await?;
        let mut same = run.journal.iter().filter(|s| s.kind.is_some() && s.name == *name);
        // Trying again after a failure is a new step here, but to the service it is the same request.
        let key = same.clone().next().map_or(run.journal.len() as u32, |s| s.seq);
        if let Some(StepRecord { seq, input: recorded, state: StepState::Done(Ok(result)), .. }) = same.next_back() {
            let other = if input.is_empty() || input == recorded {
                ""
            } else {
                "\n(It was recorded with another input. If this is other work, give it another name.)"
            };
            return Ok(format!("Already done, step {seq}. Do not run it again. Result: {result}{other}"));
        }

        let (seq, kind, recorded) = match open_step(&run) {
            None => (run.journal.len() as u32, (*kind).into(), input.clone()),
            Some(step) if step.name != *name => return Err(unfinished(step).into()),
            Some(step) if matches!(step.state, StepState::InDoubt { .. }) => return Ok(doubt(step)),
            // What the journal says about it counts.
            Some(step) => (step.seq, step.kind.unwrap_or((*kind).into()), step.input.clone()),
        };
        let (id, epoch) = (run.id, run.epoch);
        let begin = Command::StepBegin { run: id, epoch, seq, name: name.clone(), kind, input: recorded.clone() };
        match self.apply(begin).await? {
            Reply::Proceed { .. } => {}
            // Begun twice in one session, which therefore cannot know what became of the first time.
            Reply::Parked => {
                let run = self.leased(*job).await?;
                return open_step(&run).map(doubt).ok_or_else(|| unexpected(&Reply::Parked));
            }
            other => return Err(refused(&other)),
        }
        let mut text = format!("Go: step {seq}.");
        if kind == StepKind::Keyed {
            let _ = write!(text, " Idempotency key: kin-{:016x}-{key}", Plan::of(&run).nonce);
        }
        if recorded != *input {
            let _ = write!(text, " It was begun before with this input, which counts: {recorded}");
        }
        Ok(text)
    }

    /// Ends one step and, if asked, begins the next.
    pub async fn end(&mut self, a: End) -> Said {
        let result = if a.ok { Ok(a.result) } else { Err(a.result) };
        let step = self.record(a.job, a.step, result).await?;
        let mut text = if a.ok { "Recorded.".to_owned() } else { "Recorded as failed.".to_owned() };
        let Some(step_after) = a.next else {
            match a.ok {
                true => text.push_str(&self.next_of(a.job.run).await?),
                false => {
                    let _ = write!(text, " To try again: step_begin `{}`.", step.name);
                }
            }
            return Ok(text);
        };
        let name = step_after.name.clone();
        let _ = match self.begin(Begin { job: a.job, step: step_after }).await {
            // Models that learn more about the step only now tend to begin it again, and a step begun twice is in doubt.
            Ok(said) if said.starts_with("Go") => write!(text, " `{name}`: {said} It is begun, so no step_begin."),
            Ok(said) => write!(text, " `{name}`: {said}"),
            Err(why) => write!(text, " But `{name}` was not begun: {why}"),
        };
        Ok(text)
    }

    /// Records the outcome of a step that this session began. Returns the step as it was.
    pub(super) async fn record(
        &mut self,
        job: Handle,
        seq: u32,
        result: Result<String, String>,
    ) -> Result<StepRecord, No> {
        match self.try_record(job, seq, &result).await {
            Err(No::Lapsed) => self.try_record(job, seq, &result).await,
            done => done,
        }
    }

    async fn try_record(&mut self, job: Handle, seq: u32, result: &Result<String, String>) -> Result<StepRecord, No> {
        let run = self.leased(job).await?;
        let (id, epoch) = (run.id, run.epoch);
        let step = find(&run, seq)?;
        let result = match result {
            Ok(text) => Ok(self.shorten(&run, &seq.to_string(), text.clone())?),
            Err(text) => Err(self.shorten(&run, &seq.to_string(), text.clone())?),
        };
        // Nobody else can have had the job since this handle was given out, so a step begun since is this session's.
        let ours = |begun: Epoch| begun >= job.epoch;
        let end = Command::StepEnd { run: id, epoch, seq, result: result.clone(), tokens: 0, retry_ms: None };
        let reply = match &step.state {
            StepState::Done(recorded) if *recorded == result => Reply::Ok,
            StepState::Done(recorded) => {
                return Err(format!("Step {seq} has a result already, and it stays: {}", either(recorded)).into())
            }
            StepState::Started { epoch: begun } if *begun == epoch => self.apply(end).await?,
            // The lease ran out under the step, as when the machine sleeps, and was taken again.
            StepState::Started { epoch: begun } if ours(*begun) => match self.apply(again(&run, step)).await? {
                Reply::Proceed { .. } => self.apply(end).await?,
                other => other,
            },
            StepState::InDoubt { epoch: begun } if ours(*begun) => {
                self.apply(Command::StepResolve { run: id, epoch, seq, happened: Some(result.clone()) }).await?
            }
            StepState::InDoubt { .. } => return Err(doubt(step).into()),
            _ => return Err(format!("Step {seq} is not under way. Call step_begin for `{}` first.", step.name).into()),
        };
        match reply {
            Reply::Ok => Ok(step.clone()),
            other => Err(refused(&other)),
        }
    }

    pub async fn resolve(&mut self, a: Resolve) -> Said {
        let run = self.leased(a.job).await?;
        let (id, epoch, seq) = (run.id, run.epoch, a.step);
        let step = find(&run, seq)?;
        match &step.state {
            StepState::InDoubt { .. } => {}
            StepState::Done(recorded) => {
                return Err(format!("Step {seq} is not in doubt. Its result: {}", either(recorded)).into())
            }
            _ => return Err(format!("Step {seq} `{}` is not in doubt.", step.name).into()),
        }
        let happened = if a.happened {
            let text = a.result.unwrap_or_else(|| "it had happened, found out after a crash".to_owned());
            Some(Ok(self.shorten(&run, &seq.to_string(), text)?))
        } else {
            None
        };
        match self.apply(Command::StepResolve { run: id, epoch, seq, happened }).await? {
            Reply::Ok if a.happened => Ok(format!("Recorded as done.{}", self.next_of(id).await?)),
            Reply::Ok => Ok(format!("Settled: it did not happen. To run it now: step_begin `{}`.", step.name)),
            other => Err(refused(&other)),
        }
    }

    /// Starts a wait, or joins the one under way. `Continue`: not over yet, ask [`Journal::waited`] about this step.
    pub async fn wait(&mut self, a: &Wait) -> Result<ControlFlow<String, u32>, No> {
        let run = self.hold(a.job).await?;
        let wanted = Awaited::parse(&a.what)?;
        if let Some(step) = open_step(&run).filter(|_| run.status == RunStatus::Waiting) {
            return Ok(match remaining(&run) {
                Some(left) if left > WAIT.as_millis() as Millis => ControlFlow::Break(self.waiting(&run)),
                _ => ControlFlow::Continue(step.seq),
            });
        }
        // The end of an action got lost, as when the store did not answer. The model has nothing to settle it with.
        let run = if open_step(&run).is_some_and(effects::is_effect) { self.conclude(&run).await? } else { run };
        if let Some(step) = open_step(&run) {
            let hint = "If that step is the wait itself, end it with ok: true; waits need no step.";
            return Err(format!("{} {hint}", unfinished(step)).into());
        }
        // It ended between two calls, or between two sessions. If nothing was done since, this asks for its end.
        if let Some(step) = ended_wait(&run).filter(|s| wanted.is(s) && !was_told(&run, s, a.job)) {
            if let Some(over) = self.tell(a.job, &run, step).await? {
                return Ok(ControlFlow::Break(over));
            }
        }
        let (id, epoch, seq) = (run.id, run.epoch, run.journal.len() as u32);
        let reply = self
            .apply(match wanted {
                Awaited::Time(ms) => Command::Sleep { run: id, epoch, seq, ms },
                Awaited::Approval => {
                    // The number keeps an answer given twice from approving the next thing as well.
                    Command::AwaitSignal { run: id, epoch, seq, name: format!("{APPROVE}{seq}"), timeout_ms: None }
                }
            })
            .await?;
        if reply != Reply::Parked {
            return Err(refused(&reply));
        }
        self.waiting.insert(a.job);
        match wanted {
            Awaited::Time(ms) if ms <= WAIT.as_millis() as Millis => Ok(ControlFlow::Continue(seq)),
            // The person has to be told, and that takes the end of this call.
            _ => {
                let run = self.store.run(id).await.map_err(down)?.ok_or(GONE)?;
                Ok(ControlFlow::Break(self.waiting(&run)))
            }
        }
    }

    /// `None` while the wait goes on that is step `seq`. When it is over, that need not be the last step any more: a
    /// subagent may have acted.
    pub async fn waited(&mut self, job: Handle, seq: u32) -> Result<Option<String>, No> {
        let run = self.hold(job).await?;
        match run.journal.get(seq as usize) {
            Some(step) => self.tell(job, &run, step).await,
            None => Ok(None),
        }
    }

    /// How a wait ended, if it did. A session is told once: the next time it asks, it waits for something else. That it
    /// was told is recorded first. If the answer gets lost after that, the person is asked once more, which is better
    /// than an old yes for a new question.
    async fn tell(&mut self, job: Handle, run: &Run, step: &StepRecord) -> Result<Option<String>, No> {
        let Some(over) = wait_over(step) else { return Ok(None) };
        let request = request(step);
        if was_told(run, step, job) {
            // Two calls waited for the same.
            return Ok(Some(request.map_or(over, |name| {
                format!(
                    "The answer to {name} went to another call of this session, and is only about what that one asked. \
                     For another approval call job_wait again, which asks the person anew."
                )
            })));
        }
        self.note_told(job, run.id, step.seq).await?;
        Ok(Some(match request {
            Some(name) => format!(
                "{over}\nThis is about {name} only. For another approval call job_wait again, which asks the person \
                 anew."
            ),
            None => over,
        }))
    }

    /// In the mailbox of the job, because `kin mcp` can be started again within a session.
    async fn note_told(&mut self, job: Handle, run: RunId, seq: u32) -> Result<(), No> {
        match self.apply(Command::Signal { run, name: format!("{TOLD}{seq}"), payload: job.to_string() }).await? {
            Reply::Ok => Ok(()),
            other => Err(refused(&other)),
        }
    }

    /// A session that opens its job once more gets a new handle. What it was told under an old one stays told.
    async fn carry(&mut self, job: Handle, run: &mut Run) -> Result<(), No> {
        let told = |step: &&StepRecord| self.met.iter().any(|old| was_told(run, step, *old));
        let Some(seq) = ended_wait(run).filter(told).map(|step| step.seq) else { return Ok(()) };
        self.note_told(job, run.id, seq).await?;
        run.mailbox.entry(format!("{TOLD}{seq}")).or_default().push(job.to_string());
        Ok(())
    }

    pub async fn still_waiting(&mut self, job: Handle) -> Said {
        let run = self.hold(job).await?;
        if self.unattended {
            return Ok(
                "Not over yet. End your turn now, without JOB DONE: a new session goes on when it is.".to_owned()
            );
        }
        Ok(self.waiting(&run))
    }

    pub async fn close(&mut self, a: Close) -> Said {
        let run = self.leased(a.job).await?;
        if let Some(step) = open_step(&run) {
            return Err(unfinished(step).into());
        }
        let plan = Plan::of(&run);
        let left = plan.left(&run);
        if a.ok && !a.skip && !left.is_empty() {
            return Err(format!(
                "Not closed, since closing is final. Planned but not done: {}. Do them, or pass skip: true if they \
                 were waits or are not needed, or ok: false if the job failed.",
                left.join(", ")
            )
            .into());
        }
        let text = self.shorten(&run, "end", a.result)?;
        self.close_lanes(run.id).await?;
        let result = if a.ok { Ok(text) } else { Err(text) };
        match self.apply(Command::Finish { run: run.id, epoch: run.epoch, result }).await? {
            Reply::Ok => {
                self.held.remove(&a.job);
                Ok("Job closed.".to_owned())
            }
            other => Err(refused(&other)),
        }
    }

    pub async fn jobs(&mut self) -> Said {
        let jobs = self.open_jobs().await?;
        if jobs.is_empty() {
            return Ok("No open jobs.".to_owned());
        }
        let mut text = String::from(
            "Open jobs, newest first. job_open {key} goes on with one, and takes it from the session that has it. If one of \
             them is the work that you were given, under this or another key, open it at once: after a crash it still looks \
             in use for a minute.",
        );
        for run in jobs.iter().take(MAX_LISTED) {
            text.push_str(&self.line(run));
        }
        if jobs.len() > MAX_LISTED {
            let _ = write!(text, "\nand {} older ones", jobs.len() - MAX_LISTED);
        }
        Ok(text)
    }

    fn note_wait(&mut self, job: Handle, run: &Run) {
        if run.status == RunStatus::Waiting {
            self.waiting.insert(job);
        } else {
            self.waiting.remove(&job);
        }
    }

    fn holds(&self, run: &Run) -> bool {
        self.held.iter().any(|(job, epoch)| job.run == run.id && *epoch == run.epoch)
    }

    pub(super) async fn apply(&mut self, cmd: Command) -> Result<Reply, No> {
        self.store.apply(cmd).await.map_err(down)
    }

    /// From now on this process speaks for `job` together with others of the same session. They learn from the file
    /// when one of them had to take the lease again, which is how they know their own epoch from that of a stranger.
    pub fn share(&mut self, file: PathBuf, job: Handle) {
        self.met.insert(job);
        self.shared.insert(job, file);
        self.held.insert(job, self.known(job));
    }

    /// A handle names the session that it was given to. If the hooks journal that session, whoever knows the handle is
    /// part of it: this is how `kin mcp` gets to write to the job of the session it serves.
    fn join(&mut self, job: Handle) {
        if self.held.contains_key(&job) {
            return;
        }
        let files = fs::read_dir(self.store.files().join("sessions")).into_iter().flatten().flatten();
        let of = |file: &Path| file.extension().is_none() && Journal::read_share(file).is_ok_and(|(of, _)| of == job);
        if let Some(file) = files.map(|entry| entry.path()).find(|file| of(file)) {
            self.share(file, job);
        }
    }

    /// Writes the file that [`Journal::share`] needs.
    pub fn write_share(file: &Path, job: Handle, epoch: Epoch) -> io::Result<()> {
        fs::rename(Journal::draft_share(file, std::process::id().into(), job, epoch)?, file)
    }

    /// The half of that which needs room on the disk. To the rest of the session an epoch that is not in the file is
    /// that of a stranger. So this comes before anything that raises the epoch. It has the name of the lease that will
    /// do so: if this process ends before it can say that it has the lease, the next one sees it.
    pub fn draft_share(file: &Path, lease: WorkerId, job: Handle, epoch: Epoch) -> io::Result<PathBuf> {
        let draft = Journal::draft_of(file, lease);
        fs::write(&draft, format!("{job} {epoch}"))?;
        Ok(draft)
    }

    fn draft_of(file: &Path, lease: WorkerId) -> PathBuf {
        file.with_extension(format!("{lease:016x}.tmp"))
    }

    /// The job of a session, and its epoch now.
    pub fn read_share(file: &Path) -> io::Result<(Handle, Epoch)> {
        let text = fs::read_to_string(file)?;
        let parsed = text.split_once(' ').and_then(|(job, epoch)| Some((job.parse().ok()?, epoch.parse().ok()?)));
        parsed.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, format!("{} is damaged", file.display())))
    }

    fn known(&self, job: Handle) -> Epoch {
        let shared = self.shared.get(&job).and_then(|file| Journal::read_share(file).ok());
        let shared = shared.filter(|(of, _)| *of == job).map(|(_, epoch)| epoch);
        shared.or(self.held.get(&job).copied()).unwrap_or(job.epoch)
    }

    fn remember(&mut self, job: Handle, epoch: Epoch) -> Result<(), No> {
        self.held.insert(job, epoch);
        match self.shared.get(&job) {
            Some(file) if Journal::read_share(file).is_ok_and(|(of, known)| of == job && known != epoch) => {
                Journal::write_share(file, job, epoch).map_err(down)
            }
            _ => Ok(()),
        }
    }

    /// The open job behind a handle that still counts, with its lease unless it waits.
    pub(super) async fn hold(&mut self, job: Handle) -> Result<Run, No> {
        self.join(job);
        self.met.insert(job);
        let mut looks = if self.shared.contains_key(&job) { 8 } else { 1 };
        loop {
            let run = self.store.run(job.run).await.map_err(down)?.filter(is_ours).ok_or(GONE)?;
            let epoch = self.known(job);
            // Or it was closed since, because this session had said that it is done.
            if run.epoch == epoch || effects::closed_on_word_of(&run, job) {
                if let Some(text) = closed(&run) {
                    self.held.remove(&job);
                    return Err(No::Closed(text));
                }
                let run = match run.status {
                    RunStatus::Ready => {
                        let (file, lease) = (self.shared.get(&job).cloned(), local::random().map_err(down)?);
                        let draft = file.as_ref().map(|file| Journal::draft_share(file, lease, job, epoch + 1));
                        let draft = draft.transpose().map_err(down)?;
                        let claim = self.store.claim_as(lease, run.id, Some(epoch), self.lease_ms);
                        let run = claim.await.map_err(down)?;
                        if let (Some(draft), Some(file)) = (draft, file) {
                            let _ = if run.is_some() { fs::rename(draft, file) } else { fs::remove_file(draft) };
                        }
                        run
                    }
                    _ => Some(run),
                };
                if let Some(run) = run {
                    self.note_wait(job, &run);
                    self.remember(job, run.epoch)?;
                    return Ok(run);
                }
            } else if let (RunStatus::Leased { worker, .. }, Some(file)) = (&run.status, self.shared.get(&job)) {
                // A process of this session took this very lease, and its time was up before it could say so.
                let draft = Journal::draft_of(file, *worker);
                if Journal::read_share(&draft).is_ok_and(|drafted| drafted == (job, run.epoch)) {
                    let _ = fs::rename(draft, file);
                }
            }
            // Another process of this session may have taken the lease again and be about to say so.
            looks -= 1;
            if looks == 0 {
                self.held.remove(&job);
                return Err(No::Taken);
            }
            sleep(Duration::from_millis(25)).await;
        }
    }

    pub async fn leased(&mut self, job: Handle) -> Result<Run, No> {
        let run = self.hold(job).await?;
        if run.status == RunStatus::Waiting {
            return Err(No::Waiting(self.waiting(&run)));
        }
        Ok(run)
    }

    async fn next_of(&mut self, run: RunId) -> Said {
        Ok(self.store.run(run).await.map_err(down)?.map_or_else(String::new, |r| next(&r)))
    }

    /// The text for the journal. A long one goes to a file that the text names.
    pub(super) fn shorten(&self, run: &Run, part: &str, text: String) -> Said {
        if text.len() <= MAX_RESULT {
            return Ok(text);
        }
        let hash = crc32c(0, text.as_bytes());
        let name = format!("{:016x}-{part}-{hash:08x}.txt", Plan::of(run).nonce);
        let dir = self.store.files().join("results");
        write_durably(&dir, &name, text.as_bytes()).map_err(down)?;
        let path = dir.join(name);
        Ok(format!("{} [all {} bytes: {}, crc32c {hash:08x}]", clip(&text, 500), text.len(), path.display()))
    }

    /// Everything about the steps of a job that a session needs which knows nothing.
    pub(super) fn recap(&self, job: Handle, run: &Run, lanes: &[Run]) -> String {
        let asked = effects::asked_later(run, lanes);
        // Not how it ended: that is for `job_wait` to say. If both did, one answer could be used twice.
        let ended = ended_wait(run).filter(|s| !was_told(run, s, job));
        let mut past = run.clone();
        past.journal.retain(|s| ended.is_none_or(|ended| s.seq != ended.seq));
        let mut text = asked.clone()
            + &effects::history(&past, lanes, RECAP - asked.len(), RECAP_EACH, |all| {
                let dir = self.store.files().join("results");
                let path = dir.join(format!("{:016x}-journal.txt", Plan::of(run).nonce));
                local::private_dir(&dir).and_then(|()| fs::write(&path, all)).ok().map(|()| path)
            });
        if let Some(step) = ended {
            let _ = match request(step) {
                Some(name) => writeln!(
                    text,
                    "The last request for approval, {name}, has been answered. Before any other action, call job_wait \
                     for approval: it gives you the answer, only once, and not after another action."
                ),
                None => writeln!(
                    text,
                    "The last wait of this job, for {} s, is over. job_wait for the same time returns at once, but \
                     only once.",
                    step.input.parse().unwrap_or(0) / 1000
                ),
            };
        }
        if run.status == RunStatus::Waiting {
            let _ = writeln!(text, "{}", self.waiting(run));
        } else if let Some(step) = open_step(run).filter(|step| !effects::is_effect(step)) {
            let _ = match &step.state {
                StepState::InDoubt { .. } => writeln!(text, "{}", doubt(step)),
                _ => writeln!(
                    text,
                    "Open: step {} `{}`. Start it again with step_begin; that is safe.",
                    step.seq, step.name
                ),
            };
        }
        text + next(run).trim_start()
    }

    pub(super) fn waiting(&self, run: &Run) -> String {
        let signal = match run.journal.last().map(|s| &s.state) {
            Some(StepState::AwaitingSignal { name, .. }) => Some(self.store.place.signal_command(run.id, name)),
            _ => None,
        };
        let then = match (self.unattended, &signal) {
            (false, _) => "Either end your turn, and job_open goes on later, or call job_wait again.",
            (true, Some(_)) => "Then call job_wait again, which gives them a few minutes.",
            (true, None) => "End your turn now, without JOB DONE: a new session goes on after that.",
        };
        let what = match signal {
            Some(command) => format!(
                "Waiting for a person. Tell them what they are asked to approve, and this command (`no` refuses):\n{command}"
            ),
            None => format!("Waiting for another {}.", in_words(remaining(run).unwrap_or(0))),
        };
        format!("{what}\nThis survives a restart. {then}")
    }
}

const APPROVE: &str = "approve:";
/// With the number of a wait, the name of the signals that say who was told how it ended, by their handles.
const TOLD: &str = "told:";
const GONE: &str = "There is no such job. `jobs` lists the open ones.";
const TAKEN: &str = "Another session has taken this job over, or this handle is old. Stop working on it: whatever you \
                     still do may be done twice. Only if the job is really yours, get a new handle with job_open.";

enum Awaited {
    Time(Millis),
    Approval,
}

impl Awaited {
    fn parse(text: &str) -> Result<Awaited, String> {
        let text = text.trim();
        if text == "approval" {
            return Ok(Awaited::Approval);
        }
        let unit = match text.chars().last() {
            Some('s') => 1000,
            Some('m') => 60_000,
            Some('h') => 3_600_000,
            Some('d') => 86_400_000,
            _ => 0,
        };
        let number = text.get(..text.len().saturating_sub(1)).and_then(|n| n.trim().parse::<u64>().ok());
        match number.and_then(|n| n.checked_mul(unit)) {
            Some(ms @ 1..=31_536_000_000) => Ok(Awaited::Time(ms)),
            _ => Err("`for` is `approval`, or a time such as 90s, 30m, 2h or 1d, up to a year.".to_owned()),
        }
    }

    fn is(&self, step: &StepRecord) -> bool {
        match self {
            Awaited::Time(ms) => step.name == "sleep" && step.input == ms.to_string(),
            Awaited::Approval => request(step).is_some(),
        }
    }
}

/// The outcome of a wait that has ended.
pub(super) fn wait_over(step: &StepRecord) -> Option<String> {
    let StepState::Done(result) = &step.state else { return None };
    match step.kind {
        Some(_) => None,
        None if step.name == "sleep" => Some("the wait is over".to_owned()),
        None => Some(format!("a person was asked for approval and answered: {}", either(result))),
    }
}

/// The wait that ended last, if nothing was done since. The person may have said something: `yes, go on` in the chat
/// must not hide the answer.
fn ended_wait(run: &Run) -> Option<&StepRecord> {
    run.journal.iter().rfind(|s| !effects::is_asked(s)).filter(|s| wait_over(s).is_some())
}

/// The name of the signal that a person was asked for.
fn request(step: &StepRecord) -> Option<&str> {
    step.name.strip_prefix("signal:")
}

/// Whether the session with this handle knows how this wait ended.
fn was_told(run: &Run, step: &StepRecord, job: Handle) -> bool {
    let told = run.mailbox.get(&format!("{TOLD}{}", step.seq));
    told.is_some_and(|handles| handles.contains(&job.to_string()))
}

/// What is left of a wait for a time.
pub fn remaining(run: &Run) -> Option<Millis> {
    let step = run.journal.last()?;
    let StepState::Sleeping { until } = step.state else { return None };
    // It ends by the clock of the store. If the time of day was ahead once, that one still is.
    let whole = step.input.parse().unwrap_or(Millis::MAX);
    Some(until.saturating_sub(now()).min(whole))
}

pub fn now() -> Millis {
    SystemTime::UNIX_EPOCH.elapsed().map_or(0, |d| d.as_millis() as Millis)
}

pub fn in_words(ms: Millis) -> String {
    let minutes = ms.div_ceil(60_000);
    match (minutes / 1440, minutes / 60 % 24, minutes % 60) {
        (0, 0, m) => format!("{m} min"),
        (0, h, m) => format!("{h} h {m} min"),
        (d, h, _) => format!("{d} d {h} h"),
    }
}

/// The last step, unless it is finished. There is at most one that is not.
pub fn open_step(run: &Run) -> Option<&StepRecord> {
    run.journal.last().filter(|s| !matches!(s.state, StepState::Done(_)))
}

fn find(run: &Run, seq: u32) -> Result<&StepRecord, String> {
    let step = run.journal.get(seq as usize).filter(|s| s.kind.is_some());
    step.ok_or_else(|| format!("This job has no step {seq}. step_begin gives the number."))
}

fn is_ours(run: &Run) -> bool {
    run.agent == AGENT || run.agent == effects::LANE
}

/// Begins an open step once more, exactly as it is in the journal.
pub(super) fn again(run: &Run, step: &StepRecord) -> Command {
    let StepRecord { seq, name, input, .. } = step.clone();
    let kind = step.kind.unwrap_or(StepKind::Idempotent);
    Command::StepBegin { run: run.id, epoch: run.epoch, seq, name, kind, input }
}

fn closed(run: &Run) -> Option<String> {
    match &run.status {
        RunStatus::Done(Ok(result)) => Some(format!("Job `{}` is closed. Result: {result}", run.key)),
        RunStatus::Done(Err(why)) => Some(format!("Job `{}` is closed as failed: {why}", run.key)),
        RunStatus::Cancelled(why) => Some(format!("Job `{}` was cancelled: {why}. Stop working on it.", run.key)),
        _ => None,
    }
}

fn next(run: &Run) -> String {
    let plan = Plan::of(run);
    let open = open_step(run).map(|s| s.name.as_str());
    let left: Vec<&str> = plan.left(run).into_iter().filter(|name| Some(*name) != open).collect();
    match left[..] {
        [] if plan.steps.is_empty() || open.is_some() => String::new(),
        [] => " The plan is done: job_close.".to_owned(),
        [one] => format!(" Left: {one}."),
        [first, ..] => format!(" Next: {first} ({} left).", left.len()),
    }
}

fn unfinished(step: &StepRecord) -> String {
    match step.state {
        StepState::InDoubt { .. } => doubt(step),
        StepState::Started { .. } => format!(
            "Step {} `{}` is still open, and a job does one step at a time. Finish it first: step_end if you ran it, \
             step_begin if you did not or cannot tell.",
            step.seq, step.name
        ),
        _ => format!("Step {} `{}` comes first. Call step_begin for it.", step.seq, step.name),
    }
}

fn doubt(step: &StepRecord) -> String {
    let input = if step.input.is_empty() { String::new() } else { format!(", input: {}", step.input) };
    format!(
        "IN DOUBT: step {seq} `{}`{input}\nIt was begun at most {} ago and its end was never recorded, so it may have \
         happened or not. Do not just run it again. First look at what it would have changed: the file, the remote, the \
         outbox. Then call step_resolve for step {seq}, with happened true if it is there, or false if it is not; after \
         false you may run it. Only if it takes long, see first that the old run of it has ended. If you cannot find \
         out, ask the person.",
        step.name,
        in_words(now().saturating_sub(step.started_at)),
        seq = step.seq,
    )
}

pub(super) fn either(result: &Result<String, String>) -> String {
    match result {
        Ok(text) if text.is_empty() => "ok".to_owned(),
        Ok(text) => text.clone(),
        Err(why) => format!("FAILED: {why}"),
    }
}

pub(super) fn refused(reply: &Reply) -> No {
    match reply {
        Reply::Fenced { .. } => No::Lapsed,
        other => unexpected(other),
    }
}

pub(super) fn unexpected(reply: &Reply) -> No {
    format!("Nothing was recorded: the store answered {reply:?}. Call job_open to see where the job stands.").into()
}

pub(super) fn down(e: impl fmt::Display) -> No {
    No::Down(e.to_string())
}

pub fn check_name(what: &str, text: &str) -> Result<(), String> {
    if text.trim().is_empty() || text.len() > MAX_NAME || text.chars().any(char::is_control) {
        return Err(format!("{what} must be one line of 1 to {MAX_NAME} bytes."));
    }
    Ok(())
}

fn check_len(what: &str, text: &str) -> Result<(), String> {
    if text.len() > MAX_TEXT {
        return Err(format!("{what} is over {MAX_TEXT} bytes. Put it in a file and name the file."));
    }
    Ok(())
}

/// At most about `max` bytes of it.
pub fn clip(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    format!("{}... (cut)", &text[..text.floor_char_boundary(max)])
}

/// Whole and on disk when this returns, since the journal is about to refer to it.
fn write_durably(dir: &Path, name: &str, bytes: &[u8]) -> io::Result<()> {
    files::promise(|| {
        local::private_dir(dir)?;
        let (path, tmp) = (dir.join(name), dir.join(format!("{name}.{}.tmp", std::process::id())));
        let mut file = SafeFile::create(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        file.rename(&path)?;
        files::sync_dir(dir)?;
        // Next to a cluster the folder above may be new too.
        files::sync_way_to(dir)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};
    use std::os::unix::fs::PermissionsExt;

    fn args<T: serde::de::DeserializeOwned>(value: Value) -> T {
        serde_json::from_value(value).unwrap()
    }

    /// The machine slept for longer than a lease lasts, in the middle of a step.
    #[tokio::test]
    async fn a_session_that_overslept_its_lease_goes_on_if_nobody_else_came() {
        let dir = std::env::temp_dir().join(format!("kin-journal-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut journal = Journal::new(Store::try_from(&*dir).unwrap());
        journal.open(args(json!({ "key": "k", "goal": "g" }))).await.unwrap();
        for (seq, kind) in ["once", "keyed", "repeatable"].into_iter().enumerate() {
            journal.store.local().sleep(LEASE_MS + 1).await;
            let step = json!({ "job": "1.1", "name": kind, "kind": kind, "input": "x" });
            assert!(journal.begin(args(step)).await.unwrap().starts_with("Go"), "{kind}");
            journal.store.local().sleep(LEASE_MS + 1).await;
            let end = json!({ "job": "1.1", "step": seq, "ok": true, "result": kind });
            assert_eq!(journal.end(args(end)).await.unwrap(), "Recorded.");
        }
        journal.store.local().sleep(LEASE_MS + 1).await;
        journal.renew(false).await;

        // Now somebody else does come.
        let mut other = Journal::new(Store::try_from(&*dir).unwrap());
        assert!(other.open(args(json!({ "key": "k" }))).await.unwrap().contains("2 repeatable: repeatable"));
        let late = json!({ "job": "1.1", "name": "late", "input": "x" });
        assert_eq!(journal.begin(args(late)).await.unwrap_err(), No::Taken);
        fs::remove_dir_all(&dir).unwrap();
    }

    /// With a full disk nobody can write down the epoch of a new lease. Then the next process of the same session must
    /// not find one, or it stops the session as if somebody else had the job.
    #[tokio::test]
    async fn a_session_does_not_take_its_job_from_itself_when_the_disk_is_full() {
        let dir = std::env::temp_dir().join(format!("kin-share-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut journal = Journal::new(Store::try_from(&*dir).unwrap());
        journal.open(args(json!({ "key": "k", "goal": "g" }))).await.unwrap();
        let (sessions, job) = (dir.join("sessions"), Handle::new(1, 1));
        let file = sessions.join("s");
        fs::create_dir(&sessions).unwrap();
        Journal::write_share(&file, job, 1).unwrap();
        journal.share(file.clone(), job);
        journal.store.local().sleep(LEASE_MS + 1).await;
        let rights = |mode| fs::set_permissions(&sessions, fs::Permissions::from_mode(mode)).unwrap();
        rights(0o500);
        assert!(matches!(journal.leased(job).await, Err(No::Down(_))));
        rights(0o700);

        let mut next = Journal::new(Store::try_from(&*dir).unwrap());
        next.share(file.clone(), job);
        assert_eq!(next.leased(job).await.unwrap().epoch, 2);
        assert_eq!(Journal::read_share(&file).unwrap(), (job, 2));
        assert_eq!(fs::read_dir(&sessions).unwrap().count(), 1);
        fs::remove_dir_all(&dir).unwrap();
    }

    /// The store carries out the claim of a hook whose time is up, or that is killed. Nobody writes that down.
    #[tokio::test]
    async fn a_session_knows_a_lease_that_it_took_without_saying_so() {
        let dir = std::env::temp_dir().join(format!("kin-lease-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut journal = Journal::new(Store::try_from(&*dir).unwrap());
        journal.open(args(json!({ "key": "k", "goal": "g" }))).await.unwrap();
        let (file, job) = (dir.join("share"), Handle::new(1, 1));
        Journal::write_share(&file, job, 1).unwrap();
        journal.store.local().sleep(LEASE_MS + 1).await;
        Journal::draft_share(&file, 7, job, 2).unwrap();
        journal.store.claim_as(7, 1, Some(1), LEASE_MS).await.unwrap().unwrap();

        let mut next = Journal::new(Store::try_from(&*dir).unwrap());
        next.share(file.clone(), job);
        assert_eq!(next.leased(job).await.unwrap().epoch, 2);
        assert_eq!(Journal::read_share(&file).unwrap(), (job, 2));

        // This time a stranger was quicker, so the same epoch is the stranger's.
        journal.store.local().sleep(LEASE_MS + 1).await;
        Journal::draft_share(&file, 8, job, 3).unwrap();
        journal.store.claim_as(9, 1, Some(2), LEASE_MS).await.unwrap().unwrap();
        assert_eq!(next.leased(job).await, Err(No::Taken));
        fs::remove_dir_all(&dir).unwrap();
    }

    /// As with the first long result of a job in a cluster, which has no folder for jobs yet. A debug build notices
    /// what is not on the disk.
    #[test]
    fn a_long_result_is_durable_with_the_folders_above_it() {
        let dir = std::env::temp_dir().join(format!("kin-result-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir(&dir).unwrap();
        write_durably(&dir.join("jobs/results"), "a.txt", b"text").unwrap();
        assert_eq!(fs::read(dir.join("jobs/results/a.txt")).unwrap(), b"text");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn times_are_parsed_and_said() {
        let ms = |text| match Awaited::parse(text) {
            Ok(Awaited::Time(ms)) => Some(ms),
            _ => None,
        };
        assert_eq!([ms("90s"), ms(" 2 h "), ms("1d")], [Some(90_000), Some(7_200_000), Some(86_400_000)]);
        for bad in ["", "s", "0m", "-1h", "5", "99999999999999999999h", "18446744073709551615d", "1µ", "é"] {
            assert_eq!(ms(bad), None, "{bad}");
        }
        assert_eq!([in_words(1), in_words(7_500_000), in_words(90_000_000)], ["1 min", "2 h 5 min", "1 d 1 h"]);
    }
}
